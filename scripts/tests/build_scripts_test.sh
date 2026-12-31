#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

assert_contains() {
  local haystack="$1" needle="$2" label="$3"
  if [[ "$haystack" != *"$needle"* ]]; then
    fail "$label: expected '$needle' in output, got: $haystack"
  fi
}

echo "[1/5] Syntax check all build scripts..."
for s in \
  "$ROOT_DIR/scripts/ci-free-disk-space.sh" \
  "$ROOT_DIR/scripts/ci-ensure-android-sdk.sh" \
  "$ROOT_DIR/scripts/ci-verify-server-container.sh" \
  "$ROOT_DIR/scripts/start-test-postgres-linux.sh" \
  "$ROOT_DIR/scripts/start-test-postgres-macos.sh" \
  "$ROOT_DIR/apps/macos/scripts/package-macos.sh" \
  "$ROOT_DIR/apps/android/scripts/build-android-deps.sh" \
  "$ROOT_DIR/apps/ios/scripts/build-ios-deps.sh" \
  "$ROOT_DIR/apps/ios/scripts/build-nativeshell.sh" \
  "$ROOT_DIR/apps/ios/scripts/verify-ios-build.sh"; do
  bash -n "$s"
done
/bin/bash -n "$ROOT_DIR/scripts/start-test-postgres-macos.sh" || fail "start-test-postgres-macos.sh syntax invalid under /bin/bash"

python3 -I "$ROOT_DIR/scripts/tests/macos_signing_test.py"

# Verify ci-ensure-android-sdk.sh reuses any preinstalled NDK 27.* without calling sdkmanager.
FAKE_SDK="$TMP_DIR/fake-android-sdk"
FAKE_ENV="$TMP_DIR/fake-github-env"
mkdir -p \
  "$FAKE_SDK/cmdline-tools/latest/bin" \
  "$FAKE_SDK/platforms/android-35" \
  "$FAKE_SDK/build-tools/35.0.0" \
  "$FAKE_SDK/ndk/27.3.13750724/toolchains/llvm/prebuilt"
touch "$FAKE_SDK/platforms/android-35/android.jar"
printf '#!/usr/bin/env bash\necho "sdkmanager should not be called when r27 NDK exists" >&2\nexit 99\n' \
  > "$FAKE_SDK/cmdline-tools/latest/bin/sdkmanager"
chmod +x "$FAKE_SDK/cmdline-tools/latest/bin/sdkmanager"
: > "$FAKE_ENV"
ANDROID_HOME="$FAKE_SDK" GITHUB_ENV="$FAKE_ENV" bash "$ROOT_DIR/scripts/ci-ensure-android-sdk.sh" >/dev/null
grep -qx "ANDROID_HOME=$FAKE_SDK" "$FAKE_ENV" || fail "ci-ensure-android-sdk.sh did not export ANDROID_HOME"
grep -qx "ANDROID_NDK_HOME=$FAKE_SDK/ndk/27.3.13750724" "$FAKE_ENV" || fail "ci-ensure-android-sdk.sh did not reuse preinstalled 27.* NDK"

# Verify ci-free-disk-space.sh short-circuits cleanly when free space meets threshold
# and rejects non-numeric OPENUU_MIN_FREE_DISK_GB values.
DISK_OUT="$(OPENUU_MIN_FREE_DISK_GB=0 bash "$ROOT_DIR/scripts/ci-free-disk-space.sh" 2>&1)"
assert_contains "$DISK_OUT" "skipping cleanup" "ci-free-disk-space.sh threshold skip"
if OPENUU_MIN_FREE_DISK_GB=abc bash "$ROOT_DIR/scripts/ci-free-disk-space.sh" >/dev/null 2>&1; then
  fail "ci-free-disk-space.sh accepted non-numeric OPENUU_MIN_FREE_DISK_GB"
fi

echo "[2/5] Verify --locked on every cargo invocation and zero silent SKIPPED..."
for s in \
  "$ROOT_DIR/apps/macos/scripts/package-macos.sh" \
  "$ROOT_DIR/apps/android/scripts/build-android-deps.sh" \
  "$ROOT_DIR/apps/ios/scripts/build-ios-deps.sh" \
  "$ROOT_DIR/apps/ios/scripts/build-nativeshell.sh"; do
  while IFS= read -r line; do
    if [[ "$line" != *"--locked"* ]]; then
      fail "$s has unlocked cargo command: $line"
    fi
  done < <(grep -E 'cargo (build|run)' "$s")
