#!/usr/bin/env bash
# Builds the lossless screen codec that the bridge links (crates/openuu-screen), into
# bridges/macos-host/.screen-codec. Run before `swift build` or `swift test` of this package.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
case "${1:-${OPENUU_MACOS_ARCH:-$(uname -m)}}" in
  arm64 | aarch64) TARGET=aarch64-apple-darwin ;;
  x86_64) TARGET=x86_64-apple-darwin ;;
  *)
    echo "unknown architecture" >&2
    exit 1
    ;;
esac
OUT_DIR="$ROOT_DIR/bridges/macos-host/.screen-codec"

MACOSX_DEPLOYMENT_TARGET=14.0 cargo build --manifest-path "$ROOT_DIR/Cargo.toml" --locked \
  -p openuu-screen --release --target "$TARGET" --target-dir "$ROOT_DIR/target"
mkdir -p "$OUT_DIR"
BUILT="$ROOT_DIR/target/$TARGET/release/libopenuu_screen.a"
# SwiftPM knows the library only as linker flags, and does not link again when it alone changed. So
# whenever another library is put here, a source of the target that links it is touched.
if ! cmp -s "$BUILT" "$OUT_DIR/libopenuu_screen.a" || [ ! -e "$OUT_DIR/linked" ]; then
  cp "$BUILT" "$OUT_DIR/libopenuu_screen.a"
  touch "$ROOT_DIR/bridges/macos-host/Sources/COpenuuScreen/empty.c" "$OUT_DIR/linked"
fi
