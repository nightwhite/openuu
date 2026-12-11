#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
COMMON_SH="$ROOT_DIR/scripts/lib/verify_common.sh"
PROBE_PY="$ROOT_DIR/scripts/lib/ws_register_probe.py"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

assert_non_increasing_gates() {
  local profile="$1"
  local lines="$2"
  local prev=0
  local count=0
  while IFS= read -r line; do
    [[ -z "$line" ]] && continue
    count=$((count + 1))
    local gate="${line%%:*}"
    local rank=99
    case "$gate" in
      L0) rank=0 ;;
      L1) rank=1 ;;
      L2) rank=2 ;;
      L3) rank=3 ;;
      *) fail "profile $profile emitted unknown gate '$gate' in line '$line'" ;;
    esac
    if [[ "$rank" -lt "$prev" ]]; then
      fail "profile $profile out-of-order gate '$line' (rank $rank < $prev)"
    fi
    prev="$rank"
  done <<< "$lines"
  [[ "$count" -gt 0 ]] || fail "profile $profile emitted zero steps"
}

assert_excludes() {
  local profile="$1"
  local lines="$2"
  local forbidden="$3"
  if printf '%s\n' "$lines" | grep -q "$forbidden"; then
    fail "profile $profile must not include '$forbidden'"
  fi
}

echo "[1/6] Loading verify_common.sh..."
[[ -f "$COMMON_SH" ]] || fail "missing $COMMON_SH"
# shellcheck source=scripts/lib/verify_common.sh
source "$COMMON_SH"

# Scratch database URLs must preserve TLS options and work without a database path.
[[ "$(verify_pg_database_url 'postgres://user@host' 'openuu_smoke_1')" == 'postgres://user@host/openuu_smoke_1' ]] || fail "scratch URL without path"
[[ "$(verify_pg_database_url 'postgres://user@host/admin?sslrootcert=/etc/ssl/ca.pem' 'openuu_smoke_1')" == 'postgres://user@host/openuu_smoke_1?sslrootcert=/etc/ssl/ca.pem' ]] || fail "scratch URL with TLS options"

echo "[2/6] Testing resolve_profile_steps ordering and isolation..."
for prof in ci-linux ci-linux-core ci-ui ci-macos ci-ios ci-android local-mac; do
  plan="$(resolve_profile_steps "$prof" "all" 0 0 0 0)"
  assert_non_increasing_gates "$prof" "$plan"
done

for prof in ci-linux ci-linux-core ci-ui ci-macos ci-ios ci-android; do
  plan="$(resolve_profile_steps "$prof" "all" 0 0 0 0)"
  assert_excludes "$prof" "$plan" "hardware-encode-selftest"
  assert_excludes "$prof" "$plan" "permissions-strict-true"
  assert_excludes "$prof" "$plan" "real-loopback-smoke"
done

ci_android_plan="$(resolve_profile_steps "ci-android" "all" 0 0 0 0)"
printf '%s\n' "$ci_android_plan" | grep -q "^L0:preflight-android$" || fail "ci-android missing L0:preflight-android"
printf '%s\n' "$ci_android_plan" | grep -q "^L2:android-build$" || fail "ci-android missing L2:android-build"

local_l0="$(resolve_profile_steps "local-mac" "L0" 0 0 0 0)"
assert_excludes "local-mac L0" "$local_l0" "^L[123]:"

set +e
resolve_profile_steps "bad-profile" "all" 0 0 0 0 >/dev/null 2>&1
[[ $? -ne 0 ]] || fail "resolve_profile_steps accepted invalid profile"
resolve_profile_steps "local-mac" "L9" 0 0 0 0 >/dev/null 2>&1
[[ $? -ne 0 ]] || fail "resolve_profile_steps accepted invalid stage"
set -e

