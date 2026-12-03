#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
IOS_DIR="$ROOT_DIR/apps/ios"

swift test --package-path "$IOS_DIR"

SDK="$(xcrun --sdk iphoneos --show-sdk-path)"
OUT="$(mktemp -d)"
trap 'rm -rf "$OUT"' EXIT

xcrun --sdk iphoneos swiftc \
  -target arm64-apple-ios15.0 \
  -sdk "$SDK" \
  -parse-as-library \
  -module-name RSDeskIOSCore \
  -emit-module -emit-module-path "$OUT/RSDeskIOSCore.swiftmodule" \
  -emit-library -static -o "$OUT/libRSDeskIOSCore.a" \
  "$IOS_DIR/Sources/RSDeskIOSCore/IOSCore.swift"

xcrun --sdk iphoneos swiftc \
  -target arm64-apple-ios15.0 \
  -sdk "$SDK" \
  -parse-as-library \
  -module-name RSDesk \
  -I "$OUT" \
  -L "$OUT" -lRSDeskIOSCore \
  -F "$IOS_DIR/Frameworks/NativeShell.xcframework/ios-arm64" \
  -F "$IOS_DIR/Frameworks/WebRTC.xcframework/ios-arm64" \
  -Xlinker -rpath -Xlinker @executable_path/Frameworks \
  -lc++ \
  "$IOS_DIR"/Sources/RSDeskIOS/*.swift \
  -emit-executable -o "$OUT/RSDesk"

file "$OUT/RSDesk"