done
for s in \
  "$ROOT_DIR/apps/macos/scripts/package-macos.sh" \
  "$ROOT_DIR/apps/android/scripts/build-android-deps.sh" \
  "$ROOT_DIR/apps/ios/scripts/build-ios-deps.sh"; do
  if ! grep -q "ui/node_modules/lucide/dist/esm/lucide.mjs" "$s"; then
    fail "$s missing ui/node_modules/lucide preflight check"
  fi
done

if grep -q "Skipping nsh.aar build" "$ROOT_DIR/apps/android/scripts/build-android-deps.sh"; then
  fail "build-android-deps.sh still contains silent Skipping nsh.aar fallback"
fi
if ! grep -q -- "--no-dev" "$ROOT_DIR/apps/android/scripts/build-android-deps.sh"; then
  fail "build-android-deps.sh missing --no-dev support"
fi

echo "[3/5] Verify build-android-deps.sh fails fast when ANDROID_HOME is unset (even on clean checkout without node_modules)..."
mkdir -p "$TMP_DIR/clean-checkout/apps/android/scripts" "$TMP_DIR/clean-checkout/ui"
cp "$ROOT_DIR/apps/android/scripts/build-android-deps.sh" "$TMP_DIR/clean-checkout/apps/android/scripts/"
set +e
ERR_ANDROID="$(env -u ANDROID_HOME -u ANDROID_SDK_ROOT bash "$TMP_DIR/clean-checkout/apps/android/scripts/build-android-deps.sh" 2>&1)"
RC_ANDROID=$?
set -e
[[ "$RC_ANDROID" -ne 0 ]] || fail "build-android-deps.sh succeeded with ANDROID_HOME unset"
assert_contains "$ERR_ANDROID" "ANDROID_HOME" "missing ANDROID_HOME message on clean checkout"

set +e
ERR_ANDROID_NODEV="$(env -u ANDROID_HOME -u ANDROID_SDK_ROOT bash "$ROOT_DIR/apps/android/scripts/build-android-deps.sh" --no-dev 2>&1)"
RC_ANDROID_NODEV=$?
set -e
[[ "$RC_ANDROID_NODEV" -ne 0 ]] || fail "build-android-deps.sh --no-dev succeeded with ANDROID_HOME unset"
assert_contains "$ERR_ANDROID_NODEV" "ANDROID_HOME" "missing ANDROID_HOME with --no-dev"

set +e
bash "$ROOT_DIR/apps/android/scripts/build-android-deps.sh" --unknown-flag >/dev/null 2>&1
RC_ANDROID_FLAG=$?
set -e
[[ "$RC_ANDROID_FLAG" -ne 0 ]] || fail "build-android-deps.sh accepted unknown flag"

# The page alignment of a built library is read from what the NDK's llvm-objdump prints.
mkdir -p "$TMP_DIR/objdump"
printf '#!/usr/bin/env bash\ncat "$2"\n' > "$TMP_DIR/objdump/llvm-objdump"
chmod +x "$TMP_DIR/objdump/llvm-objdump"
sed -n '/^check_page_alignment() {/,/^}/p' "$ROOT_DIR/apps/android/scripts/build-android-deps.sh" > "$TMP_DIR/check_page_alignment.sh"
page_alignment() {
  printf '    LOAD off    0x0 vaddr 0x0 paddr 0x0 align 2**%s\n         filesz 0x10 memsz 0x10 flags r-x\n' "$@" > "$TMP_DIR/headers"
  bash -c 'set -euo pipefail; source "$1"; check_page_alignment "$2" "$3"' _ \
    "$TMP_DIR/check_page_alignment.sh" "$TMP_DIR/objdump" "$TMP_DIR/headers" 2>&1
}
OUT_ALIGNED="$(page_alignment 14 16)" || fail "a library aligned to 16 KB is refused: $OUT_ALIGNED"
if OUT_ALIGNED="$(page_alignment 14 12)"; then fail "a library with a segment aligned to 4 KB is taken"; fi
assert_contains "$OUT_ALIGNED" "alignment is 2**12" "page alignment of a refused library"

echo "[4/5] Verify verify-ios-build.sh flag & codesigning contracts..."
if ! grep -q -- "--xcode" "$ROOT_DIR/apps/ios/scripts/verify-ios-build.sh"; then
  fail "verify-ios-build.sh missing --xcode support"
