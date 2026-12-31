#!/usr/bin/env bash
set -Eeuo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# shellcheck source=scripts/lib/verify_common.sh
source "$ROOT_DIR/scripts/lib/verify_common.sh"

PROFILE=""
STAGE="all"
WITH_IOS=0
WITH_ANDROID=0
WITH_COTURN=0
WITH_DOCKER=0
PLAN_ONLY=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --profile)
      [[ $# -ge 2 ]] || { echo "--profile requires a value" >&2; exit 2; }
      PROFILE="$2"
      shift 2
      ;;
    --stage)
      [[ $# -ge 2 ]] || { echo "--stage requires a value" >&2; exit 2; }
      STAGE="$2"
      shift 2
      ;;
    --with-ios)
      WITH_IOS=1
      shift
      ;;
    --with-android)
      WITH_ANDROID=1
      shift
      ;;
    --with-coturn)
      WITH_COTURN=1
      shift
      ;;
    --with-docker)
      WITH_DOCKER=1
      shift
      ;;
    --plan)
      PLAN_ONLY=1
      shift
      ;;
    -h|--help)
      cat <<'USAGE'
Usage: scripts/verify-e2e.sh [--profile <name>] [--stage <L0|L1|L2|L3|all>]
                             [--with-ios] [--with-android] [--with-coturn] [--with-docker]
                             [--plan]
Profiles: ci-linux, ci-linux-core, ci-ui, ci-macos, ci-ios, ci-android, local-mac
USAGE
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

if [[ -z "$PROFILE" ]]; then
  case "$(uname -s)" in
    Darwin) PROFILE="local-mac" ;;
    Linux) PROFILE="ci-linux" ;;
    *)
      echo "Unsupported OS '$(uname -s)'; pass --profile explicitly" >&2
      exit 2
      ;;
  esac
fi

NSH_BIN="${NSH_BIN:-$ROOT_DIR/reference/nsh/target/debug/nsh}"
ACTIVE_BG_PIDS=()
ACTIVE_LOG_FILES=()
ACTIVE_TMP_DIRS=()
ACTIVE_DOCKER_NAMES=()
ACTIVE_DOCKER_NETWORKS=()
ACTIVE_PG_DBS=()
SMOKE_DIR=""
SIG_PID=""
HOSTD_PID=""
WS_PID=""
SIGNAL_PORT=""
SMOKE_PG_DB=""
SMOKE_PG_URL=""
BRIDGE_BIN_DIR=""
VERIFY_STARTED=0
VERIFY_COMPLETE=0
CURRENT_GATE=""
CURRENT_STEP=""
CURRENT_START_S=""

dump_active_logs() {
  local f
  for f in "${ACTIVE_LOG_FILES[@]+"${ACTIVE_LOG_FILES[@]}"}"; do
    if [[ -f "$f" ]]; then
      dump_log_file "$(basename "$f")" "$f"
    fi
  done
}

cleanup() {
  local p d c
  for p in "${ACTIVE_BG_PIDS[@]+"${ACTIVE_BG_PIDS[@]}"}"; do
    stop_bg_clean "$p"
  done
  for c in "${ACTIVE_DOCKER_NAMES[@]+"${ACTIVE_DOCKER_NAMES[@]}"}"; do
    docker rm -f "$c" >/dev/null 2>&1 || true
  done
  for c in "${ACTIVE_DOCKER_NETWORKS[@]+"${ACTIVE_DOCKER_NETWORKS[@]}"}"; do
    docker network rm "$c" >/dev/null 2>&1 || true
  done
  for d in "${ACTIVE_PG_DBS[@]+"${ACTIVE_PG_DBS[@]}"}"; do
    verify_pg_drop_scratch_db "$d"
  done
  for d in "${ACTIVE_TMP_DIRS[@]+"${ACTIVE_TMP_DIRS[@]}"}"; do
    rm -rf "$d"
  done
}

