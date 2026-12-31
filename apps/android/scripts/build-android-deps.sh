#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
NSH_BIN="${NSH_BIN:-$ROOT_DIR/reference/nsh/target/debug/nsh}"
AAR_SRC="$ROOT_DIR/reference/nsh/dist/nsh/embed/android/nsh.aar"
LIBS_DIR="$ROOT_DIR/apps/android/app/libs"
JNI_LIBS_DIR="$ROOT_DIR/apps/android/app/src/main/jniLibs"
JNI_LIB="libopenuu_screen_jni.so"
# Android API 26, the app's minimum: the NDK's clang for each ABI is named after it.
MIN_SDK=26

# The newest version directory of an NDK installation, as "<dir>/<version>".
newest_ndk() {
  local dir="$1" newest
  [[ -d "$dir" ]] || return 1
  newest="$(ls -1 "$dir" | sort -t. -k1,1n -k2,2n -k3,3n | tail -1)"
  [[ -n "$newest" ]] || return 1
  printf '%s/%s' "$dir" "$newest"
}

# Fails unless every LOAD segment of the library is aligned to 16 KB (2**14), as Android 15 on 16 KB
# pages requires. Same check as reference/nsh's xtask android-embed.
check_page_alignment() {
  local bin="$1" library="$2" loads=0 exponent
  while IFS= read -r line; do
    loads=$((loads + 1))
    exponent="${line##*align 2\*\*}"
    exponent="${exponent//[[:space:]]/}"
    if [[ "$exponent" -lt 14 ]]; then
      echo "$library: LOAD alignment is 2**$exponent; 16 KB pages need 2**14" >&2
      exit 1
    fi
  done < <("$bin/llvm-objdump" -p "$library" | awk '$1 == "LOAD"')
  if [[ "$loads" -eq 0 ]]; then
    echo "$library: no LOAD segments found" >&2
    exit 1
  fi
}

# libopenuu_screen_jni.so for arm64-v8a, armeabi-v7a and x86_64: the NDK's clang is the linker and
# the C compiler of the dependencies, and the library is git-ignored under app/src/main/jniLibs.
build_screen_jni() {
  local sdk_root="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}"
  local ndk="${ANDROID_NDK_HOME:-}"
  if [[ -z "$ndk" ]]; then
    ndk="$(newest_ndk "$sdk_root/ndk")" || {
      echo "No NDK found: set ANDROID_NDK_HOME or install an NDK under $sdk_root/ndk." >&2
      exit 1
    }
  fi
  local host
  case "$(uname -s)" in
    Darwin) host=darwin-x86_64 ;;
    Linux) host=linux-x86_64 ;;
    *)
      echo "No NDK host toolchain for $(uname -s)." >&2
      exit 1
      ;;
  esac
  local bin="$ndk/toolchains/llvm/prebuilt/$host/bin"
  if [[ ! -x "$bin/llvm-objdump" || ! -x "$bin/llvm-strip" ]]; then
    echo "$ndk has no usable toolchain under toolchains/llvm/prebuilt/$host." >&2
    exit 1
  fi
  local installed
  installed="$(rustup target list --installed)"

  local abi triple clang_triple env_triple upper clang built dest
  for abi in arm64-v8a armeabi-v7a x86_64; do
    case "$abi" in
      arm64-v8a) triple=aarch64-linux-android; clang_triple=aarch64-linux-android ;;
      armeabi-v7a) triple=armv7-linux-androideabi; clang_triple=armv7a-linux-androideabi ;;
      x86_64) triple=x86_64-linux-android; clang_triple=x86_64-linux-android ;;
    esac
    if ! grep -qx "$triple" <<<"$installed"; then
      echo "Missing Rust target $triple: run 'rustup target add $triple'." >&2
      exit 1
    fi
    env_triple="${triple//-/_}"
    upper="$(printf '%s' "$env_triple" | tr '[:lower:]' '[:upper:]')"
    clang="$bin/${clang_triple}${MIN_SDK}-clang"
    # The page size goes to the linker behind `--`: a RUSTFLAGS variable, which ci.yml and release-signal.yml
    # set, takes the place of flags given by target.
    (
      cd "$ROOT_DIR"
      env \
        "CC_${env_triple}=$clang" \
        "AR_${env_triple}=$bin/llvm-ar" \
        "CARGO_TARGET_${upper}_LINKER=$clang" \
        cargo rustc --locked --release -p openuu-screen-jni --target "$triple" \
          -- -C link-arg=-Wl,-z,max-page-size=16384
    )
    built="$ROOT_DIR/target/$triple/release/$JNI_LIB"
    if [[ ! -f "$built" ]]; then
      echo "Expected $built from the release build" >&2
      exit 1
    fi
    dest="$JNI_LIBS_DIR/$abi/$JNI_LIB"
    mkdir -p "$(dirname "$dest")"
    "$bin/llvm-strip" --strip-unneeded -o "$dest" "$built"
    check_page_alignment "$bin" "$dest"
  done
}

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

echo "[1/3] Bundling release NSH UI into apps/android/app/src/main/assets/nsh..."
(
  cd "$ROOT_DIR/ui"
  "$NSH_BIN" build . --release --out "$ROOT_DIR/apps/android/app/src/main/assets/nsh"
)

if [[ "$UI_ONLY" -eq 0 ]]; then
  echo "[2/3] Building nsh.aar via xtask android-embed..."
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

  echo "[3/3] Building libopenuu_screen_jni.so for the three ABIs (crates/openuu-screen-jni)..."
  build_screen_jni
fi