fi
if ! grep -q "CODE_SIGNING_ALLOWED=NO" "$ROOT_DIR/apps/ios/scripts/verify-ios-build.sh"; then
  fail "verify-ios-build.sh missing unsigned CODE_SIGNING_ALLOWED=NO configuration"
fi
if ! grep -q -- "-framework Network" "$ROOT_DIR/apps/ios/scripts/verify-ios-build.sh"; then
  fail "verify-ios-build.sh missing -framework Network link flag for NativeShell.xcframework"
fi
if ! grep -q -- "-framework CoreTelephony" "$ROOT_DIR/apps/ios/scripts/verify-ios-build.sh"; then
  fail "verify-ios-build.sh missing -framework CoreTelephony link flag for NativeShell.xcframework"
fi
python3 - "$ROOT_DIR/apps/ios/openuu.xcodeproj/project.pbxproj" <<'PY'
import re, sys
text = open(sys.argv[1], encoding="utf-8").read()
blocks = re.findall(r"OTHER_LDFLAGS\s*=\s*\((.*?)\);", text, flags=re.S)
assert len(blocks) >= 2, f"Expected Debug and Release OTHER_LDFLAGS blocks, found {len(blocks)}"
for idx, block in enumerate(blocks):
    for fw in ("Network", "CoreTelephony"):
        assert re.search(rf'"-framework",\s*"{fw}"', block), (
            f"project.pbxproj OTHER_LDFLAGS block #{idx} missing -framework {fw}"
        )
PY
python3 - "$ROOT_DIR/apps/ios/Sources/OpenuuIOS" <<'PY'
import glob, os, sys
for path in sorted(glob.glob(os.path.join(sys.argv[1], "*.swift"))):
    lines = open(path, encoding="utf-8").read().splitlines()
    for i, line in enumerate(lines):
        if line.strip() == "import OpenuuIOSCore":
            prev = lines[i - 1].strip() if i > 0 else ""
            assert prev == "#if canImport(OpenuuIOSCore)", (
                f"{path}:{i + 1} has unguarded 'import OpenuuIOSCore' (breaks single-target Xcode project)"
            )
PY
if grep -q "SKIPPED" "$ROOT_DIR/apps/ios/scripts/verify-ios-build.sh"; then
  fail "verify-ios-build.sh must not silently print SKIPPED"
fi
grep -q '^android\.useAndroidX=true$' "$ROOT_DIR/apps/android/gradle.properties" || fail "apps/android/gradle.properties missing android.useAndroidX=true"
set +e
bash "$ROOT_DIR/apps/ios/scripts/verify-ios-build.sh" --unknown-flag >/dev/null 2>&1
RC_IOS_FLAG=$?
set -e
[[ "$RC_IOS_FLAG" -ne 0 ]] || fail "verify-ios-build.sh accepted unknown flag"

set +e
ERR_IOS_SIGN="$(OPENUU_IOS_CODESIGNING=INVALID bash "$ROOT_DIR/apps/ios/scripts/verify-ios-build.sh" --xcode 2>&1)"
RC_IOS_SIGN=$?
set -e
[[ "$RC_IOS_SIGN" -ne 0 ]] || fail "verify-ios-build.sh accepted invalid OPENUU_IOS_CODESIGNING"

echo "[5/7] Verify the command watchdog preserves exit codes and kills hung process trees..."
python3 "$ROOT_DIR/scripts/tests/run_with_timeout_test.py" "$ROOT_DIR/scripts/lib/run_with_timeout.py"

echo "[6/7] Verify Swift Testing is the only framework before disabling the empty XCTest runner..."
if grep -RInE 'import XCTest|XCTestCase' "$ROOT_DIR/apps/macos/Tests" "$ROOT_DIR/bridges/macos-host/Tests" --include='*.swift'; then
  fail "macOS tests now use XCTest; stop passing --disable-xctest in verify-e2e.sh"
fi

echo "[7/7] Verify scripts fail fast on missing ui/node_modules/lucide..."
mkdir -p "$TMP_DIR/apps/macos/scripts" "$TMP_DIR/apps/android/scripts" "$TMP_DIR/apps/ios/scripts" "$TMP_DIR/ui"
cp "$ROOT_DIR/apps/macos/scripts/package-macos.sh" "$TMP_DIR/apps/macos/scripts/"
cp "$ROOT_DIR/apps/android/scripts/build-android-deps.sh" "$TMP_DIR/apps/android/scripts/"
cp "$ROOT_DIR/apps/ios/scripts/build-ios-deps.sh" "$TMP_DIR/apps/ios/scripts/"