on_exit() {
  local rc=$?
  set +eu
  if [[ "$rc" -ne 0 && "$PLAN_ONLY" -eq 0 && "$VERIFY_STARTED" -eq 1 && "$VERIFY_COMPLETE" -eq 0 ]]; then
    if [[ -n "${CURRENT_STEP:-}" ]]; then
      local end_s dur_s
      end_s="$(python3 -c 'import time; print(int(time.monotonic()))' 2>/dev/null || echo 0)"
      dur_s=$((end_s - ${CURRENT_START_S:-$end_s}))
      if [[ "$dur_s" -lt 0 ]]; then
        dur_s=0
      fi
      record_stage_result "$CURRENT_GATE" "$CURRENT_STEP" "FAIL" "$dur_s"
      CURRENT_GATE=""
      CURRENT_STEP=""
      CURRENT_START_S=""
    fi
    echo "Verification failed (exit $rc). Dumping active diagnostics..." >&2
    dump_active_logs
    emit_summary_markdown "${GITHUB_STEP_SUMMARY:-}"
  fi
  cleanup
  exit "$rc"
}

trap on_exit EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

PLANNED_RAW="$(resolve_profile_steps "$PROFILE" "$STAGE" "$WITH_IOS" "$WITH_ANDROID" "$WITH_COTURN" "$WITH_DOCKER")"
PLANNED_STEPS=()
while IFS= read -r line; do
  [[ -n "$line" ]] && PLANNED_STEPS+=("$line")
done <<< "$PLANNED_RAW"

if [[ "$PLAN_ONLY" -eq 1 ]]; then
  for item in "${PLANNED_STEPS[@]+"${PLANNED_STEPS[@]}"}"; do
    printf '%s\n' "$item"
  done
  case "$PROFILE" in
    ci-*)
      printf '# NOT IN PROFILE (%s): L3:hardware-encode-selftest, L3:permissions-strict-true, L3:real-loopback-smoke, L3:sigkill-ledger-recovery\n' "$PROFILE"
      if [[ "$PROFILE" == "ci-macos" ]]; then
        printf '# NOT IN PROFILE (ci-macos): L0:swift-macos-unit VideoToolbox hardware integration (local-mac only)\n'
      fi
      ;;
  esac
  exit 0
fi

ensure_nsh_cli() {
  if [[ ! -x "$NSH_BIN" ]]; then
    cargo build --manifest-path "$ROOT_DIR/reference/nsh/Cargo.toml" --locked -p nsh-cli
  fi
  # CARGO_TARGET_DIR redirects build output away from the workspace target/ tree
  # (used by self-hosted CI runners for persistent caching); expose the binary at
  # the conventional path the rest of this script expects.
  if [[ ! -x "$NSH_BIN" && -n "${CARGO_TARGET_DIR:-}" && -x "$CARGO_TARGET_DIR/debug/nsh" ]]; then
    mkdir -p "$(dirname "$NSH_BIN")"
    ln -sf "$CARGO_TARGET_DIR/debug/nsh" "$NSH_BIN"
  fi
}

ensure_bridge_bins() {
  if [[ -z "$BRIDGE_BIN_DIR" ]]; then
    bash "$ROOT_DIR/bridges/macos-host/scripts/build-screen-codec.sh"
    swift build --package-path "$ROOT_DIR/bridges/macos-host" --product openuu-bridge-host -j "${OPENUU_SWIFT_JOBS:-8}"
    swift build --package-path "$ROOT_DIR/bridges/macos-host" --product openuu-helper -j "${OPENUU_SWIFT_JOBS:-8}"
    BRIDGE_BIN_DIR="$(swift build --package-path "$ROOT_DIR/bridges/macos-host" --show-bin-path)"
  fi
}

resolve_gradle_bin() {
  if [[ -x "$ROOT_DIR/apps/android/gradlew" ]]; then
    printf '%s\n' "$ROOT_DIR/apps/android/gradlew"
  elif command -v gradle >/dev/null 2>&1; then
    command -v gradle
  else
    echo "Missing executable apps/android/gradlew and 'gradle' on PATH" >&2
    return 1
  fi
}

step_preflight_ui() {
  require_ui_deps "$ROOT_DIR"
  command -v cargo >/dev/null 2>&1 || { echo "Missing cargo on PATH" >&2; return 1; }
  command -v python3 >/dev/null 2>&1 || { echo "Missing python3 on PATH" >&2; return 1; }
}

step_preflight_android() {
  require_ui_deps "$ROOT_DIR"
  [[ -n "${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}" ]] || {
    echo "Missing ANDROID_HOME / ANDROID_SDK_ROOT" >&2
    return 1
  }
  resolve_gradle_bin >/dev/null
  java -version >/dev/null 2>&1 || {
    echo "Missing working Java runtime (JDK 17 required)" >&2
    return 1
  }
}