echo "[3/6] Testing require_ui_deps preflight..."
FAKE_ROOT="$TMP_DIR/fake-repo"
mkdir -p "$FAKE_ROOT/ui"
set +e
ERR_UI="$(require_ui_deps "$FAKE_ROOT" 2>&1)"
RC_UI=$?
set -e
[[ "$RC_UI" -ne 0 ]] || fail "require_ui_deps succeeded without lucide.mjs"
[[ "$ERR_UI" == *"npm ci --prefix ui"* ]] || fail "require_ui_deps missing remediation hint: $ERR_UI"
mkdir -p "$FAKE_ROOT/ui/node_modules/lucide/dist/esm"
touch "$FAKE_ROOT/ui/node_modules/lucide/dist/esm/lucide.mjs"
require_ui_deps "$FAKE_ROOT"

echo "[4/6] Testing wait_for_condition_or_die immediate abort + log dump..."
DEAD_LOG="$TMP_DIR/dead.log"
start_supervised_bg DEAD_PID "$DEAD_LOG" bash -c 'echo "boom fatal error"; exit 1'
START_TS="$(python3 -c 'import time; print(time.monotonic())')"
set +e
OUT_DEAD="$(wait_for_condition_or_die "$DEAD_PID" "fake-daemon" "$DEAD_LOG" 100 0.1 false 2>&1)"
RC_DEAD=$?
set -e
END_TS="$(python3 -c 'import time; print(time.monotonic())')"
[[ "$RC_DEAD" -ne 0 ]] || fail "wait_for_condition_or_die succeeded for exited child"
[[ "$OUT_DEAD" == *"boom fatal error"* ]] || fail "wait_for_condition_or_die did not dump daemon log: $OUT_DEAD"
# The point of the deadline is "detects the dead child instead of waiting for
# the full timeout", not a wall-clock microbenchmark: every loop iteration
# pays the shell's process-spawn weather, which on a loaded host is tens of
# milliseconds and drifts with nothing but the machine's mood. 100 iterations
# of 0.1s is a ten-second full timeout, so anything under four seconds still
# proves the loop bailed out early.
python3 - "$START_TS" "$END_TS" <<'PY'
import sys
elapsed = float(sys.argv[2]) - float(sys.argv[1])
assert elapsed < 4, f"took {elapsed:.2f}s instead of failing fast on dead pid"
PY

echo "[5/6] Testing stop_bg_clean exits quietly without Killed or Terminated noise..."
KILL_OUT="$(
  bash -c '
    source "$1"
    start_supervised_bg SLEEP_PID "$2/sleep.log" sleep 30
    stop_bg_clean "$SLEEP_PID"
    sleep 0.05
    true
    if kill -0 "$SLEEP_PID" 2>/dev/null; then
      echo "STILL_ALIVE"
      exit 1
    fi
  ' _ "$COMMON_SH" "$TMP_DIR" 2>&1
)"
if [[ "$KILL_OUT" == *"Killed"* || "$KILL_OUT" == *"Terminated"* || "$KILL_OUT" == *"STILL_ALIVE"* ]]; then
  fail "stop_bg_clean emitted signal noise or left child alive: $KILL_OUT"
fi

echo "[6/6] Testing ws_register_probe.py RFC 6455 masked framing + 16-bit reply + SIGTERM..."
[[ -f "$PROBE_PY" ]] || fail "missing $PROBE_PY"
READY_FILE="$TMP_DIR/ws-ready"
SERVER_LOG="$TMP_DIR/ws-server.json"
python3 - "$PROBE_PY" "$READY_FILE" "$SERVER_LOG" <<'PY'
import base64
import hashlib
import json
import os
import signal
import socket
import struct
import subprocess
import sys
import threading
import time

probe_py, ready_file, server_log = sys.argv[1], sys.argv[2], sys.argv[3]
GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"

srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
srv.bind(("127.0.0.1", 0))
srv.listen(2)
port = srv.getsockname()[1]

server_state = {"error": None, "done": False}

def recv_exact(conn, n):
    buf = bytearray()
    while len(buf) < n:
        chunk = conn.recv(n - len(buf))
        if not chunk:
            raise EOFError("unexpected EOF")
        buf.extend(chunk)
    return bytes(buf)

