#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
ARCH="${OPENUU_MACOS_ARCH:-arm64}"
case "$ARCH" in
  arm64)
    OUT_DIR="$ROOT_DIR/build/macos"
    HOSTD_TARGET=aarch64-apple-darwin
    ;;
  x86_64)
    OUT_DIR="$ROOT_DIR/build/macos-x86_64"
    HOSTD_TARGET=x86_64-apple-darwin
    ;;
  *)
    echo "OPENUU_MACOS_ARCH must be arm64 or x86_64, not '$ARCH'" >&2
    exit 1
    ;;
esac
OUT_DIR="${OPENUU_MACOS_OUT:-$OUT_DIR}"
NSH_BIN="${NSH_BIN:-$ROOT_DIR/reference/nsh/target/debug/nsh}"
SIGN_TOOL="$ROOT_DIR/apps/macos/scripts/sign-macos.py"
PROFILE="${OPENUU_CARGO_PROFILE:-debug}"
PASSKEY_DOMAIN="${OPENUU_PASSKEY_DOMAIN:-}"

if [[ ! -f "$ROOT_DIR/ui/node_modules/lucide/dist/esm/lucide.mjs" ]]; then
  echo "Missing ui/node_modules/lucide/dist/esm/lucide.mjs. Run 'npm ci --prefix ui' first." >&2
  exit 1
fi

python3 -I "$SIGN_TOOL" --check

if [[ ! -x "$NSH_BIN" ]]; then
  echo "Building nsh-cli..."
  cargo build --manifest-path "$ROOT_DIR/reference/nsh/Cargo.toml" --locked -p nsh-cli
fi

echo "[1/4] Building Rust host daemon (openuu-hostd) [$PROFILE, $ARCH]..."
if [[ "$PROFILE" == "release" ]]; then
  cargo build --manifest-path "$ROOT_DIR/Cargo.toml" --locked -p openuu-hostd --target "$HOSTD_TARGET" --release
  HOSTD_BIN="$ROOT_DIR/target/$HOSTD_TARGET/release/openuu-hostd"
else
  cargo build --manifest-path "$ROOT_DIR/Cargo.toml" --locked -p openuu-hostd --target "$HOSTD_TARGET"
  HOSTD_BIN="$ROOT_DIR/target/$HOSTD_TARGET/debug/openuu-hostd"
fi

echo "[2/4] Building macOS Swift bridge binaries (openuu-bridge-host, openuu-helper)..."
bash "$ROOT_DIR/bridges/macos-host/scripts/build-screen-codec.sh" "$ARCH"
swift build --package-path "$ROOT_DIR/bridges/macos-host" -c "$PROFILE" --arch "$ARCH" --product openuu-bridge-host -j "${OPENUU_SWIFT_JOBS:-8}"
swift build --package-path "$ROOT_DIR/bridges/macos-host" -c "$PROFILE" --arch "$ARCH" --product openuu-helper
SWIFT_BIN_DIR="$(swift build --package-path "$ROOT_DIR/bridges/macos-host" -c "$PROFILE" --arch "$ARCH" --show-bin-path)"

echo "[3/4] Packaging NSH macOS app shell (dev.openuu.app)..."
mkdir -p "$OUT_DIR"
rm -rf "$OUT_DIR/openuu.app"
(
  cd "$ROOT_DIR/ui"
  "$NSH_BIN" package . --target macos --arch "$ARCH" --out "$OUT_DIR" --name openuu --id dev.openuu.app
)

APP_DIR="$OUT_DIR/openuu.app"
if [[ ! -d "$APP_DIR" ]]; then
  echo "Expected $APP_DIR to exist after nsh package" >&2
  exit 1
fi
python3 -c "import json,sys; c=json.load(open(sys.argv[1])); assert c.get('application') is True, c" "$APP_DIR/Contents/Resources/nsh/capabilities.json"

echo "[4/4] Embedding openuu-hostd, openuu-bridge-host, openuu-helper and signing openuu.app..."
cp "$HOSTD_BIN" "$APP_DIR/Contents/MacOS/openuu-hostd"
cp "$SWIFT_BIN_DIR/openuu-bridge-host" "$APP_DIR/Contents/MacOS/openuu-bridge-host"
cp "$SWIFT_BIN_DIR/openuu-helper" "$APP_DIR/Contents/MacOS/openuu-helper"
chmod +x "$APP_DIR/Contents/MacOS/openuu-hostd" \
         "$APP_DIR/Contents/MacOS/openuu-bridge-host" \
         "$APP_DIR/Contents/MacOS/openuu-helper"

