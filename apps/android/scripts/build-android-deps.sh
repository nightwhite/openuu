#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
NSH_BIN="${NSH_BIN:-$ROOT_DIR/reference/nsh/target/debug/nsh}"
AAR_SRC="$ROOT_DIR/reference/nsh/dist/nsh/embed/android/nsh.aar"
LIBS_DIR="$ROOT_DIR/apps/android/app/libs"

if [[ ! -x "$NSH_BIN" ]]; then
  cargo build --manifest-path "$ROOT_DIR/reference/nsh/Cargo.toml" -p nsh-cli
fi

echo "[1/2] Bundling release NSH UI into apps/android/app/src/main/assets/nsh..."
(
  cd "$ROOT_DIR/ui"
  "$NSH_BIN" build . --release --out "$ROOT_DIR/apps/android/app/src/main/assets/nsh"
)

if [[ -n "${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}" ]]; then
  echo "[2/2] Building nsh.aar via xtask android-embed..."
  cargo run --manifest-path "$ROOT_DIR/reference/nsh/Cargo.toml" -p xtask -- android-embed
  mkdir -p "$LIBS_DIR"
  cp "$AAR_SRC" "$LIBS_DIR/nsh.aar"
else
  echo "[2/2] Skipping nsh.aar build: ANDROID_HOME / ANDROID_SDK_ROOT not set."
fi