def serve_once():
    conn, _ = srv.accept()
    conn.settimeout(5.0)
    try:
        raw = bytearray()
        while b"\r\n\r\n" not in raw:
            chunk = conn.recv(4096)
            if not chunk:
                raise EOFError("handshake EOF")
            raw.extend(chunk)
        head = raw.decode("utf-8")
        headers = {}
        for line in head.split("\r\n")[1:]:
            if ":" in line:
                k, v = line.split(":", 1)
                headers[k.strip().lower()] = v.strip()
        key = headers["sec-websocket-key"]
        accept = base64.b64encode(hashlib.sha1((key + GUID).encode()).digest()).decode()
        conn.sendall(
            (
                "HTTP/1.1 101 Switching Protocols\r\n"
                "Upgrade: websocket\r\n"
                "Connection: Upgrade\r\n"
                f"Sec-WebSocket-Accept: {accept}\r\n\r\n"
            ).encode()
        )
        b1, b2 = recv_exact(conn, 2)
        opcode = b1 & 0x0F
        masked = (b2 & 0x80) != 0
        length = b2 & 0x7F
        if length == 126:
            length = struct.unpack("!H", recv_exact(conn, 2))[0]
        elif length == 127:
            length = struct.unpack("!Q", recv_exact(conn, 8))[0]
        assert opcode == 0x1, f"expected text frame opcode 1, got {opcode}"
        assert masked, "client frame MUST be masked per RFC 6455"
        mask_key = recv_exact(conn, 4)
        payload = bytearray(recv_exact(conn, length))
        for i in range(length):
            payload[i] ^= mask_key[i % 4]
        msg = json.loads(payload.decode("utf-8"))
        assert msg["type"] == "register_host", msg
        assert msg["host_id"] == "smoke-mac", msg

        # Echo >200 bytes back so 16-bit extended payload length (126) is exercised.
        msg["padding"] = "x" * 160
        out = json.dumps(msg).encode("utf-8")
        assert len(out) >= 200
        header = bytearray([0x81, 126]) + struct.pack("!H", len(out))
        conn.sendall(bytes(header) + out)

        # Wait until client disconnects cleanly on SIGTERM.
        conn.settimeout(3.0)
        try:
            conn.recv(64)
        except OSError:
            pass
    except Exception as exc:
        server_state["error"] = repr(exc)
    finally:
        server_state["done"] = True
        conn.close()
        srv.close()

t = threading.Thread(target=serve_once, daemon=True)
t.start()

proc = subprocess.Popen(
    [
        sys.executable,
        probe_py,
        "--url", f"ws://127.0.0.1:{port}/ws",
        "--host-id", "smoke-mac",
        "--host-name", "Smoke Mac",
        "--pubkey-b64", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        "--ready-file", ready_file,
    ],
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    text=True,
)

deadline = time.monotonic() + 3.0
while time.monotonic() < deadline and not os.path.exists(ready_file):
    if proc.poll() is not None:
        out, err = proc.communicate()
        raise AssertionError(f"probe exited early ({proc.returncode}): stdout={out!r} stderr={err!r}")
    time.sleep(0.05)

assert os.path.exists(ready_file), "ready_file was not created after register_host ack"
proc.terminate()
rc = proc.wait(timeout=3)
out, err = proc.communicate()
t.join(timeout=2)
assert rc == 0, f"expected clean exit 0 on SIGTERM, got {rc}; stderr={err!r}"
assert server_state["error"] is None, f"server error: {server_state['error']}"
PY

echo "[7/7] Testing verify-e2e.sh --plan CLI contracts..."
VERIFY_SH="$ROOT_DIR/scripts/verify-e2e.sh"