cat > "$APP_DIR/Contents/Resources/dev.openuu.hostd.plist.template" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>dev.openuu.hostd</string>
  <key>AssociatedBundleIdentifiers</key><array><string>dev.openuu.app</string></array>
  <key>ProgramArguments</key>
  <array>
    <string>__OPENUU_HOSTD_PATH__</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>OPENUU_DATA_DIR</key><string>__OPENUU_DATA_DIR__</string>
  </dict>
  <key>RunAtLoad</key><true/>
  <key>ProcessType</key><string>Interactive</string>
  <key>ExitTimeOut</key><integer>20</integer>
  <key>KeepAlive</key><true/>
</dict>
</plist>
PLIST

for bin in openuu openuu-hostd openuu-bridge-host openuu-helper; do
  if [[ ! -x "$APP_DIR/Contents/MacOS/$bin" ]]; then
    echo "Expected executable $APP_DIR/Contents/MacOS/$bin to exist before signing" >&2
    exit 1
  fi
  if ! lipo "$APP_DIR/Contents/MacOS/$bin" -verify_arch "$ARCH"; then
    echo "Expected $bin to be built for $ARCH (OPENUU_MACOS_ARCH), got $(lipo -archs "$APP_DIR/Contents/MacOS/$bin")" >&2
    exit 1
  fi
done
if [[ ! -f "$APP_DIR/Contents/Resources/dev.openuu.hostd.plist.template" ]]; then
  echo "Expected dev.openuu.hostd.plist.template in app Resources" >&2
  exit 1
fi

# Preserve the lowercase executable and CI output path while using the product name in macOS.
/usr/bin/plutil -replace CFBundleDisplayName -string 'OpenUU' "$APP_DIR/Contents/Info.plist"
/usr/bin/plutil -replace CFBundleName -string 'OpenUU' "$APP_DIR/Contents/Info.plist"
# An older download must not replace a newer installed copy, so number builds by time.
/usr/bin/plutil -replace CFBundleVersion -string "$(date -u +%Y%m%d.%H%M%S)" "$APP_DIR/Contents/Info.plist"
cp "$ROOT_DIR/apps/macos/Resources/OpenUU.icns" "$APP_DIR/Contents/Resources/OpenUU.icns"
/usr/bin/plutil -replace CFBundleIconFile -string 'OpenUU.icns' "$APP_DIR/Contents/Info.plist"
# A shared Mac and the one controlling it connect to each other directly: macOS asks once, in these
# words. The background service asks in OpenUU's name, as its LaunchAgent belongs to this app.
/usr/bin/plutil -replace NSLocalNetworkUsageDescription \
  -string '让同一网络里的设备直接互相连接；不允许的话可能连不上' "$APP_DIR/Contents/Info.plist"
# A file copied on this Mac is read to be pasted on the other: macOS asks once, in these words.
for folder in Desktop Documents Downloads; do
  /usr/bin/plutil -replace "NS${folder}FolderUsageDescription" \
    -string '复制里面的文件后，要读取它们才能粘贴到另一台电脑上' "$APP_DIR/Contents/Info.plist"
done

ENTITLEMENTS_FILE=""
if [[ -n "$PASSKEY_DOMAIN" ]]; then
  /usr/libexec/PlistBuddy -c "Delete :OPENUUPasskeyDomain" "$APP_DIR/Contents/Info.plist" 2>/dev/null || true
  /usr/libexec/PlistBuddy -c "Add :OPENUUPasskeyDomain string $PASSKEY_DOMAIN" "$APP_DIR/Contents/Info.plist"
  ENTITLEMENTS_FILE="$OUT_DIR/openuu.entitlements"
  cat > "$ENTITLEMENTS_FILE" <<ENT
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>com.apple.developer.associated-domains</key>
  <array>
    <string>webcredentials:${PASSKEY_DOMAIN}</string>
  </array>
</dict>
</plist>
ENT
fi

if [[ -n "$ENTITLEMENTS_FILE" ]]; then
  python3 -I "$SIGN_TOOL" --app "$APP_DIR" --entitlements "$ENTITLEMENTS_FILE"
else
  python3 -I "$SIGN_TOOL" --app "$APP_DIR"
fi
echo "Packaged and verified: $APP_DIR"
