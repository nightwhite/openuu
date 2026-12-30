#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
IOS_DIR="$ROOT_DIR/apps/ios"

RUN_XCODEBUILD="${OPENUU_IOS_XCODEBUILD:-0}"
CODESIGNING="${OPENUU_IOS_CODESIGNING:-NO}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --xcode)
      RUN_XCODEBUILD=1
      shift
      ;;
    *)
      echo "Unknown option: $1 (expected --xcode)" >&2
      exit 2
      ;;
  esac
done

case "$CODESIGNING" in
  NO|YES) ;;
  *)
    echo "Invalid OPENUU_IOS_CODESIGNING=$CODESIGNING (expected NO or YES)" >&2
    exit 2
    ;;
esac

# The header has no version numbers: they are defined next to the import, and must equal the codec's constants.
for name in EXCHANGE CHANNEL_EXCHANGE; do
  rust="$(sed -n "s/^pub const $name: u8 = \([0-9][0-9]*\);.*/\1/p" "$ROOT_DIR/crates/openuu-screen/src/lib.rs")"
  bridge="$(sed -n "s/^#define OPENUU_SCREEN_$name \([0-9][0-9]*\)\$/\1/p" "$IOS_DIR/Sources/OpenuuIOS/OpenuuScreenBridge.h")"
  if [[ -z "$rust" || "$rust" != "$bridge" ]]; then
    echo "OPENUU_SCREEN_$name is '$bridge' in OpenuuScreenBridge.h, but '$rust' in crates/openuu-screen/src/lib.rs" >&2
    exit 1
  fi
done

swift test --package-path "$IOS_DIR" -j "${OPENUU_SWIFT_JOBS:-8}"

OUT="$(mktemp -d)"
trap 'rm -rf "$OUT"' EXIT
SOURCES=("$IOS_DIR"/Sources/OpenuuIOSCore/*.swift "$IOS_DIR"/Sources/OpenuuIOS/*.swift)

# Device, then simulator: the same sources, each against its own slices of the frameworks.
DEVICE_SDK="$(xcrun --sdk iphoneos --show-sdk-path)"
xcrun --sdk iphoneos swiftc \
  -target arm64-apple-ios15.0 \
  -sdk "$DEVICE_SDK" \
  -parse-as-library \
  -module-name openuu \
  -F "$IOS_DIR/Frameworks/NativeShell.xcframework/ios-arm64" \
  -F "$IOS_DIR/Frameworks/WebRTC.xcframework/ios-arm64" \
  -import-objc-header "$IOS_DIR/Sources/OpenuuIOS/OpenuuScreenBridge.h" \
  -Xlinker -rpath -Xlinker @executable_path/Frameworks \
  -framework Network \
  -framework CoreTelephony \
  -lc++ \
  "${SOURCES[@]}" \
  "$IOS_DIR/Frameworks/OpenuuScreen.xcframework/ios-arm64/libopenuu_screen.a" \
  -emit-executable -o "$OUT/openuu"
file "$OUT/openuu"

SIM_SDK="$(xcrun --sdk iphonesimulator --show-sdk-path)"
xcrun --sdk iphonesimulator swiftc \
  -target arm64-apple-ios15.0-simulator \
  -sdk "$SIM_SDK" \
  -parse-as-library \
  -module-name openuu \
  -F "$IOS_DIR/Frameworks/NativeShell.xcframework/ios-arm64-simulator" \
  -F "$IOS_DIR/Frameworks/WebRTC.xcframework/ios-x86_64_arm64-simulator" \
  -import-objc-header "$IOS_DIR/Sources/OpenuuIOS/OpenuuScreenBridge.h" \
  -Xlinker -rpath -Xlinker @executable_path/Frameworks \
  -framework Network \
  -framework CoreTelephony \
  -lc++ \
  "${SOURCES[@]}" \
  "$IOS_DIR/Frameworks/OpenuuScreen.xcframework/ios-arm64-simulator/libopenuu_screen.a" \
  -emit-executable -o "$OUT/openuu-simulator"
file "$OUT/openuu-simulator"

if [[ "$RUN_XCODEBUILD" -eq 1 ]]; then
  PASSKEY_ARGS=()
  if [[ -n "${OPENUU_PASSKEY_DOMAIN:-}" ]]; then
    PASSKEY_ARGS+=("OPENUU_PASSKEY_DOMAIN=${OPENUU_PASSKEY_DOMAIN}")
  fi
  if [[ "$CODESIGNING" == "NO" ]]; then
    # NativeShell and OpenuuScreen ship arm64 simulator slices only, so the simulator build is arm64 (as above).
    xcodebuild \
      -project "$IOS_DIR/openuu.xcodeproj" \
      -scheme openuu \
      -sdk iphonesimulator \
      -destination 'generic/platform=iOS Simulator' \
      -configuration Debug \
      ARCHS=arm64 \
      CODE_SIGNING_ALLOWED=NO \
      CODE_SIGNING_REQUIRED=NO \
      CODE_SIGN_IDENTITY="" \
      ${PASSKEY_ARGS[@]+"${PASSKEY_ARGS[@]}"} \
      build
    xcodebuild \
      -project "$IOS_DIR/openuu.xcodeproj" \
      -scheme openuu \
      -sdk iphoneos \
      -destination 'generic/platform=iOS' \
      -configuration Debug \
      CODE_SIGNING_ALLOWED=NO \
      CODE_SIGNING_REQUIRED=NO \
      CODE_SIGN_IDENTITY="" \
      ${PASSKEY_ARGS[@]+"${PASSKEY_ARGS[@]}"} \
      build
  else
    xcodebuild \
      -project "$IOS_DIR/openuu.xcodeproj" \
      -scheme openuu \
      -sdk iphoneos \
      -destination 'generic/platform=iOS' \
      -configuration Debug \
      CODE_SIGNING_ALLOWED=YES \
      ${PASSKEY_ARGS[@]+"${PASSKEY_ARGS[@]}"} \
      build
  fi
fi
