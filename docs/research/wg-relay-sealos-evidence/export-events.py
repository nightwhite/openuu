#!/usr/bin/env python3
"""Deterministic re-export of events.jsonl from the original (unredacted) logs.

Usage:
    python3 -I export-events.py <original-logs-root> <output-path>

<original-logs-root> is the directory that contains the per-trial subdirectories
and top-level relay/incluster logs exactly as archived (the original logs are
not published because they contain unredacted public addresses).

The selection rules are encoded below per source file: small client/control
logs are kept in full; the three large relay logs are filtered to the event
kinds the report relies on. Every IPv4 literal in the *selected* lines is
replaced by a stable alias assigned in numeric order of the addresses
(IP-001, IP-002, ...); ports are preserved. Substitution is textual on the
original JSON line, so numeric representations survive byte-for-byte.

Run against the original logs, the output must be byte-identical to the
committed events.jsonl; original-log-hashes.txt lists the SHA-256 of every
input file so holders of the originals can verify input equality first.
"""

import hashlib
import json
import re
import sys

# Sources in the exact order they appear in events.jsonl.
SOURCES = [
    "local-20261207-093520/echo.jsonl",
    "local-20261207-093520/handshake.jsonl",
    "local-20261207-093520/ping.jsonl",
    "local-20261207-093520/duo.jsonl",
    "local-20261207-093520/flood.jsonl",
    "local-20261207-093520/spontaneous-client.jsonl",
    "local-20261207-093520/spontaneous-control.jsonl",
    "local-20261207-093520/idle10-client.jsonl",
    "local-20261207-093520/idle10-control.jsonl",
    "local-20261207-093520/idle18-client.jsonl",
    "local-20261207-093520/idle18-control.jsonl",
    "local-20261207-093520/idle25-client.jsonl",
    "local-20261207-093520/idle25-control.jsonl",
    "local-20261207-093520/keepalive10-idle25-client.jsonl",
    "local-20261207-093520/keepalive10-idle25-control.jsonl",
    "local-20261207-093520/relay-keepalive.jsonl",
    "incluster-before-node-move.jsonl",
    "20261207-063839/rawctl-src.jsonl",
    "20261207-064036/natprobe.jsonl",
    "20261207-065829/gapraw-15.client.jsonl",
    "20261207-065829/gapraw-15.rawctl.jsonl",
    "20261207-065829/gapraw-20.client.jsonl",
    "20261207-065829/gapraw-20.rawctl.jsonl",
    "20261207-071707/gapraw-15.client.jsonl",
    "20261207-071707/gapraw-15.rawctl.jsonl",
    "20261207-071707/gapraw-20.client.jsonl",
    "20261207-071707/gapraw-20.rawctl.jsonl",
    "relay-before-node-move.jsonl",
    "local-20261207-093520/relay-after-idle.jsonl",
    "local-20261207-093520/relay-full.jsonl",
]

IPRE = re.compile(r"\b(?:\d{1,3}\.){3}\d{1,3}\b")

# Per-source keep predicates. Default: keep every line.
CONTROL_EVENTS = {
    "endpoint_change",
    "handshake_init_reply",
    "probe_job",
    "probe_tx",
    "rawfire_start",
    "rawfire_tx",
    "wg_err",
}


def keep_before_node_move(rec):
    return rec.get("ev") in CONTROL_EVENTS


def keep_after_idle(rec):
    if rec.get("ev") in {
        "endpoint_change",
        "handshake_init_reply",
        "probe_job",
        "probe_tx",
        "wg_err",
    }:
        return True
    return rec.get("ev") == "rx_outer" and rec.get("len") in (32, 92, 148)


def keep_relay_full(rec):
    return rec.get("ev") == "fwd" and rec.get("len") == 16


KEEP = {
    "relay-before-node-move.jsonl": keep_before_node_move,
    "local-20261207-093520/relay-after-idle.jsonl": keep_after_idle,
    "local-20261207-093520/relay-full.jsonl": keep_relay_full,
}


def main():
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    root, out_path = sys.argv[1], sys.argv[2]

    # Pass 1: select lines, collect the IP universe of the selection.
    selected = []  # list of (source, raw_line)
    ips = set()
    for src in SOURCES:
        pred = KEEP.get(src, lambda rec: True)
        with open(f"{root}/{src}") as f:
            for line in f:
                line = line.rstrip("\n")
                if not line.strip():
                    continue
                if pred(json.loads(line)):
                    selected.append((src, line))
                    ips.update(IPRE.findall(line))

    # Aliases in numeric order of the addresses.
    order = sorted(ips, key=lambda x: tuple(int(p) for p in x.split(".")))
    aliases = {ip: f"IP-{i + 1:03d}" for i, ip in enumerate(order)}

    # Pass 2: textual substitution on the original JSON text.
    def redact(line):
        return IPRE.sub(lambda m: aliases[m.group(0)], line)

    with open(out_path, "w") as out:
        for src, line in selected:
            out.write('{"source":%s,"record":%s}\n' % (json.dumps(src), redact(line)))

    sys.stderr.write(f"{len(selected)} events, {len(aliases)} aliases\n")


if __name__ == "__main__":
    main()
