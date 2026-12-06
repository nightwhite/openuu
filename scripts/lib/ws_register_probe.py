#!/usr/bin/env python3
"""Minimal pure-stdlib RFC 6455 WebSocket client for RegisterHost live smoke."""

import argparse
import base64
import hashlib
import json
import os
import select
import signal
import socket
import struct
import sys
from urllib.parse import urlparse

GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


def recv_exact(sock: socket.socket, prebuf: bytearray, n: int) -> bytes:
    while len(prebuf) < n:
        chunk = sock.recv(max(4096, n - len(prebuf)))
        if not chunk:
            raise EOFError("WebSocket connection closed prematurely")
        prebuf.extend(chunk)
    out = bytes(prebuf[:n])
    del prebuf[:n]
    return out


def send_masked_frame(sock: socket.socket, opcode: int, payload: bytes) -> None:
    mask_key = os.urandom(4)
    length = len(payload)
    header = bytearray([0x80 | (opcode & 0x0F)])
    if length < 126:
        header.append(0x80 | length)
    elif length <= 0xFFFF:
        header.append(0x80 | 126)
        header.extend(struct.pack("!H", length))
    else:
        header.append(0x80 | 127)
        header.extend(struct.pack("!Q", length))
    header.extend(mask_key)
    masked = bytearray(payload)
    for i in range(length):
        masked[i] ^= mask_key[i % 4]
    sock.sendall(bytes(header) + bytes(masked))


def recv_frame(sock: socket.socket, prebuf: bytearray) -> tuple[int, bytes]:
    b1, b2 = recv_exact(sock, prebuf, 2)
    opcode = b1 & 0x0F
    masked = (b2 & 0x80) != 0
    length = b2 & 0x7F
    if length == 126:
        length = struct.unpack("!H", recv_exact(sock, prebuf, 2))[0]
    elif length == 127:
        length = struct.unpack("!Q", recv_exact(sock, prebuf, 8))[0]
    mask_key = recv_exact(sock, prebuf, 4) if masked else b""
    payload = bytearray(recv_exact(sock, prebuf, length))
    if masked:
        for i in range(length):
            payload[i] ^= mask_key[i % 4]
    return opcode, bytes(payload)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--url", required=True)
    parser.add_argument("--host-id", required=True)
    parser.add_argument("--host-name", required=True)
    parser.add_argument("--pubkey-b64", required=True)
    parser.add_argument("--ready-file", required=True)
    args = parser.parse_args()

    parsed = urlparse(args.url)
    if parsed.scheme != "ws":
        print(f"Unsupported scheme: {parsed.scheme} (expected ws)", file=sys.stderr)
        return 2
    host = parsed.hostname or "127.0.0.1"
    port = parsed.port or 80
    path = parsed.path or "/"
    if parsed.query:
        path = f"{path}?{parsed.query}"

    running = True

    def handle_sig(_signum, _frame) -> None:
        nonlocal running
        running = False

    signal.signal(signal.SIGTERM, handle_sig)
    signal.signal(signal.SIGINT, handle_sig)

    ws_key = base64.b64encode(os.urandom(16)).decode("ascii")
    expected_accept = base64.b64encode(
        hashlib.sha1((ws_key + GUID).encode("ascii")).digest()
    ).decode("ascii")

    sock = socket.create_connection((host, port), timeout=5.0)
    try:
        req = (
            f"GET {path} HTTP/1.1\r\n"
            f"Host: {host}:{port}\r\n"
            "Upgrade: websocket\r\n"
            "Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {ws_key}\r\n"
            "Sec-WebSocket-Version: 13\r\n\r\n"
        )
        sock.sendall(req.encode("ascii"))

        raw_hdr = bytearray()
        while b"\r\n\r\n" not in raw_hdr:
            chunk = sock.recv(4096)
            if not chunk:
                raise EOFError("EOF during WebSocket HTTP upgrade")
            raw_hdr.extend(chunk)
        header_end = raw_hdr.index(b"\r\n\r\n") + 4
        head_text = raw_hdr[:header_end].decode("utf-8", errors="replace")
        lines = head_text.split("\r\n")
        if " 101 " not in lines[0]:
            raise RuntimeError(f"Expected HTTP 101 upgrade, got: {lines[0]}")
        headers = {}
        for line in lines[1:]:
            if ":" in line:
                k, v = line.split(":", 1)
                headers[k.strip().lower()] = v.strip()
        if headers.get("sec-websocket-accept") != expected_accept:
            raise RuntimeError("Invalid Sec-WebSocket-Accept header")
        prebuf = bytearray(raw_hdr[header_end:])

        reg_payload = json.dumps(
            {
                "type": "register_host",
                "host_id": args.host_id,
                "host_name": args.host_name,
                "host_pubkey_b64": args.pubkey_b64,
            }
        ).encode("utf-8")
        send_masked_frame(sock, 0x1, reg_payload)

        acked = False
        while running and not acked:
            opcode, payload = recv_frame(sock, prebuf)
            if opcode == 0x9:
                send_masked_frame(sock, 0xA, payload)
                continue
            if opcode == 0x8:
                raise RuntimeError("Server closed WebSocket before RegisterHost ack")
            if opcode == 0x1:
                msg = json.loads(payload.decode("utf-8"))
                if msg.get("type") == "error":
                    raise RuntimeError(f"Signal returned error: {msg}")
                if msg.get("type") == "register_host" and msg.get("host_id") == args.host_id:
                    acked = True

        if acked:
            tmp_path = f"{args.ready_file}.tmp"
            with open(tmp_path, "w", encoding="utf-8") as fh:
                fh.write("ready\n")
            os.replace(tmp_path, args.ready_file)

        while running:
            if prebuf:
                readable = [sock]
            else:
                readable, _, _ = select.select([sock], [], [], 0.2)
            if readable:
                opcode, payload = recv_frame(sock, prebuf)
                if opcode == 0x9:
                    send_masked_frame(sock, 0xA, payload)
                elif opcode == 0x8:
                    break

        try:
            send_masked_frame(sock, 0x8, b"")
        except OSError:
            pass
    finally:
        sock.close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
