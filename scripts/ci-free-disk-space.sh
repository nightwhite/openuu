#!/usr/bin/env bash
# Reclaim disk space on ephemeral GitHub-hosted Ubuntu runners only when free
# space on / is below OPENUU_MIN_FREE_DISK_GB (default: 25 GB). Newer
# ubuntu-24.04 runners start with ~85 GB free, so skipping unneeded rm -rf
# saves 30-140s per job while keeping a hard floor if runner disks shrink.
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

min_free_gb="${OPENUU_MIN_FREE_DISK_GB:-25}"
if [[ ! "$min_free_gb" =~ ^[0-9]+$ ]]; then
  echo "OPENUU_MIN_FREE_DISK_GB must be a non-negative integer, got: $min_free_gb" >&2
  exit 2
fi
avail_kb="$(df -Pk / | awk 'NR==2 {print $4}')"
if [[ ! "$avail_kb" =~ ^[0-9]+$ ]]; then
  echo "Unable to parse free disk space from df -Pk /: $avail_kb" >&2
  exit 1
fi
avail_gb=$((avail_kb / 1024 / 1024))
df -h /
if [[ "$avail_gb" -ge "$min_free_gb" ]]; then
  echo "Disk space sufficient (${avail_gb} GiB free >= ${min_free_gb} GiB); skipping cleanup."
  exit 0
fi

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