plan_core="$(bash "$VERIFY_SH" --profile ci-linux-core --plan)"
printf '%s\n' "$plan_core" | grep -q "^L0:rust-lint$" || fail "ci-linux-core --plan missing L0:rust-lint"
printf '%s\n' "$plan_core" | grep -q "^L0:rust-unit$" || fail "ci-linux-core --plan missing L0:rust-unit"
printf '%s\n' "$plan_core" | grep -q "^L0:account-signal-e2e$" || fail "ci-linux-core --plan missing L0:account-signal-e2e"
printf '%s\n' "$plan_core" | grep -q "^L1:signal-live-smoke$" || fail "ci-linux-core --plan missing L1:signal-live-smoke"

plan_ui="$(bash "$VERIFY_SH" --profile ci-ui --plan)"
printf '%s\n' "$plan_ui" | grep -q "^L0:preflight-ui$" || fail "ci-ui --plan missing L0:preflight-ui"
printf '%s\n' "$plan_ui" | grep -q "^L0:ext-lint$" || fail "ci-ui --plan missing L0:ext-lint"
printf '%s\n' "$plan_ui" | grep -q "^L0:ext-unit$" || fail "ci-ui --plan missing L0:ext-unit"
printf '%s\n' "$plan_ui" | grep -q "^L0:ui-verify$" || fail "ci-ui --plan missing L0:ui-verify"

plan_mac="$(bash "$VERIFY_SH" --profile ci-macos --plan)"
printf '%s\n' "$plan_mac" | grep -q "^L1:bridge-ipc-contract$" || fail "ci-macos --plan missing L1:bridge-ipc-contract"
printf '%s\n' "$plan_mac" | grep -q "^L2:package-macos$" || fail "ci-macos --plan missing L2:package-macos"
printf '%s\n' "$plan_mac" | grep -q "NOT IN PROFILE" || fail "ci-macos --plan must explicitly report L3 NOT IN PROFILE"
printf '%s\n' "$plan_mac" | grep -q "VideoToolbox hardware integration (local-mac only)" || fail "ci-macos --plan must name the excluded hardware tests"
python3 - "$ROOT_DIR" <<'PY'
import pathlib
import re
import sys

root = pathlib.Path(sys.argv[1])
hardware = set()
for path in sorted((root / "bridges/macos-host/Tests").rglob("*.swift")):
    tests = path.read_text()
    # Test bodies end at the next top-level declaration, so a helper or a
    # following test cannot accidentally mark this test as hardware-dependent.
    boundary = re.compile(r"(?m)^(?=@Test\b|@Suite\b|(?:private |internal |public )?func )")
    starts = list(re.finditer(r"(?m)^@Test[^\n]*\bfunc\s+(\w+)\(", tests))
    for match in starts:
        next_boundary = boundary.search(tests, match.end())
        end = next_boundary.start() if next_boundary else len(tests)
        body = tests[match.end():end]
        constructs_encoder = re.search(r"\b(?:VideoToolboxH264Encoder|makeHardwareEncoder)\s*\(", body)
        starts_media_bridge = "MediaBridge(" in body and re.search(r"\b\w+\.start\s*\(", body)
        if constructs_encoder or starts_media_bridge:
            hardware.add(match.group(1))

script = (root / "scripts/verify-e2e.sh").read_text()
skip = re.search(r"--skip '([^']+)'", script)
assert skip, "ci-macos must skip the real-hardware tests that can block in CoreMediaIO"
assert hardware, "expected at least one real-hardware encoder test"
assert set(skip.group(1).split("|")) == hardware, (
    f"ci-macos skip list is stale: skipped={skip.group(1)!r}, hardware={sorted(hardware)!r}"
)
step = re.search(r"(?ms)^step_swift_macos_unit\(\) \{.*?^\}", script).group()
branches = re.search(r'if \[\[ "\$PROFILE" == "ci-macos" \]\]; then\n(.*?)\n  else\n(.*?)\n  fi', step, re.S)
assert branches, "swift-macos-unit must branch on the ci-macos profile"
assert "--skip" in branches.group(1), "ci-macos branch must apply the hardware filter"
assert "--skip" not in branches.group(2), "local-mac must run the unfiltered hardware tests"
PY

