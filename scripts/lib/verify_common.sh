#!/usr/bin/env bash
# Shared verification helper functions (Bash 3.2+ compatible).

VERIFY_SUMMARY_ROWS=()

# Resolve a workspace-crate debug binary, honoring CARGO_TARGET_DIR redirects
# (self-hosted CI runners redirect output for persistent caching; the workspace
# target/ tree stays empty there). Falls back to the conventional path so
# builds without the redirect behave exactly as before.

# PostgreSQL helpers for openuu-server verification (server storage migrated from
# SQLite to PostgreSQL; the signal binary refuses to start without OPENUU_DATABASE_URL).
# Resolution order for an admin/maintenance connection URL:
#   1. $OPENUU_TEST_DATABASE_URL (explicit override, e.g. remote/cluster PG)
#   2. postgres://postgres@127.0.0.1/postgres — matches the shared dev container and
#      ephemeral CI runner PostgreSQL instances (loopback trust auth).
verify_pg_admin_url() {
  if [[ -n "${OPENUU_TEST_DATABASE_URL:-}" ]]; then
    printf '%s' "$OPENUU_TEST_DATABASE_URL"
  else
    printf '%s' "postgres://postgres@127.0.0.1/postgres"
  fi
}

# Locate a psql client binary; prefers PostgreSQL 18 (matches dev container server)
# but accepts any modern client since CREATE/DROP DATABASE is version-tolerant.
verify_psql_bin() {
  if [[ -x /opt/homebrew/opt/postgresql@18/bin/psql ]]; then
    printf '%s' /opt/homebrew/opt/postgresql@18/bin/psql
    return 0
  fi
  if command -v psql >/dev/null 2>&1; then
    command -v psql
    return 0
  fi
  local candidate
  for candidate in \
    /opt/homebrew/opt/postgresql@17/bin/psql \
    /opt/homebrew/opt/postgresql@16/bin/psql \
    /usr/lib/postgresql/*/bin/psql; do
    if [[ -x "$candidate" ]]; then
      printf '%s' "$candidate"
      return 0
    fi
  done
  return 1
}

verify_psql_admin() {
  local psql_bin
  psql_bin="$(verify_psql_bin)" || {
    echo "Missing psql client binary (install postgresql client)" >&2
    return 1
  }
  "$psql_bin" "$(verify_pg_admin_url)" -v ON_ERROR_STOP=1 -qAt "$@"
}

# Replace only the database path, preserving connection options and credentials.
verify_pg_database_url() {
  python3 - "$1" "$2" <<'PY'
import sys
from urllib.parse import urlsplit, urlunsplit

url = urlsplit(sys.argv[1])
if url.scheme not in ("postgres", "postgresql") or not url.netloc:
    raise SystemExit("OPENUU_TEST_DATABASE_URL must be a PostgreSQL URL")
print(urlunsplit((url.scheme, url.netloc, "/" + sys.argv[2], url.query, url.fragment)), end="")
PY
}

# Create a scratch database for one smoke server run; prints the connection URL.
verify_pg_create_scratch_db() {
  local name="$1" url
  url="$(verify_pg_database_url "$(verify_pg_admin_url)" "$name")" || return 1
  verify_psql_admin -c "CREATE DATABASE \"$name\";" >/dev/null || return 1
  printf '%s' "$url"
}

verify_pg_drop_scratch_db() {
  local name="$1"
  if ! verify_psql_admin -c "DROP DATABASE IF EXISTS \"$name\" WITH (FORCE);" >/dev/null; then
    printf 'warning: failed to drop test database %s\n' "$name" >&2
  fi
}

ws_debug_bin() {
  local root_dir="$1" name="$2"
  if [[ -n "${CARGO_TARGET_DIR:-}" && -x "$CARGO_TARGET_DIR/debug/$name" ]]; then
    printf '%s' "$CARGO_TARGET_DIR/debug/$name"
  else
    printf '%s' "$root_dir/target/debug/$name"
  fi
}

require_ui_deps() {
  local root_dir="$1"
  local lucide_entry="$root_dir/ui/node_modules/lucide/dist/esm/lucide.mjs"
  if [[ ! -f "$lucide_entry" ]]; then
    echo "Missing $lucide_entry. Run 'npm ci --prefix ui' first." >&2
    return 1
  fi
}

check_http_ok() {
  local url="$1"
  curl -sf --connect-timeout 1 --max-time 2 "$url" | grep -q "ok"
}

_is_pid_alive() {
  local pid="$1"
  [[ -n "$pid" ]] || return 1
  if ! kill -0 "$pid" 2>/dev/null; then
    return 1
  fi
  # kill -0 still succeeds for a zombie, so check the process state. On Linux
  # /proc answers with shell built-ins; spawning ps costs 20 to 150 ms per
  # call, which is what the readiness loop pays on every iteration.
  if [[ -r "/proc/$pid/stat" ]]; then
    local stat_fields state
    read -r stat_fields <"/proc/$pid/stat" 2>/dev/null || return 1
    state="${stat_fields##*) }"
    state="${state%% *}"
    [[ "$state" != "Z" && "$state" != "X" ]]
    return
  fi
  local stat_val
  stat_val="$(ps -o stat= -p "$pid" 2>/dev/null | tr -d '[:space:]' || true)"
  [[ -n "$stat_val" && "${stat_val#Z}" == "$stat_val" ]]
}

start_supervised_bg() {
  local pid_var="$1"
  local log_file="$2"
  shift 2
  local bg_pid
  bg_pid="$(
    "$@" >"$log_file" 2>&1 </dev/null &
    echo $!
  )"
  printf -v "$pid_var" '%s' "$bg_pid"
}

dump_log_file() {
  local label="$1"
  local log_file="$2"
  echo "--- $label ($log_file) ---" >&2
  if [[ -f "$log_file" ]]; then
    cat "$log_file" >&2
  else
    echo "(log file not created)" >&2
  fi
  echo "--- end $label ---" >&2
}

wait_for_condition_or_die() {
  local pid="$1"
  local name="$2"
  local log_file="$3"
  local max_iters="$4"
  local interval_s="$5"
  shift 5

  local i=0
  while [[ "$i" -lt "$max_iters" ]]; do
    if ! _is_pid_alive "$pid"; then
      echo "FATAL: $name exited early (pid=$pid)" >&2
      dump_log_file "$name" "$log_file"
      wait "$pid" 2>/dev/null || true
      return 1
    fi
    if "$@" >/dev/null 2>&1; then
      return 0
    fi
    if ! _is_pid_alive "$pid"; then
      echo "FATAL: $name exited early (pid=$pid)" >&2
      dump_log_file "$name" "$log_file"
      wait "$pid" 2>/dev/null || true
      return 1
    fi
    sleep "$interval_s"
    i=$((i + 1))
  done

  echo "FATAL: timed out waiting for $name readiness" >&2
  dump_log_file "$name" "$log_file"
  return 1
}

stop_bg_clean() {
  local pid="$1"
  [[ -n "$pid" ]] || return 0
  if _is_pid_alive "$pid"; then
    kill -TERM "$pid" 2>/dev/null || true
    local i=0
    while [[ "$i" -lt 20 ]]; do
      if ! _is_pid_alive "$pid"; then
        break
      fi
      sleep 0.1
      i=$((i + 1))
    done
    if _is_pid_alive "$pid"; then
      kill -9 "$pid" 2>/dev/null || true
    fi
  fi
  wait "$pid" 2>/dev/null || true
}

record_stage_result() {
  local gate="$1"
  local step="$2"
  local status="$3"
  local duration_s="$4"
  VERIFY_SUMMARY_ROWS+=("$gate|$step|$status|$duration_s")
}

emit_summary_markdown() {
  local summary_file="${1:-}"
  local table
  table="| Gate | Step | Status | Duration (s) |
| --- | --- | --- | --- |"
  local row gate step status dur
  for row in "${VERIFY_SUMMARY_ROWS[@]+"${VERIFY_SUMMARY_ROWS[@]}"}"; do
    IFS='|' read -r gate step status dur <<< "$row"
    table="$table
| $gate | $step | $status | $dur |"
  done
  printf '\n%s\n' "$table"
  if [[ -n "$summary_file" ]]; then
    printf '\n### openuu Verification Summary\n%s\n' "$table" >> "$summary_file"
  fi
}

_emit_step_if_stage_matches() {
  local wanted_stage="$1"
  local item="$2"
  local gate="${item%%:*}"
  if [[ "$wanted_stage" == "all" || "$wanted_stage" == "$gate" ]]; then
    printf '%s\n' "$item"
  fi
}

resolve_profile_steps() {
  local profile="$1"
  local stage="${2:-all}"
  local with_ios="${3:-0}"
  local with_android="${4:-0}"
  local with_coturn="${5:-0}"
  local with_docker="${6:-0}"

  case "$stage" in
    all|L0|L1|L2|L3) ;;
    *)
      echo "Unknown stage '$stage' (expected L0, L1, L2, L3, or all)" >&2
      return 2
      ;;
  esac

  local steps=()
  case "$profile" in
    ci-linux-core)
      steps=("L0:rust-lint" "L0:rust-unit" "L0:account-signal-e2e" "L1:signal-live-smoke")
      if [[ "$with_docker" -eq 1 ]]; then
        steps+=("L1:signal-docker-smoke")
      fi
      ;;
    ci-ui)
      steps=("L0:preflight-ui" "L0:ext-lint" "L0:ext-unit" "L0:ui-verify")
      ;;
    ci-linux)
      steps=("L0:preflight-ui" "L0:rust-lint" "L0:ext-lint" "L0:rust-unit" "L0:account-signal-e2e" "L0:ext-unit" "L0:ui-verify" "L1:signal-live-smoke")
      if [[ "$with_docker" -eq 1 ]]; then
        steps+=("L1:signal-docker-smoke")
      fi
      ;;
    ci-macos)
      steps=("L0:preflight-ui" "L0:ext-lint" "L0:ext-unit" "L0:ui-verify" "L0:swift-macos-unit" "L1:bridge-ipc-contract" "L2:package-macos")
      ;;
    ci-ios)
      steps=("L0:preflight-ui" "L0:swift-ios-unit" "L2:ios-build")
      ;;
    ci-android)
      steps=("L0:preflight-android" "L2:android-build")
      ;;
    local-mac)
      steps=("L0:preflight-ui" "L0:rust-lint" "L0:ext-lint" "L0:rust-unit" "L0:account-signal-e2e" "L0:ext-unit" "L0:ui-verify" "L0:swift-macos-unit")
      if [[ "$with_ios" -eq 1 ]]; then
        steps+=("L0:swift-ios-unit")
      fi
      if [[ "$with_android" -eq 1 ]]; then
        steps+=("L0:preflight-android")
      fi
      steps+=("L1:signal-live-smoke")
      if [[ "$with_docker" -eq 1 ]]; then
        steps+=("L1:signal-docker-smoke")
      fi
      steps+=("L2:package-macos")
      if [[ "$with_ios" -eq 1 ]]; then
        steps+=("L2:ios-build")
      fi
      if [[ "$with_android" -eq 1 ]]; then
        steps+=("L2:android-build")
      fi
      steps+=("L3:hardware-encode-selftest" "L3:permissions-strict-true" "L3:real-loopback-smoke" "L3:sigkill-ledger-recovery")
      if [[ "$with_coturn" -eq 1 ]]; then
        steps+=("L3:coturn-live-probe")
      fi
      ;;
    *)
      echo "Unknown profile '$profile'" >&2
      return 2
      ;;
  esac

  local item
  for item in "${steps[@]+"${steps[@]}"}"; do
    _emit_step_if_stage_matches "$stage" "$item"
  done
}
