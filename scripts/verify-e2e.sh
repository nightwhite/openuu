#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
NSH_BIN="${NSH_BIN:-$ROOT_DIR/reference/nsh/target/debug/nsh}"

echo "=== [1/6] Rust workspace & NSH native extension tests ==="
cargo test --manifest-path "$ROOT_DIR/Cargo.toml" --locked --workspace
cargo test --manifest-path "$ROOT_DIR/crates/rsdesk-nsh-ext/Cargo.toml" --locked

echo "=== [2/6] macOS Swift bridge tests & VideoToolbox hardware check ==="
swift test --package-path "$ROOT_DIR/bridges/macos-host"
swift build --package-path "$ROOT_DIR/bridges/macos-host" --product rsdesk-bridge-host
swift build --package-path "$ROOT_DIR/bridges/macos-host" --product rsdesk-helper
BRIDGE_BIN_DIR="$(swift build --package-path "$ROOT_DIR/bridges/macos-host" --show-bin-path)"
"$BRIDGE_BIN_DIR/rsdesk-bridge-host" --encode-selftest
"$BRIDGE_BIN_DIR/rsdesk-bridge-host" --check-permissions

echo "=== [3/6] macOS shell tests & standalone .app bundle ==="
swift test --package-path "$ROOT_DIR/apps/macos"
bash "$ROOT_DIR/apps/macos/scripts/package-macos.sh"

echo "=== [4/6] iOS unit tests & arm64-apple-ios15.0 compile/link check ==="
bash "$ROOT_DIR/apps/ios/scripts/verify-ios-build.sh"

echo "=== [5/6] NSH shared UI type check & headless tests ==="
if [[ ! -x "$NSH_BIN" ]]; then
  cargo build --manifest-path "$ROOT_DIR/reference/nsh/Cargo.toml" -p nsh-cli
fi
(
  cd "$ROOT_DIR"
  "$NSH_BIN" check ui
  "$NSH_BIN" test ui
)

echo "=== [6/6] Local loopback smoke test (rsdesk-signal + rsdesk-hostd + live WebRTC + SIGKILL recovery) ==="
cargo build --manifest-path "$ROOT_DIR/Cargo.toml" --locked -p rsdesk-signal -p rsdesk-hostd
cargo build --manifest-path "$ROOT_DIR/crates/rsdesk-nsh-ext/Cargo.toml" --locked --example loopback_smoke
SMOKE_DIR="$(mktemp -d)"
SIG_PID=""
HOSTD_PID=""
cleanup() {
  [[ -n "$HOSTD_PID" ]] && kill -9 "$HOSTD_PID" 2>/dev/null || true
  [[ -n "$SIG_PID" ]] && kill -9 "$SIG_PID" 2>/dev/null || true
  rm -rf "$SMOKE_DIR"
}
trap cleanup EXIT

SIGNAL_PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"

RSDESK_SIGNAL_BIND="127.0.0.1:$SIGNAL_PORT" \
RSDESK_STUN_URLS="stun:127.0.0.1:3478" \
RSDESK_TURN_SECRET="smoke-turn-secret" \
RSDESK_TURN_URLS="turns:turn.example.com:5349?transport=tcp" \
  "$ROOT_DIR/target/debug/rsdesk-signal" >"$SMOKE_DIR/signal.log" 2>&1 &
SIG_PID=$!

for _ in $(seq 1 40); do
  if curl -sf "http://127.0.0.1:$SIGNAL_PORT/healthz" >/dev/null; then
    break
  fi
  sleep 0.1
done
curl -sf "http://127.0.0.1:$SIGNAL_PORT/healthz" | grep -q "ok"
HTTP_NO_HOST="$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$SIGNAL_PORT/v1/ice-config?user=smoke")"
test "$HTTP_NO_HOST" = "403"

RSDESK_DATA_DIR="$SMOKE_DIR/data" \
RSDESK_SIGNAL_URL="ws://127.0.0.1:$SIGNAL_PORT/ws" \
RSDESK_HOST_ID="smoke-mac" \
RSDESK_HOST_NAME="Smoke Mac" \
RSDESK_BRIDGE_BIN="$BRIDGE_BIN_DIR/rsdesk-bridge-host" \
RSDESK_HELPER_BIN="$BRIDGE_BIN_DIR/rsdesk-helper" \
  "$ROOT_DIR/target/debug/rsdesk-hostd" >"$SMOKE_DIR/hostd.log" 2>&1 &
HOSTD_PID=$!

for _ in $(seq 1 40); do
  if [[ -S "$SMOKE_DIR/data/hostd.sock" ]] && curl -sf "http://127.0.0.1:$SIGNAL_PORT/v1/hosts" | grep -q "smoke-mac"; then
    break
  fi
  sleep 0.1
done
curl -sf "http://127.0.0.1:$SIGNAL_PORT/v1/ice-config?user=smoke&host_id=smoke-mac" | python3 -c "import sys,json; d=json.load(sys.stdin); assert d['stun'] and d['turn'][0]['credential']"