plan_android="$(bash "$VERIFY_SH" --profile ci-android --plan)"
printf '%s\n' "$plan_android" | grep -q "^L0:preflight-android$" || fail "ci-android --plan missing L0:preflight-android"
printf '%s\n' "$plan_android" | grep -q "^L2:android-build$" || fail "ci-android --plan missing L2:android-build"

plan_l0="$(bash "$VERIFY_SH" --profile local-mac --stage L0 --plan)"
if printf '%s\n' "$plan_l0" | grep -q "^L[123]:"; then
  fail "local-mac --stage L0 --plan unexpectedly planned L1..L3: $plan_l0"
fi

set +e
bash "$VERIFY_SH" --bogus-flag --plan >/dev/null 2>&1
[[ $? -ne 0 ]] || fail "verify-e2e.sh accepted unknown flag"
set -e

echo "[8/8] Testing ERR trap diagnostics, curl blackhole timeout, and empty-stage Bash 3.2 safety..."
# 8a. Empty stage set under /bin/bash (Bash 3.2 on macOS) must not crash with unbound variable.
BASH_TO_TEST="/bin/bash"
empty_plan_out="$("$BASH_TO_TEST" "$VERIFY_SH" --profile ci-macos --stage L3 --plan 2>&1)" || fail "empty stage --plan failed under $BASH_TO_TEST: $empty_plan_out"
if [[ "$empty_plan_out" == *"unbound variable"* ]]; then
  fail "empty stage hit unbound variable: $empty_plan_out"
fi
printf '%s\n' "$empty_plan_out" | grep -q "NOT IN PROFILE" || fail "empty L3 --plan missing NOT IN PROFILE notice: $empty_plan_out"

empty_run_out="$("$BASH_TO_TEST" "$VERIFY_SH" --profile ci-ui --stage L2 2>&1)" || fail "empty stage run failed under $BASH_TO_TEST: $empty_run_out"
if [[ "$empty_run_out" == *"unbound variable"* ]]; then
  fail "empty stage run hit unbound variable: $empty_run_out"
fi

# 8b. ERR trap inside step function must fire on_err and emit FAIL table row.
set +e
err_trap_out="$(PATH="/usr/bin:/bin" bash "$VERIFY_SH" --profile ci-ui 2>&1)"
err_trap_rc=$?
set -e
[[ "$err_trap_rc" -ne 0 ]] || fail "expected preflight failure when cargo is absent from PATH"
[[ "$err_trap_out" == *"Verification failed (exit"* ]] || fail "ERR trap did not fire inside function failure: $err_trap_out"
[[ "$err_trap_out" == *"| L0 | preflight-ui | FAIL |"* ]] || fail "ERR trap did not emit FAIL summary row: $err_trap_out"

# 8c. check_http_ok must enforce a bounded curl timeout against a wedged blackhole server.
python3 - "$COMMON_SH" <<'PY'
import socket
import subprocess
import sys
import threading
import time

common_sh = sys.argv[1]
srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
srv.bind(("127.0.0.1", 0))
srv.listen(1)
port = srv.getsockname()[1]

stop_ev = threading.Event()
def blackhole():
    conn, _ = srv.accept()
    stop_ev.wait(timeout=8.0)
    conn.close()
    srv.close()

t = threading.Thread(target=blackhole, daemon=True)
t.start()

t0 = time.monotonic()
res = subprocess.run(
    ["bash", "-c", f'source "{common_sh}" && check_http_ok "http://127.0.0.1:{port}/healthz"'],
    capture_output=True,
    text=True,
    timeout=6,
)
elapsed = time.monotonic() - t0
stop_ev.set()
t.join(timeout=2)
assert res.returncode != 0, "check_http_ok unexpectedly succeeded on blackhole socket"
assert elapsed < 3.5, f"check_http_ok hung for {elapsed:.2f}s without bounded curl timeout"
PY

echo "verify_runner_test.sh: ALL PASSED"
