#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
IOS_DIR="$ROOT_DIR/apps/ios"

RUN_XCODEBUILD="${RSDESK_IOS_XCODEBUILD:-0}"
CODESIGNING="${RSDESK_IOS_CODESIGNING:-NO}"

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
    echo "Invalid RSDESK_IOS_CODESIGNING=$CODESIGNING (expected NO or YES)" >&2
    exit 2
    ;;
esac

swift test --package-path "$IOS_DIR"

SDK="$(xcrun --sdk iphoneos --show-sdk-path)"
OUT="$(mktemp -d)"
trap 'rm -rf "$OUT"' EXIT

xcrun --sdk iphoneos swiftc \
  -target arm64-apple-ios15.0 \
  -sdk "$SDK" \
  -parse-as-library \
  -module-name RSDesk \
  -F "$IOS_DIR/Frameworks/NativeShell.xcframework/ios-arm64" \
  -F "$IOS_DIR/Frameworks/WebRTC.xcframework/ios-arm64" \
  -Xlinker -rpath -Xlinker @executable_path/Frameworks \
  -framework Network \
  -framework CoreTelephony \
  -lc++ \
  "$IOS_DIR"/Sources/RSDeskIOSCore/*.swift \
  "$IOS_DIR"/Sources/RSDeskIOS/*.swift \
  -emit-executable -o "$OUT/RSDesk"

file "$OUT/RSDesk"

if [[ "$RUN_XCODEBUILD" -eq 1 ]]; then
  PASSKEY_ARGS=()
  if [[ -n "${RSDESK_PASSKEY_DOMAIN:-}" ]]; then
    PASSKEY_ARGS+=("RSDESK_PASSKEY_DOMAIN=${RSDESK_PASSKEY_DOMAIN}")
  fi
  if [[ "$CODESIGNING" == "NO" ]]; then
    xcodebuild \
      -project "$IOS_DIR/RSDesk.xcodeproj" \
      -scheme RSDesk \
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
      -project "$IOS_DIR/RSDesk.xcodeproj" \
      -scheme RSDesk \
      -sdk iphoneos \
      -destination 'generic/platform=iOS' \
      -configuration Debug \
      CODE_SIGNING_ALLOWED=YES \
      ${PASSKEY_ARGS[@]+"${PASSKEY_ARGS[@]}"} \
      build
  fi
fi