PAIR_CODE="$(python3 - "$SMOKE_DIR/data/hostd.sock" "$SIGNAL_PORT" <<'PY'
import json, socket, sys, urllib.request
sock_path, port = sys.argv[1], sys.argv[2]
with urllib.request.urlopen(f"http://127.0.0.1:{port}/v1/hosts") as resp:
    hosts = json.loads(resp.read().decode())
assert any(h["host_id"] == "smoke-mac" for h in hosts), hosts

with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
    s.connect(sock_path)
    s.sendall(b'{"op":"status"}\n')
    status = json.loads(s.makefile().readline())
assert status["host_id"] == "smoke-mac", status
s2 = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s2.connect(sock_path)
s2.sendall(b'{"op":"start_pairing"}\n')
pair = json.loads(s2.makefile().readline())
s2.close()
assert len(pair["code_6digit"]) == 6, pair
print(pair["code_6digit"])
PY
)"

mkdir -p "$SMOKE_DIR/ctrl"
"$ROOT_DIR/crates/rsdesk-nsh-ext/target/debug/examples/loopback_smoke" \
  "ws://127.0.0.1:$SIGNAL_PORT/ws" \
  "smoke-mac" \
  "$PAIR_CODE" \
  "$SMOKE_DIR/ctrl"

# Simulate abrupt SIGKILL crash with an unsettled display mode row in SQLite, then verify restart cleanup
python3 - "$SMOKE_DIR/data/rsdesk.sqlite" "$BRIDGE_BIN_DIR/rsdesk-bridge-host" <<'PY'
import json, sqlite3, subprocess, sys
db_path, bridge_bin = sys.argv[1], sys.argv[2]
proc = subprocess.Popen([bridge_bin], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
proc.stdin.write('{"id":1,"op":"list_display_modes"}\n')
proc.stdin.flush()
resp = json.loads(proc.stdout.readline())
proc.terminate()
proc.wait(timeout=5)
modes = resp["data"]
assert modes, f"expected online display modes: {resp}"
first = modes[0]
conn = sqlite3.connect(db_path)
conn.execute(
    "INSERT OR REPLACE INTO saved_display_modes (display_id, mode_json, saved_at) VALUES (?, ?, 1)",
    (first["displayID"], json.dumps(first))
)
conn.commit()
conn.close()
PY

kill -9 "$HOSTD_PID"
wait "$HOSTD_PID" 2>/dev/null || true
HOSTD_PID=""

RSDESK_DATA_DIR="$SMOKE_DIR/data" \
RSDESK_SIGNAL_URL="ws://127.0.0.1:$SIGNAL_PORT/ws" \
RSDESK_HOST_ID="smoke-mac" \
RSDESK_HOST_NAME="Smoke Mac" \
RSDESK_BRIDGE_BIN="$BRIDGE_BIN_DIR/rsdesk-bridge-host" \
RSDESK_HELPER_BIN="$BRIDGE_BIN_DIR/rsdesk-helper" \
  "$ROOT_DIR/target/debug/rsdesk-hostd" >"$SMOKE_DIR/hostd-restart.log" 2>&1 &
HOSTD_PID=$!

for _ in $(seq 1 40); do
  if [[ -S "$SMOKE_DIR/data/hostd.sock" ]] && grep -q "recovered" "$SMOKE_DIR/hostd-restart.log"; then
    break
  fi
  sleep 0.1
done
grep -q "recovered" "$SMOKE_DIR/hostd-restart.log"
echo "Loopback signal + hostd + hostd.sock + SIGKILL startup recovery PASSED"

echo "=== Environment-gated targets status ==="
if xcodebuild -project "$ROOT_DIR/apps/ios/RSDesk.xcodeproj" -scheme RSDesk -showdestinations 2>&1 | grep -q "iOS 26.5 is not installed"; then
  echo "SKIPPED [iOS xcodebuild scheme]: Xcode iOS 26.5 platform support not installed (run: xcodebuild -downloadPlatform iOS)"
else
  xcodebuild -project "$ROOT_DIR/apps/ios/RSDesk.xcodeproj" -scheme RSDesk -sdk iphoneos -destination 'generic/platform=iOS' -configuration Debug CODE_SIGNING_ALLOWED=YES build
fi

if [[ -n "${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}" ]] && command -v gradle >/dev/null 2>&1; then
  (cd "$ROOT_DIR/apps/android" && gradle testDebugUnitTest assembleDebug)
else
  echo "SKIPPED [Android Gradle build/test]: Android SDK (ANDROID_HOME) and gradle are not installed on this machine"
fi

if command -v turnserver >/dev/null 2>&1 || docker info >/dev/null 2>&1; then
  echo "AVAILABLE [Coturn relay]: ready for live TURN probe via deploy/coturn/docker-compose.yml"
else
  echo "SKIPPED [Coturn relay live probe]: turnserver missing and Docker daemon is not running"
fi