for s in \
  "$TMP_DIR/apps/macos/scripts/package-macos.sh" \
  "$TMP_DIR/apps/android/scripts/build-android-deps.sh" \
  "$TMP_DIR/apps/ios/scripts/build-ios-deps.sh"; do
  set +e
  ERR_LUCIDE="$(ANDROID_HOME="$TMP_DIR" bash "$s" 2>&1)"
  RC_LUCIDE=$?
  set -e
  [[ "$RC_LUCIDE" -ne 0 ]] || fail "$s succeeded despite missing ui/node_modules/lucide"
  assert_contains "$ERR_LUCIDE" "npm ci --prefix ui" "$s missing lucide remediation"
done

set +e
ERR_ARCH="$(OPENUU_MACOS_ARCH=ppc bash "$TMP_DIR/apps/macos/scripts/package-macos.sh" 2>&1)"
RC_ARCH=$?
ERR_INTEL="$(OPENUU_MACOS_ARCH=x86_64 bash "$TMP_DIR/apps/macos/scripts/package-macos.sh" 2>&1)"
set -e
[[ "$RC_ARCH" -ne 0 ]] || fail "package-macos.sh accepted an unknown OPENUU_MACOS_ARCH"
assert_contains "$ERR_ARCH" "arm64 or x86_64" "package-macos.sh unknown architecture"
assert_contains "$ERR_INTEL" "npm ci --prefix ui" "package-macos.sh must accept x86_64"

# macOS asks about the local network in OpenUU's name and words only with both of these.
for needle in "NSLocalNetworkUsageDescription" \
  "<key>AssociatedBundleIdentifiers</key><array><string>dev.openuu.app</string></array>"; do
  grep -qF "$needle" "$ROOT_DIR/apps/macos/scripts/package-macos.sh" ||
    fail "package-macos.sh missing $needle"
done
if ! grep -q "OPENUU_PASSKEY_DOMAIN" "$ROOT_DIR/apps/macos/scripts/package-macos.sh"; then
  fail "package-macos.sh missing OPENUU_PASSKEY_DOMAIN associated-domains packaging support"
fi
if ! grep -q "com.apple.developer.associated-domains" "$ROOT_DIR/apps/macos/scripts/package-macos.sh"; then
  fail "package-macos.sh missing com.apple.developer.associated-domains entitlement generation"
fi
if [[ ! -f "$ROOT_DIR/apps/ios/Resources/openuu.entitlements" ]]; then
  fail "apps/ios/Resources/openuu.entitlements missing"
fi
python3 - "$ROOT_DIR/apps/ios/openuu.xcodeproj/project.pbxproj" <<'PY'
import re, sys
text = open(sys.argv[1], encoding="utf-8").read()
ent = re.findall(r"CODE_SIGN_ENTITLEMENTS\s*=\s*Resources/openuu\.entitlements;", text)
dom = re.findall(r"OPENUU_PASSKEY_DOMAIN\s*=\s*[^;]+;", text)
assert len(ent) >= 2, f"Expected Debug+Release CODE_SIGN_ENTITLEMENTS in project.pbxproj, found {len(ent)}"
assert len(dom) >= 2, f"Expected Debug+Release OPENUU_PASSKEY_DOMAIN in project.pbxproj, found {len(dom)}"
PY

if grep -Eq '^[[:space:]]*"\$\{PASSKEY_ARGS\[@\]\}"' "$ROOT_DIR/apps/ios/scripts/verify-ios-build.sh"; then
  fail "verify-ios-build.sh must guard empty PASSKEY_ARGS for Bash 3.2 set -u compatibility"
fi
/bin/bash -n "$ROOT_DIR/apps/ios/scripts/verify-ios-build.sh" || fail "verify-ios-build.sh syntax invalid under /bin/bash"
/bin/bash -c 'set -euo pipefail; PASSKEY_ARGS=(); set -- ${PASSKEY_ARGS[@]+"${PASSKEY_ARGS[@]}"}; [[ $# -eq 0 ]]' || fail "Bash 3.2 empty-array guard check failed"

echo "build_scripts_test.sh: ALL PASSED"
