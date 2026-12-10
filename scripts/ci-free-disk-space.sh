#!/usr/bin/env bash
# Reclaim disk space on ephemeral GitHub-hosted Ubuntu runners before heavy builds.
set -euo pipefail

keep_android=0
case "${1:-}" in
  "") ;;
  --keep-android) keep_android=1 ;;
  *)
    echo "Usage: $0 [--keep-android]" >&2
    exit 2
    ;;
esac

df -h /
paths=(
  /usr/share/dotnet
  /opt/ghc
  /usr/local/.ghcup
  /usr/local/share/boost
  /opt/hostedtoolcache/CodeQL
)
if [[ "$keep_android" -eq 0 ]]; then
  paths+=(/usr/local/lib/android)
fi
sudo rm -rf "${paths[@]}"
df -h /
