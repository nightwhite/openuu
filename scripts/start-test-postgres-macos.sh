#!/usr/bin/env bash
# Start an isolated PostgreSQL instance on an ephemeral GitHub-hosted macOS runner.
set -euo pipefail
: "${RUNNER_TEMP:?RUNNER_TEMP is required}"
: "${GITHUB_ENV:?GITHUB_ENV is required}"

brew list --versions postgresql@16 >/dev/null || brew install postgresql@16
pg_bin="$(brew --prefix postgresql@16)/bin"
pg_data="$RUNNER_TEMP/rsdesk-test-postgres"
pg_port="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()')"
"$pg_bin/initdb" -D "$pg_data" -U postgres -A trust >/dev/null
"$pg_bin/pg_ctl" -D "$pg_data" -l "$RUNNER_TEMP/rsdesk-test-postgres.log" \
  -o "-h 127.0.0.1 -p $pg_port" -w start
printf 'RSDESK_TEST_DATABASE_URL=postgres://postgres@127.0.0.1:%s/postgres\n' "$pg_port" >> "$GITHUB_ENV"
