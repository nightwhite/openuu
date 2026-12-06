#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
NSH_BIN="${NSH_BIN:-$ROOT_DIR/reference/nsh/target/debug/nsh}"
AAR_SRC="$ROOT_DIR/reference/nsh/dist/nsh/embed/android/nsh.aar"
LIBS_DIR="$ROOT_DIR/apps/android/app/libs"

NO_DEV=1
UI_ONLY=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --no-dev)
      NO_DEV=1
      shift
      ;;
    --with-dev)
      NO_DEV=0
      shift
      ;;
    --ui-only)
      UI_ONLY=1
      shift
      ;;
    *)
      echo "Unknown option: $1 (expected --no-dev, --with-dev, or --ui-only)" >&2
      exit 2
      ;;
  esac
done

if [[ "$UI_ONLY" -eq 0 && -z "${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}" ]]; then
  echo "ANDROID_HOME / ANDROID_SDK_ROOT is not set. Set the Android SDK path or pass --ui-only." >&2
  exit 1
fi

if [[ ! -f "$ROOT_DIR/ui/node_modules/lucide/dist/esm/lucide.mjs" ]]; then
  echo "Missing ui/node_modules/lucide/dist/esm/lucide.mjs. Run 'npm ci --prefix ui' first." >&2
  exit 1
fi

if [[ ! -x "$NSH_BIN" ]]; then
  cargo build --manifest-path "$ROOT_DIR/reference/nsh/Cargo.toml" --locked -p nsh-cli
fi

echo "[1/2] Bundling release NSH UI into apps/android/app/src/main/assets/nsh..."
(
  cd "$ROOT_DIR/ui"
  "$NSH_BIN" build . --release --out "$ROOT_DIR/apps/android/app/src/main/assets/nsh"
)

if [[ "$UI_ONLY" -eq 0 ]]; then
  echo "[2/2] Building nsh.aar via xtask android-embed..."
  XTASK_ARGS=(android-embed)
  if [[ "$NO_DEV" -eq 1 ]]; then
    XTASK_ARGS+=(--no-dev)
  fi
  cargo run --manifest-path "$ROOT_DIR/reference/nsh/Cargo.toml" --locked -p xtask -- "${XTASK_ARGS[@]}"
  if [[ ! -f "$AAR_SRC" ]]; then
    echo "Expected $AAR_SRC after xtask android-embed" >&2
    exit 1
  fi
  mkdir -p "$LIBS_DIR"
  cp "$AAR_SRC" "$LIBS_DIR/nsh.aar"
fi
