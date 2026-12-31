#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
NSH_BIN="${NSH_BIN:-$ROOT_DIR/reference/nsh/target/debug/nsh}"
IOS_EMBED_DIR="$ROOT_DIR/reference/nsh/dist/nsh/embed/ios/NativeShell.xcframework"
DEST_FRAMEWORKS="$ROOT_DIR/apps/ios/Frameworks"
WEBRTC_SHA256="dd26ba28fb9c8dbc82f4be3085e8d112a4e2a4e654e1786a9977a748c24c4912"
WEBRTC_URL="https://github.com/stasel/WebRTC/releases/download/158.0.0/WebRTC-M158.xcframework.zip"

# For every cargo call from here on, also in the scripts and tools this one runs: build on this Mac, not on the Linux
# host that a developer's cargo wrapper sends builds to, and without the network. A CI runner starts without the crates
# and may fetch them.
export REMOTE_BUILD=0
if [[ -z "${CI:-}" ]]; then
  export CARGO_NET_OFFLINE=true
fi

if [[ ! -f "$ROOT_DIR/ui/node_modules/lucide/dist/esm/lucide.mjs" ]]; then
  echo "Missing ui/node_modules/lucide/dist/esm/lucide.mjs. Run 'npm ci --prefix ui' first." >&2
  exit 1
fi

if ! rustup target list --installed | grep -q "^aarch64-apple-ios$"; then
  rustup target add aarch64-apple-ios
fi
if ! rustup target list --installed | grep -q "^aarch64-apple-ios-sim$"; then
  rustup target add aarch64-apple-ios-sim
fi

echo "[1/4] Building NativeShell.xcframework via nsh xtask..."
bash "$ROOT_DIR/apps/ios/scripts/build-nativeshell.sh"

mkdir -p "$DEST_FRAMEWORKS"
rm -rf "$DEST_FRAMEWORKS/NativeShell.xcframework"
cp -R "$IOS_EMBED_DIR" "$DEST_FRAMEWORKS/NativeShell.xcframework"

if [[ ! -d "$DEST_FRAMEWORKS/WebRTC.xcframework" ]]; then
  echo "[2/4] Fetching official WebRTC.xcframework (158.0.0)..."
  STAGE="$(mktemp -d)"
  trap 'rm -rf "$STAGE"' EXIT
  curl -fSL "$WEBRTC_URL" -o "$STAGE/WebRTC.zip"
  echo "$WEBRTC_SHA256  $STAGE/WebRTC.zip" | shasum -a 256 -c -
  ditto -x -k "$STAGE/WebRTC.zip" "$STAGE/out"
  mv "$STAGE/out/WebRTC.xcframework" "$DEST_FRAMEWORKS/WebRTC.xcframework"
fi

echo "[3/4] Building the lossless screen codec into OpenuuScreen.xcframework..."
for target in aarch64-apple-ios aarch64-apple-ios-sim; do
  # The app's minimum. Without it the C code of zstd is built for the iOS version of the SDK.
  IPHONEOS_DEPLOYMENT_TARGET=15.0 cargo build --manifest-path "$ROOT_DIR/Cargo.toml" --locked -p openuu-screen --release \
    --target "$target" --target-dir "$ROOT_DIR/target"
done
rm -rf "$DEST_FRAMEWORKS/OpenuuScreen.xcframework"
xcodebuild -create-xcframework \
  -library "$ROOT_DIR/target/aarch64-apple-ios/release/libopenuu_screen.a" \
  -library "$ROOT_DIR/target/aarch64-apple-ios-sim/release/libopenuu_screen.a" \
  -output "$DEST_FRAMEWORKS/OpenuuScreen.xcframework"

if [[ ! -x "$NSH_BIN" ]]; then
  cargo build --manifest-path "$ROOT_DIR/reference/nsh/Cargo.toml" --locked -p nsh-cli
fi

echo "[4/4] Bundling release NSH UI into apps/ios/Resources/nsh..."
(
  cd "$ROOT_DIR/ui"
  "$NSH_BIN" build . --release --out "$ROOT_DIR/apps/ios/Resources/nsh"
)
echo "iOS dependencies ready in apps/ios/Frameworks and apps/ios/Resources/nsh"
