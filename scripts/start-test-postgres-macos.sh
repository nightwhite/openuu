#!/usr/bin/env bash
# Start an isolated PostgreSQL instance on an ephemeral GitHub-hosted macOS runner.
set -euo pipefail
: "${RUNNER_TEMP:?RUNNER_TEMP is required}"
: "${GITHUB_ENV:?GITHUB_ENV is required}"

brew list --versions postgresql@16 >/dev/null || brew install postgresql@16
pg_bin="$(brew --prefix postgresql@16)/bin"
pg_data="$(mktemp -d "$RUNNER_TEMP/openuu-test-postgres.XXXXXX")"
pg_log="$pg_data/postgres.log"
"$pg_bin/initdb" -D "$pg_data" -U postgres -A trust --auth-local=trust --no-sync >/dev/null
q="'"
pg_data_escaped="${pg_data//$q/$q$q}"
cat >> "$pg_data/postgresql.conf" <<EOF
listen_addresses = '127.0.0.1'
unix_socket_directories = '${pg_data_escaped}'
fsync = off
synchronous_commit = off
full_page_writes = off
EOF

pg_port=""
started=0
for _ in 1 2 3 4 5; do
  pg_port="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()')"
  if "$pg_bin/pg_ctl" -D "$pg_data" -l "$pg_log" -o "-p $pg_port" -w start; then
    started=1
    break
  fi
done
if [[ "$started" -ne 1 ]]; then
  cat "$pg_log" >&2 || true
  exit 1
fi

pg_url="postgres://postgres@127.0.0.1:${pg_port}/postgres"
if ! "$pg_bin/psql" "$pg_url" -v ON_ERROR_STOP=1 -qAt -c "SELECT 1" >/dev/null; then
  cat "$pg_log" >&2 || true
  exit 1
fi
printf 'OPENUU_TEST_DATABASE_URL=%s\n' "$pg_url" >> "$GITHUB_ENV"