step_rust_lint() {
  cargo fmt --manifest-path "$ROOT_DIR/Cargo.toml" --all -- --check
  cargo clippy --manifest-path "$ROOT_DIR/Cargo.toml" --locked --workspace --all-targets -- -D warnings
}

step_ext_lint() {
  rustfmt --edition 2024 --check \
    "$ROOT_DIR"/crates/openuu-nsh-ext/build.rs \
    "$ROOT_DIR"/crates/openuu-nsh-ext/src/*.rs \
    "$ROOT_DIR"/crates/openuu-nsh-ext/tests/*.rs \
    "$ROOT_DIR"/crates/openuu-nsh-ext/examples/*.rs
  cargo clippy --manifest-path "$ROOT_DIR/crates/openuu-nsh-ext/Cargo.toml" --locked --all-targets -- -D warnings
}

step_rust_unit() {
  cargo test --manifest-path "$ROOT_DIR/Cargo.toml" --locked --workspace
  # Not a workspace member. The two fuzz_artifact_test cases need input files the release does not
  # ship, and test_assoc_unreliable_rexmit_unordered_fragment flakes on a busy runner
  # (third_party/webrtc-sctp/OPENUU.md).
  cargo test --manifest-path "$ROOT_DIR/third_party/webrtc-sctp/Cargo.toml" --lib \
    -- --skip fuzz_artifact_test --skip test_assoc_unreliable_rexmit_unordered_fragment
}

step_account_signal_e2e() {
  cargo test --manifest-path "$ROOT_DIR/Cargo.toml" --locked -p openuu-server --test account_flow
  cargo test --manifest-path "$ROOT_DIR/Cargo.toml" --locked -p openuu-hostd --test account_host_flow
}

step_ext_unit() {
  cargo test --manifest-path "$ROOT_DIR/crates/openuu-nsh-ext/Cargo.toml" --locked
}

step_ui_verify() {
  require_ui_deps "$ROOT_DIR"
  ensure_nsh_cli
  (
    cd "$ROOT_DIR"
    "$NSH_BIN" check ui
    "$NSH_BIN" test ui
  )
}

step_swift_macos_unit() {
  # Both packages use Swift Testing only. Skip SwiftPM's empty XCTest runner and
  # fail with process samples instead of waiting for the job's two-hour limit.
  # VideoToolbox session creation can block forever in AVFoundation/CoreMediaIO
  # device discovery on hosted runners (sample: synchronous XPC in
  # CMIODALExtensionSession). Keep hardware integration cases in local-mac,
  # where the full encoder contract must still pass; the pure keyframe-refeed
  # scheduler test remains in ci-macos.
  bash "$ROOT_DIR/bridges/macos-host/scripts/build-screen-codec.sh"
  if [[ "$PROFILE" == "ci-macos" ]]; then
    echo "NOT IN PROFILE (ci-macos): VideoToolbox hardware integration (run by local-mac)"
    python3 "$ROOT_DIR/scripts/lib/run_with_timeout.py" "${OPENUU_SWIFT_TEST_TIMEOUT:-300}" \
      swift test --package-path "$ROOT_DIR/bridges/macos-host" -j "${OPENUU_SWIFT_JOBS:-8}" --disable-xctest \
      --skip HardwareEncoderTests
  else
    python3 "$ROOT_DIR/scripts/lib/run_with_timeout.py" "${OPENUU_SWIFT_TEST_TIMEOUT:-300}" \
      swift test --package-path "$ROOT_DIR/bridges/macos-host" -j "${OPENUU_SWIFT_JOBS:-8}" --disable-xctest
  fi
  python3 "$ROOT_DIR/scripts/lib/run_with_timeout.py" "${OPENUU_SWIFT_TEST_TIMEOUT:-300}" \
    swift test --package-path "$ROOT_DIR/apps/macos" -j "${OPENUU_SWIFT_JOBS:-8}" --disable-xctest
}

step_swift_ios_unit() {
  swift test --package-path "$ROOT_DIR/apps/ios" -j "${OPENUU_SWIFT_JOBS:-8}"
}

_ephemeral_port() {
  python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()'
}

_check_hostd_ready() {
  local sock="$1" port="$2" host_id="$3"
  [[ -S "$sock" ]] && curl -sf --connect-timeout 1 --max-time 2 "http://127.0.0.1:$port/v1/hosts" | grep -q "$host_id"
}

_check_hostd_recovered() {
  local sock="$1" log="$2"
  [[ -S "$sock" ]] && grep -q "recovered" "$log"
}

step_signal_live_smoke() {
  cargo build --manifest-path "$ROOT_DIR/Cargo.toml" --locked -p openuu-server
  local tmp_dir port sig_log ws_log ready_file sig_pid ws_pid pg_db pg_url
  tmp_dir="$(mktemp -d)"
  ACTIVE_TMP_DIRS+=("$tmp_dir")
  sig_log="$tmp_dir/signal.log"
  ws_log="$tmp_dir/ws-probe.log"
  ready_file="$tmp_dir/ws.ready"
  ACTIVE_LOG_FILES+=("$sig_log" "$ws_log")

  pg_db="openuu_smoke_live_$$_$(python3 -c 'import secrets; print(secrets.token_hex(6))')"
  ACTIVE_PG_DBS+=("$pg_db")
  pg_url="$(verify_pg_create_scratch_db "$pg_db")"
  echo "signal-live-smoke using PostgreSQL scratch database $pg_db"

  port="$(_ephemeral_port)"
  start_supervised_bg sig_pid "$sig_log" \
    env \
      OPENUU_DATABASE_URL="$pg_url" \
      OPENUU_SERVER_BIND="127.0.0.1:$port" \
      OPENUU_STUN_URLS="stun:127.0.0.1:3478" \
      OPENUU_TURN_SECRET="smoke-turn-secret" \
      OPENUU_TURN_URLS="turns:turn.example.com:5349?transport=tcp" \
      "$(ws_debug_bin "$ROOT_DIR" openuu-server)"
  ACTIVE_BG_PIDS+=("$sig_pid")

  wait_for_condition_or_die "$sig_pid" "openuu-server" "$sig_log" 50 0.1 check_http_ok "http://127.0.0.1:$port/healthz"

  # Default production mode disables legacy /v1/hosts and exposes v2 account metadata.
  curl -sf --connect-timeout 1 --max-time 5 "http://127.0.0.1:$port/v2/server-info" \
    | python3 -c "import sys,json; d=json.load(sys.stdin); assert d['protocol_version'] == 2 and d['allow_legacy_mode'] is False, d"
  local http_legacy_off
  http_legacy_off="$(curl -s --connect-timeout 1 --max-time 5 -o /dev/null -w '%{http_code}' "http://127.0.0.1:$port/v1/hosts")"
  test "$http_legacy_off" = "404"
  stop_bg_clean "$sig_pid"

  # Now exercise explicit legacy-mode smoke compatibility when OPENUU_ALLOW_LEGACY_MODE=1.
  port="$(_ephemeral_port)"
  start_supervised_bg sig_pid "$sig_log" \
    env \
      OPENUU_DATABASE_URL="$pg_url" \
      OPENUU_ALLOW_LEGACY_MODE="1" \
      OPENUU_SERVER_BIND="127.0.0.1:$port" \
      OPENUU_STUN_URLS="stun:127.0.0.1:3478" \
      OPENUU_TURN_SECRET="smoke-turn-secret" \
      OPENUU_TURN_URLS="turns:turn.example.com:5349?transport=tcp" \
      "$(ws_debug_bin "$ROOT_DIR" openuu-server)"
  ACTIVE_BG_PIDS+=("$sig_pid")

  wait_for_condition_or_die "$sig_pid" "openuu-server" "$sig_log" 50 0.1 check_http_ok "http://127.0.0.1:$port/healthz"

  local http_no_host
  http_no_host="$(curl -s --connect-timeout 1 --max-time 5 -o /dev/null -w '%{http_code}' "http://127.0.0.1:$port/v1/ice-config?user=smoke")"
  test "$http_no_host" = "403"

  start_supervised_bg ws_pid "$ws_log" \
    python3 "$ROOT_DIR/scripts/lib/ws_register_probe.py" \
      --url "ws://127.0.0.1:$port/ws" \
      --host-id "smoke-mac" \
      --host-name "Smoke Mac" \
      --pubkey-b64 "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=" \
      --ready-file "$ready_file"
  ACTIVE_BG_PIDS+=("$ws_pid")

  wait_for_condition_or_die "$ws_pid" "ws-register-probe" "$ws_log" 50 0.1 test -f "$ready_file"

  curl -sf --connect-timeout 1 --max-time 5 "http://127.0.0.1:$port/v1/hosts" | grep -q "smoke-mac"
  curl -sf --connect-timeout 1 --max-time 5 "http://127.0.0.1:$port/v1/ice-config?user=smoke&host_id=smoke-mac" \
    | python3 -c "import sys,json; d=json.load(sys.stdin); assert d['stun'] and d['turn'][0]['credential'], d"

  stop_bg_clean "$ws_pid"
  stop_bg_clean "$sig_pid"
}

step_bridge_ipc_contract() {
  ensure_bridge_bins
  "$BRIDGE_BIN_DIR/openuu-bridge-host" --check-permissions \
    | python3 -c "import sys,json; d=json.load(sys.stdin); assert all(isinstance(d.get(k), bool) for k in ('screenRecording','accessibility','screenLocked')), d"
}

step_signal_docker_smoke() {
  docker info >/dev/null 2>&1 || {
    echo "Docker daemon is not running (required for signal-docker-smoke)" >&2
    return 1
  }
  local cname="openuu-server-smoke-$$"
  local pgname="openuu-server-pg-$$"
  local netname="openuu-server-net-$$"
  local port
  port="$(_ephemeral_port)"
  docker build -f "$ROOT_DIR/deploy/coturn/Dockerfile.signal" -t openuu-server:verify "$ROOT_DIR"
  ACTIVE_DOCKER_NAMES+=("$cname" "$pgname")
  docker network create "$netname" >/dev/null
  ACTIVE_DOCKER_NETWORKS+=("$netname")
  # Scratch PostgreSQL sidecar: the signal server requires OPENUU_DATABASE_URL and
  # migrates its own schema on boot. POSTGRES_HOST_AUTH_METHOD=trust is confined to
  # this throwaway private network.
  docker run -d --name "$pgname" --network "$netname" \
    -e POSTGRES_HOST_AUTH_METHOD=trust \
    postgres:16-alpine >/dev/null
  local pg_ready=0 i
  for i in $(seq 1 200); do
    if [[ "$(docker inspect -f '{{.State.Running}}' "$pgname" 2>/dev/null || echo false)" != "true" ]]; then
      echo "PostgreSQL sidecar exited unexpectedly" >&2
      docker logs "$pgname" >&2 || true
      docker rm -f "$pgname" >/dev/null 2>&1 || true
      docker network rm "$netname" >/dev/null 2>&1 || true
      return 1
    fi
    if docker exec "$pgname" pg_isready -h 127.0.0.1 -U postgres -q >/dev/null 2>&1; then
      pg_ready=1
      break
    fi
    sleep 0.5
  done
  if [[ "$pg_ready" -ne 1 ]]; then
    echo "PostgreSQL sidecar failed to become ready" >&2
    docker logs "$pgname" >&2 || true
    docker rm -f "$pgname" >/dev/null 2>&1 || true
    docker network rm "$netname" >/dev/null 2>&1 || true
    return 1
  fi
  docker run -d --name "$cname" --network "$netname" -p "127.0.0.1:$port:8443" \
    -e OPENUU_SERVER_BIND="0.0.0.0:8443" \
    -e OPENUU_DATABASE_URL="postgres://postgres@$pgname:5432/postgres" \
    -e OPENUU_TURN_SECRET="smoke-turn-secret" \
    -e OPENUU_STUN_URLS="stun:127.0.0.1:3478" \
    openuu-server:verify >/dev/null

  local ok=0 i
  for i in $(seq 1 120); do
    if [[ "$(docker inspect -f '{{.State.Running}}' "$cname" 2>/dev/null || echo false)" != "true" ]]; then
      echo "openuu-server container exited unexpectedly" >&2
      docker logs "$cname" >&2 || true
      docker rm -f "$cname" "$pgname" >/dev/null 2>&1 || true
      docker network rm "$netname" >/dev/null 2>&1 || true
      return 1
    fi
    if check_http_ok "http://127.0.0.1:$port/healthz"; then
      ok=1
      break
    fi
    sleep 0.5
  done
  if [[ "$ok" -ne 1 ]]; then
    docker logs "$cname" >&2 || true
    docker rm -f "$cname" "$pgname" >/dev/null 2>&1 || true
    docker network rm "$netname" >/dev/null 2>&1 || true
    return 1
  fi
  docker rm -f "$cname" "$pgname" >/dev/null 2>&1 || true
  docker network rm "$netname" >/dev/null 2>&1 || true
}

step_package_macos() {
  local arch="${OPENUU_MACOS_ARCH:-arm64}" out="$ROOT_DIR/build/macos"
  [[ "$arch" == "arm64" ]] || out="$out-$arch"
  out="${OPENUU_MACOS_OUT:-$out}"
  OPENUU_MACOS_OUT="$out" bash "$ROOT_DIR/apps/macos/scripts/package-macos.sh"
  if [[ "$PROFILE" == "local-mac" ]]; then
    # NSRunningApplication requires a logged-in graphical session.
    swift "$ROOT_DIR/scripts/tests/bridge_launch.swift" "$out/openuu.app/Contents/MacOS/openuu-bridge-host"
  fi
}

step_ios_build() {
  bash "$ROOT_DIR/apps/ios/scripts/build-ios-deps.sh"
  OPENUU_IOS_CODESIGNING="${OPENUU_IOS_CODESIGNING:-NO}" bash "$ROOT_DIR/apps/ios/scripts/verify-ios-build.sh" --xcode
}

step_android_build() {
  local gradle_bin
  gradle_bin="$(resolve_gradle_bin)"
  bash "$ROOT_DIR/apps/android/scripts/build-android-deps.sh" --no-dev
  [[ -f "$ROOT_DIR/apps/android/app/libs/nsh.aar" ]] || {
    echo "Missing apps/android/app/libs/nsh.aar after build-android-deps.sh" >&2
    return 1
  }
  [[ -d "$ROOT_DIR/apps/android/app/src/main/assets/nsh" ]] || {
    echo "Missing apps/android/app/src/main/assets/nsh after build-android-deps.sh" >&2
    return 1
  }
  (
    cd "$ROOT_DIR/apps/android"
    "$gradle_bin" --no-daemon testDebugUnitTest assembleDebug
  )
  [[ -f "$ROOT_DIR/apps/android/app/build/outputs/apk/debug/app-debug.apk" ]] || {
    echo "Missing app-debug.apk after assembleDebug" >&2
    return 1
  }
}

step_hardware_encode_selftest() {
  ensure_bridge_bins
  local out
  out="$("$BRIDGE_BIN_DIR/openuu-bridge-host" --encode-selftest)"
  echo "$out"
  grep -q "hardware=true" <<< "$out"
}

step_permissions_strict_true() {
  ensure_bridge_bins
  local status_json
  status_json="$("$BRIDGE_BIN_DIR/openuu-bridge-host" --check-permissions)"
  if ! python3 - "$status_json" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
assert d.get("screenRecording") is True, d
assert d.get("accessibility") is True, d
assert d.get("screenLocked") is False, d
PY
  then
    echo "macOS TCC permissions or screen state failed strict check for: $BRIDGE_BIN_DIR/openuu-bridge-host" >&2
    echo "Grant Screen Recording & Accessibility in System Settings -> Privacy & Security (got: $status_json)" >&2
    return 1
  fi
}

_start_local_smoke_stack() {
  ensure_bridge_bins
  cargo build --manifest-path "$ROOT_DIR/Cargo.toml" --locked -p openuu-server -p openuu-hostd
  cargo build --manifest-path "$ROOT_DIR/crates/openuu-nsh-ext/Cargo.toml" --locked --example loopback_smoke

  SMOKE_DIR="$(mktemp -d)"
  ACTIVE_TMP_DIRS+=("$SMOKE_DIR")
  ACTIVE_LOG_FILES+=("$SMOKE_DIR/signal.log" "$SMOKE_DIR/hostd.log" "$SMOKE_DIR/hostd-restart.log")
  SIGNAL_PORT="$(_ephemeral_port)"
  SMOKE_PG_DB="openuu_smoke_stack_$$_$(python3 -c 'import secrets; print(secrets.token_hex(6))')"
  ACTIVE_PG_DBS+=("$SMOKE_PG_DB")
  SMOKE_PG_URL="$(verify_pg_create_scratch_db "$SMOKE_PG_DB")"

  start_supervised_bg SIG_PID "$SMOKE_DIR/signal.log" \
    env \
      OPENUU_DATABASE_URL="$SMOKE_PG_URL" \
      OPENUU_ALLOW_LEGACY_MODE="1" \
      OPENUU_SERVER_BIND="127.0.0.1:$SIGNAL_PORT" \
      OPENUU_STUN_URLS="stun:127.0.0.1:3478" \
      OPENUU_TURN_SECRET="smoke-turn-secret" \
      OPENUU_TURN_URLS="turns:turn.example.com:5349?transport=tcp" \
      "$(ws_debug_bin "$ROOT_DIR" openuu-server)"
  ACTIVE_BG_PIDS+=("$SIG_PID")
  wait_for_condition_or_die "$SIG_PID" "openuu-server" "$SMOKE_DIR/signal.log" 50 0.1 check_http_ok "http://127.0.0.1:$SIGNAL_PORT/healthz"

  start_supervised_bg HOSTD_PID "$SMOKE_DIR/hostd.log" \
    env \
      OPENUU_DATA_DIR="$SMOKE_DIR/data" \
      OPENUU_FORCE_LEGACY_ENV="1" \
      OPENUU_SERVER_URL="ws://127.0.0.1:$SIGNAL_PORT/ws" \
      OPENUU_HOST_ID="smoke-mac" \
      OPENUU_HOST_NAME="Smoke Mac" \
      OPENUU_BRIDGE_BIN="$BRIDGE_BIN_DIR/openuu-bridge-host" \
      OPENUU_HELPER_BIN="$BRIDGE_BIN_DIR/openuu-helper" \
      "$(ws_debug_bin "$ROOT_DIR" openuu-hostd)"
  ACTIVE_BG_PIDS+=("$HOSTD_PID")
  wait_for_condition_or_die "$HOSTD_PID" "openuu-hostd" "$SMOKE_DIR/hostd.log" 60 0.1 _check_hostd_ready "$SMOKE_DIR/data/hostd.sock" "$SIGNAL_PORT" "smoke-mac"
}

step_real_loopback_smoke() {
  _start_local_smoke_stack
  curl -sf --connect-timeout 1 --max-time 5 "http://127.0.0.1:$SIGNAL_PORT/v1/ice-config?user=smoke&host_id=smoke-mac" \
    | python3 -c "import sys,json; d=json.load(sys.stdin); assert d['stun'] and d['turn'][0]['credential']"

  local pair_code
  pair_code="$(python3 - "$SMOKE_DIR/data/hostd.sock" "$SIGNAL_PORT" <<'PY'
import json, socket, sys, urllib.request
sock_path, port = sys.argv[1], sys.argv[2]
with urllib.request.urlopen(f"http://127.0.0.1:{port}/v1/hosts", timeout=5) as resp:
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
  "$ROOT_DIR/crates/openuu-nsh-ext/target/debug/examples/loopback_smoke" \
    "ws://127.0.0.1:$SIGNAL_PORT/ws" \
    "smoke-mac" \
    "$pair_code" \
    "$SMOKE_DIR/ctrl"
}

step_sigkill_ledger_recovery() {
  if [[ -z "$HOSTD_PID" ]] || ! _is_pid_alive "$HOSTD_PID"; then
    _start_local_smoke_stack
  fi

  python3 - "$SMOKE_DIR/data/openuu.sqlite" "$BRIDGE_BIN_DIR/openuu-bridge-host" <<'PY'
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

  # Intentional SIGKILL fault injection to test unsettled ledger crash recovery.
  kill -9 "$HOSTD_PID"
  while _is_pid_alive "$HOSTD_PID"; do
    sleep 0.05
  done
  HOSTD_PID=""

  start_supervised_bg HOSTD_PID "$SMOKE_DIR/hostd-restart.log" \
    env \
      OPENUU_DATA_DIR="$SMOKE_DIR/data" \
      OPENUU_SERVER_URL="ws://127.0.0.1:$SIGNAL_PORT/ws" \
      OPENUU_HOST_ID="smoke-mac" \
      OPENUU_HOST_NAME="Smoke Mac" \
      OPENUU_BRIDGE_BIN="$BRIDGE_BIN_DIR/openuu-bridge-host" \
      OPENUU_HELPER_BIN="$BRIDGE_BIN_DIR/openuu-helper" \
      "$(ws_debug_bin "$ROOT_DIR" openuu-hostd)"
  ACTIVE_BG_PIDS+=("$HOSTD_PID")
  wait_for_condition_or_die "$HOSTD_PID" "openuu-hostd-restart" "$SMOKE_DIR/hostd-restart.log" 60 0.1 _check_hostd_recovered "$SMOKE_DIR/data/hostd.sock" "$SMOKE_DIR/hostd-restart.log"

  stop_bg_clean "$HOSTD_PID"
  stop_bg_clean "$SIG_PID"
  HOSTD_PID=""
  SIG_PID=""
}

step_coturn_live_probe() {
  if command -v turnserver >/dev/null 2>&1; then
    turnserver --version >/dev/null 2>&1 || true
  elif docker info >/dev/null 2>&1; then
    local cname="openuu-coturn-probe-$$"
    ACTIVE_DOCKER_NAMES+=("$cname")
    docker run -d --name "$cname" coturn/coturn:4.6-alpine --version >/dev/null
    docker rm -f "$cname" >/dev/null 2>&1 || true
  else
    echo "Neither turnserver nor a running Docker daemon is available for coturn-live-probe" >&2
    return 1
  fi
}

run_step() {
  local item="$1"
  local gate="${item%%:*}"
  local step="${item#*:}"
  local start_s end_s dur_s
  echo "=== [$gate] $step ==="
  start_s="$(python3 -c 'import time; print(int(time.monotonic()))')"
  CURRENT_GATE="$gate"
  CURRENT_STEP="$step"
  CURRENT_START_S="$start_s"

  case "$step" in
    preflight-ui) step_preflight_ui ;;
    preflight-android) step_preflight_android ;;
    rust-lint) step_rust_lint ;;
    ext-lint) step_ext_lint ;;
    rust-unit) step_rust_unit ;;
    account-signal-e2e) step_account_signal_e2e ;;
    ext-unit) step_ext_unit ;;
    ui-verify) step_ui_verify ;;
    swift-macos-unit) step_swift_macos_unit ;;
    swift-ios-unit) step_swift_ios_unit ;;
    signal-live-smoke) step_signal_live_smoke ;;
    bridge-ipc-contract) step_bridge_ipc_contract ;;
    signal-docker-smoke) step_signal_docker_smoke ;;
    package-macos) step_package_macos ;;
    ios-build) step_ios_build ;;
    android-build) step_android_build ;;
    hardware-encode-selftest) step_hardware_encode_selftest ;;
    permissions-strict-true) step_permissions_strict_true ;;
    real-loopback-smoke) step_real_loopback_smoke ;;
    sigkill-ledger-recovery) step_sigkill_ledger_recovery ;;
    coturn-live-probe) step_coturn_live_probe ;;
    *)
      echo "Unhandled verification step: $step" >&2
      return 1
      ;;
  esac

  end_s="$(python3 -c 'import time; print(int(time.monotonic()))')"
  dur_s=$((end_s - start_s))
  record_stage_result "$gate" "$step" "PASS" "$dur_s"
  CURRENT_GATE=""
  CURRENT_STEP=""
  CURRENT_START_S=""
}

VERIFY_STARTED=1
for item in "${PLANNED_STEPS[@]+"${PLANNED_STEPS[@]}"}"; do
  run_step "$item"
done

case "$PROFILE" in
  ci-macos)
    record_stage_result "L0" "swift-videotoolbox-hardware" "NOT IN PROFILE (ci-macos; local-mac only)" "0"
    record_stage_result "L3" "hardware-capture-and-tcc" "NOT IN PROFILE ($PROFILE)" "0"
    ;;
  ci-*)
    record_stage_result "L3" "hardware-capture-and-tcc" "NOT IN PROFILE ($PROFILE)" "0"
    ;;
esac

emit_summary_markdown "${GITHUB_STEP_SUMMARY:-}"
VERIFY_COMPLETE=1
