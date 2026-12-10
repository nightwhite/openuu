#!/usr/bin/env bash
# Boot a built openuu-server container against a throwaway PostgreSQL sidecar
# on a private Docker network and verify /healthz responds "ok".
set -euo pipefail

image="${1:?Usage: $0 <image-tag>}"
turn_secret="${OPENUU_TURN_SECRET:-ci-verify-ephemeral-turn-secret}"
suffix="${GITHUB_RUN_ID:-$$}"
cname="openuu-server-verify-${suffix}"
pgname="openuu-server-pg-${suffix}"
netname="openuu-server-net-${suffix}"

trap 'docker rm -f "$cname" "$pgname" >/dev/null 2>&1 || true; docker network rm "$netname" >/dev/null 2>&1 || true' EXIT

docker network create "$netname" >/dev/null
# PostgreSQL sidecar (trust auth, private throwaway network only): openuu-server
# requires OPENUU_DATABASE_URL and runs sqlx::migrate! on startup.
docker run -d --name "$pgname" --network "$netname" \
  -e POSTGRES_HOST_AUTH_METHOD=trust \
  postgres:16-alpine >/dev/null

# The alpine image initializes the database cluster on first start, which takes
# 15 to 35 seconds on a cold runner; wait up to 100s while failing fast if the
# container exits.
pg_ready=0
for _ in $(seq 1 200); do
  if [[ "$(docker inspect -f '{{.State.Running}}' "$pgname" 2>/dev/null || echo false)" != "true" ]]; then
    echo "PostgreSQL sidecar exited unexpectedly" >&2
    docker logs "$pgname" >&2 || true
    exit 1
  fi
  if docker exec "$pgname" pg_isready -h 127.0.0.1 -U postgres -q >/dev/null 2>&1; then
    pg_ready=1
    break
  fi
  sleep 0.5
done
if [[ "$pg_ready" -ne 1 ]]; then
  echo "PostgreSQL sidecar failed to become ready within 100s" >&2
  docker logs "$pgname" >&2 || true
  exit 1
fi

docker run -d --name "$cname" --network "$netname" -p 127.0.0.1::8443 \
  -e OPENUU_SERVER_BIND=0.0.0.0:8443 \
  -e OPENUU_DATABASE_URL="postgres://postgres@${pgname}:5432/postgres" \
  -e OPENUU_TURN_SECRET="$turn_secret" \
  -e OPENUU_STUN_URLS=stun:127.0.0.1:3478 \
  "$image" >/dev/null

address="$(docker port "$cname" 8443/tcp)"
# Allow up to 60s for cold sqlx::migrate! + listener bind while failing fast if
# the server container crashes.
ok=0
for _ in $(seq 1 120); do
  if [[ "$(docker inspect -f '{{.State.Running}}' "$cname" 2>/dev/null || echo false)" != "true" ]]; then
    echo "openuu-server container exited unexpectedly" >&2
    docker logs "$cname" >&2 || true
    exit 1
  fi
  if curl -sf --connect-timeout 1 --max-time 2 "http://$address/healthz" | grep -q "ok"; then
    ok=1
    break
  fi
  sleep 0.5
done
if [[ "$ok" -ne 1 ]]; then
  echo "openuu-server /healthz failed to respond ok within 60s" >&2
  docker logs "$cname" >&2 || true
  exit 1
fi
