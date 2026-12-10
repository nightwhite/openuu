#!/usr/bin/env bash
# Ensure Android SDK platform 35, build-tools 35.0.0, and an NDK r27 exist on
# a GitHub-hosted Linux runner, preferring any preinstalled 27.* NDK to avoid
# unnecessary multi-GB downloads when runner images update patch versions.
set -euo pipefail
: "${GITHUB_ENV:?GITHUB_ENV is required}"

SDK_ROOT="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-/usr/local/lib/android/sdk}}"
sdkmanager="$SDK_ROOT/cmdline-tools/latest/bin/sdkmanager"
if [[ ! -x "$sdkmanager" ]]; then
  for cand in "$SDK_ROOT"/cmdline-tools/*/bin/sdkmanager; do
    if [[ -x "$cand" ]]; then
      sdkmanager="$cand"
      break
    fi
  done
fi
test -x "$sdkmanager"

find_r27_ndk() {
  local ndk_root="$1/ndk" ver found=""
  [[ -d "$ndk_root" ]] || return 1
  while IFS= read -r ver; do
    if [[ -d "$ndk_root/$ver/toolchains/llvm/prebuilt" ]]; then
      found="$ndk_root/$ver"
    fi
  done < <(find "$ndk_root" -mindepth 1 -maxdepth 1 -type d -name '27.*' -exec basename {} \; | sort -t. -k1,1n -k2,2n -k3,3n)
  [[ -n "$found" ]] || return 1
  printf '%s' "$found"
}

missing=()
[[ -f "$SDK_ROOT/platforms/android-35/android.jar" ]] || missing+=("platforms;android-35")
[[ -d "$SDK_ROOT/build-tools/35.0.0" ]] || missing+=("build-tools;35.0.0")
ndk_dir="$(find_r27_ndk "$SDK_ROOT" || true)"
if [[ -z "$ndk_dir" ]]; then
  missing+=("ndk;27.2.12479018")
  ndk_dir="$SDK_ROOT/ndk/27.2.12479018"
fi

if [[ ${#missing[@]} -gt 0 ]]; then
  { yes || true; } | "$sdkmanager" --sdk_root="$SDK_ROOT" "${missing[@]}" >/dev/null
fi

test -f "$SDK_ROOT/platforms/android-35/android.jar"
test -d "$SDK_ROOT/build-tools/35.0.0"
test -d "$ndk_dir/toolchains/llvm/prebuilt"
echo "Using Android SDK=$SDK_ROOT NDK=$ndk_dir"
printf 'ANDROID_HOME=%s\n' "$SDK_ROOT" >> "$GITHUB_ENV"
printf 'ANDROID_NDK_HOME=%s\n' "$ndk_dir" >> "$GITHUB_ENV"
