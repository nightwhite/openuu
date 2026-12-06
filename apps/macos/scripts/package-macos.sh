#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
OUT_DIR="${RSDESK_MACOS_OUT:-$ROOT_DIR/build/macos}"
NSH_BIN="${NSH_BIN:-$ROOT_DIR/reference/nsh/target/debug/nsh}"
SIGN_ID="${RSDESK_SIGN_IDENTITY:--}"
PROFILE="${RSDESK_CARGO_PROFILE:-debug}"
PASSKEY_DOMAIN="${RSDESK_PASSKEY_DOMAIN:-}"

if [[ ! -f "$ROOT_DIR/ui/node_modules/lucide/dist/esm/lucide.mjs" ]]; then
  echo "Missing ui/node_modules/lucide/dist/esm/lucide.mjs. Run 'npm ci --prefix ui' first." >&2
  exit 1
fi

if [[ ! -x "$NSH_BIN" ]]; then
  echo "Building nsh-cli..."
  cargo build --manifest-path "$ROOT_DIR/reference/nsh/Cargo.toml" --locked -p nsh-cli
fi

echo "[1/4] Building Rust host daemon (rsdesk-hostd) [$PROFILE]..."
if [[ "$PROFILE" == "release" ]]; then
  cargo build --manifest-path "$ROOT_DIR/Cargo.toml" --locked -p rsdesk-hostd --release
  HOSTD_BIN="$ROOT_DIR/target/release/rsdesk-hostd"
else
  cargo build --manifest-path "$ROOT_DIR/Cargo.toml" --locked -p rsdesk-hostd
  HOSTD_BIN="$ROOT_DIR/target/debug/rsdesk-hostd"
fi

echo "[2/4] Building macOS Swift bridge binaries (rsdesk-bridge-host, rsdesk-helper)..."
swift build --package-path "$ROOT_DIR/bridges/macos-host" -c "$PROFILE" --product rsdesk-bridge-host
swift build --package-path "$ROOT_DIR/bridges/macos-host" -c "$PROFILE" --product rsdesk-helper
SWIFT_BIN_DIR="$(swift build --package-path "$ROOT_DIR/bridges/macos-host" -c "$PROFILE" --show-bin-path)"

echo "[3/4] Packaging NSH macOS app shell (dev.rsdesk.app)..."
mkdir -p "$OUT_DIR"
rm -rf "$OUT_DIR/RSDesk.app"
(
  cd "$ROOT_DIR/ui"
  "$NSH_BIN" package . --target macos --arch arm64 --out "$OUT_DIR" --name RSDesk --id dev.rsdesk.app
)

APP_DIR="$OUT_DIR/RSDesk.app"
if [[ ! -d "$APP_DIR" ]]; then
  echo "Expected $APP_DIR to exist after nsh package" >&2
  exit 1
fi
python3 -c "import json,sys; c=json.load(open(sys.argv[1])); assert c.get('application') is True, c" "$APP_DIR/Contents/Resources/nsh/capabilities.json"

echo "[4/4] Embedding rsdesk-hostd, rsdesk-bridge-host, rsdesk-helper and signing RSDesk.app..."
cp "$HOSTD_BIN" "$APP_DIR/Contents/MacOS/rsdesk-hostd"
cp "$SWIFT_BIN_DIR/rsdesk-bridge-host" "$APP_DIR/Contents/MacOS/rsdesk-bridge-host"
cp "$SWIFT_BIN_DIR/rsdesk-helper" "$APP_DIR/Contents/MacOS/rsdesk-helper"
chmod +x "$APP_DIR/Contents/MacOS/rsdesk-hostd" \
         "$APP_DIR/Contents/MacOS/rsdesk-bridge-host" \
         "$APP_DIR/Contents/MacOS/rsdesk-helper"

cat > "$APP_DIR/Contents/Resources/dev.rsdesk.hostd.plist.template" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>dev.rsdesk.hostd</string>
  <key>ProgramArguments</key>
  <array>
    <string>__RSDESK_HOSTD_PATH__</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>RSDESK_DATA_DIR</key><string>__RSDESK_DATA_DIR__</string>
  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
</dict>
</plist>
PLIST

for bin in RSDesk rsdesk-hostd rsdesk-bridge-host rsdesk-helper; do
  if [[ ! -x "$APP_DIR/Contents/MacOS/$bin" ]]; then
    echo "Expected executable $APP_DIR/Contents/MacOS/$bin to exist before signing" >&2
    exit 1
  fi
done
if [[ ! -f "$APP_DIR/Contents/Resources/dev.rsdesk.hostd.plist.template" ]]; then
  echo "Expected dev.rsdesk.hostd.plist.template in app Resources" >&2
  exit 1
fi

ENTITLEMENTS_FILE=""
if [[ -n "$PASSKEY_DOMAIN" ]]; then
  /usr/libexec/PlistBuddy -c "Delete :RSDESKPasskeyDomain" "$APP_DIR/Contents/Info.plist" 2>/dev/null || true
  /usr/libexec/PlistBuddy -c "Add :RSDESKPasskeyDomain string $PASSKEY_DOMAIN" "$APP_DIR/Contents/Info.plist"
  ENTITLEMENTS_FILE="$OUT_DIR/RSDesk.entitlements"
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
  codesign --force --deep --entitlements "$ENTITLEMENTS_FILE" --sign "$SIGN_ID" "$APP_DIR"
else
  codesign --force --deep --sign "$SIGN_ID" "$APP_DIR"
fi
codesign --verify --deep --strict --verbose=2 "$APP_DIR"
echo "Packaged and verified: $APP_DIR"
