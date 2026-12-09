#!/usr/bin/env bash
# Builds the NativeShell xcframework for iOS: the xtask cross build of the
# runtime for the device and for the simulator. The CI caches the result, and
# build-ios-deps.sh and the workflow's cache job both call this script, so the
# build flags live in one place.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
IOS_EMBED_DIR="$ROOT_DIR/reference/nsh/dist/nsh/embed/ios/NativeShell.xcframework"

if [[ -f "$IOS_EMBED_DIR/Info.plist" ]]; then
  echo "The NativeShell xcframework is already built."
  exit 0
fi

# A build that failed halfway leaves a directory behind; the xcframework is
# removed before it is created, but the parent directory is not, and a
# directory without its Info.plist is not a framework.
rm -rf "$IOS_EMBED_DIR"

echo "Building NativeShell.xcframework via nsh xtask..."
cargo run --manifest-path "$ROOT_DIR/reference/nsh/Cargo.toml" --locked -p xtask -- ios-embed --no-catalyst --no-dev
