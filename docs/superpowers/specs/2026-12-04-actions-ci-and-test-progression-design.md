# openuu GitHub Actions CI/CD & Progressive Automated Testing Design

Date: 2026-12-04
Repository: `nightwhite/openuu`
Status: Proposed (Pending User Approval)

## 1. Intent & Why

openuu spans five tightly coupled runtimes and packaging targets:

1. Shared Rust protocol/auth/ledger/WebRTC crates (`openuu-core`, `openuu-server`, `openuu-hostd`) + deployable `openuu-server` Docker image (`deploy/coturn/Dockerfile.signal`).
2. Cross-platform NSH UI (`ui/`) + Rust native extension (`crates/openuu-nsh-ext`) + `reference/nsh` toolchain.
3. macOS host & viewer (`bridges/macos-host`, `apps/macos`, `apps/macos/scripts/package-macos.sh` -> `openuu.app`).
4. iOS controller app (`apps/ios`, `NativeShell.xcframework`, `WebRTC.xcframework`, `apps/ios/openuu.xcodeproj`).
5. Android controller app (`apps/android`, `nsh.aar`, AGP `8.7.2` / Kotlin `2.0.21` / `compileSdk = 35`).

Currently:
- There is **no** `.github/workflows/` CI/CD configuration.
- `.gitmodules` references a private repository (`reference/nsh-coss` -> `https://github.com/nightwhite/nsh-coss.git`) even though `ui/` only reads a single 146-line theme file (`theme.json`), which blocks standard `GITHUB_TOKEN` GitHub Actions checkouts.
- `apps/android/` lacks a checked-in Gradle Wrapper (`gradlew`), and `build-android-deps.sh` silently skips `nsh.aar` when `ANDROID_HOME` is unset and compiles both `nsh.aar` and unused `nsh-dev.aar`.
- `scripts/verify-e2e.sh` runs slowly in reverse cost order (packaging `openuu.app` before `nsh test ui`), assumes interactive local macOS TCC permissions and hardware VideoToolbox encoding (`--encode-selftest`, `--check-permissions`, real-capture `loopback_smoke`), lacks Rust formatting/linting gates, prints `SKIPPED` for unconfigured targets, lacks fail-fast daemon death detection and failure log dumps during readiness polling, and emits `Killed: 9` noise on normal exit.

This design makes the repository self-contained for zero-secret GitHub Actions builds, introduces multi-platform CI + `openuu-server` GHCR image publishing (unblocking Sealos deployment), and refactors `scripts/verify-e2e.sh` into a staged, fail-fast, profile-driven verification harness with **zero silent fallbacks or silent skips**.

## 2. Goals, Non-Goals, and Anti-Goals

### Goals
- **Zero-secret Actions CI:** All PR and `main` branch builds run on GitHub-hosted runners (`ubuntu-24.04`, `macos-15`) using only `GITHUB_TOKEN`, with no PATs, SSH keys, or Apple Developer certificates required.
- **Strict Rust hygiene from day one:** Format existing Rust sources and resolve existing `clippy -D warnings` diagnostics across `crates/` (without `#[allow]` suppressions or behavior changes) so `cargo fmt --check` and `cargo clippy -- -D warnings` are enforced strictly on every run.
- **Full platform CI coverage:** Automated build and test verification across Linux Rust workspace + `openuu-server` container, NSH UI + `openuu-nsh-ext`, macOS (`openuu.app` artifact), iOS (`OpenuuIOSCore` tests + `swiftc` + unsigned `xcodebuild`), and Android (`nsh.aar` + JUnit + `app-debug.apk`).
- **Automated `openuu-server` container delivery:** Publish `ghcr.io/<owner>/openuu-server` on `main` / tag builds (`linux/amd64`) after container `/healthz` verification.
- **Progressive fail-fast test runner (`L0 -> L1 -> L2 -> L3`):** Order fast static/unit gates ahead of daemon/protocol tests, packaging, and local hardware E2E, with supervised process lifecycle, early-exit readiness checks, and automatic failure log dumps.
- **Explicit profile contracts:** Separate headless CI verification from local macOS hardware/TCC verification via explicit `--profile` selection so every step inside a profile is strictly required and verified.

### Non-Goals
- Signed/notarized Apple `.dmg` or App Store `.ipa` distribution (requires Apple Developer certificates and provisioning profiles; out of scope for zero-secret CI).
- Android emulator or iOS Simulator UI instrumentation tests on Actions runners (left for explicit local or future dedicated device-farm stages).
- Deploying to Sealos Hangzhou inside this change (handled separately once the user completes Sealos Hangzhou login, consuming the `Dockerfile.signal` / GHCR image verified here).

### Anti-Goals (Strictly Forbidden)
- **Zero silent fallbacks or silent downgrades:** Never silently fall back to software encoding in `VideoToolboxH264Encoder`, never spoof or bypass TCC `check_permissions`, and never mask a missing prerequisite or unsupported environment as `PASS` or `SKIPPED` inside a requested target/profile.
- **No external network coupling to private submodules:** Never keep private repository submodule dependencies in `.gitmodules` for a static JSON file.

## 3. Constraints Discovered in the Codebase

1. **Private submodule usage (`ui/nsh.json` + `.gitmodules`):**
   - `grep` across `ui/`, `crates/`, `apps/`, `bridges/` confirms zero source imports from `@nsh-coss/theme` or `@nsh-coss/ui`.
   - Only `ui/nsh.json:6` reads `../reference/nsh-coss/packages/theme/theme.json`.
2. **UI npm dependency (`ui/package.json`, `ui/nsh.json:17`):**
   - `ui/nsh.json` aliases `"lucide": "./node_modules/lucide/dist/esm/lucide.mjs"`, backed by `ui/package.json` (`lucide: 1.75.0`) and `ui/package-lock.json`. Clean checkouts must run `npm ci --prefix ui` before any `nsh check`, `nsh test`, `nsh build`, or `nsh package`.
3. **Two Cargo lockfiles + `reference/nsh` lockfile:**
   - Root workspace (`Cargo.toml` + `Cargo.lock`) builds `openuu-core`, `openuu-server`, `openuu-hostd` (`rust-version = "1.97"`, `edition = "2024"`, pure Rust `ring`/`rustls` + bundled `rusqlite`).
   - `crates/openuu-nsh-ext` has its own `[workspace]` and `Cargo.lock`; `crates/openuu-nsh-ext/build.rs` returns immediately when `CARGO_CFG_TARGET_OS != "macos"`, and `nsh-platform-macos` is gated behind `[target.'cfg(target_os = "macos")'.dependencies]`.
   - `reference/nsh` has `Cargo.lock` and `reference/nsh/rust-toolchain.toml` (which declares 7 targets including all iOS/Android triples). On CI, `dtolnay/rust-toolchain@stable` with per-job `targets:` avoids pulling mobile targets onto Linux-only jobs.
   - Building `nsh-cli` and `xtask` from `reference/nsh` on Linux requires `clang` and `libclang-dev` (for `rquickjs` bindgen).
4. **Hosted macOS runner limits (`macos-15`):**
   - `SecurityAndPermissions.swift` checks `CGPreflightScreenCaptureAccess()` and `AXIsProcessTrusted()`, which return `false` on unattended GitHub-hosted VMs.
   - `VideoToolboxH264Encoder` sets `kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: true`, which fails inside virtualized CI runners without Apple hardware encode access.
   - `HostDaemon::handle_handshake` calls `require_permissions()` first, so live `openuu-hostd` + `openuu-bridge-host` `loopback_smoke` cannot pass on hosted macOS VMs without faking permissions/encoders (forbidden).
   - Meanwhile, `openuu-hostd` **already** exercises real WebRTC PeerConnection + ICE + challenge-response auth + DataChannel + device revocation + SQLite recovery with `MockBridge` in `crates/openuu-hostd/tests/daemon_lifecycle.rs` and `crates/openuu-nsh-ext/tests/exports.rs`, and `apps/macos` + `bridges/macos-host` unit tests (`MacShellTests`, `OpenuuBridgeTests`) test pointer math, virtual display mode math, plist generation, Annex-B NALU parsing, and `openuu_mac_video_view_*` C-FFI without hardware capture.
5. **Android build prerequisites (`reference/nsh/crates/xtask/src/android.rs`, `apps/android/`):**
   - `xtask android-embed` compiles `nsh-platform-android` (`libnsh.so`) for `arm64-v8a`, `armeabi-v7a`, `x86_64`, runs `llvm-objdump` 16 KB LOAD alignment verification, compiles Java runtime with JDK 17 (`--release 17`) against `platforms/android-35/android.jar` and `d8` from `build-tools`, and outputs `nsh.aar` (plus `nsh-dev.aar` unless `--no-dev` is passed).
   - `apps/android/` uses AGP `8.7.2` + Kotlin `2.0.21` + `compileSdk = 35` + `minSdk = 26`, and currently has no Gradle Wrapper checked in.
6. **iOS build prerequisites (`apps/ios/scripts/build-ios-deps.sh`, `apps/ios/openuu.xcodeproj`):**
   - Requires `aarch64-apple-ios` and `aarch64-apple-ios-sim` Rust targets, downloads `WebRTC-M158.xcframework.zip` with SHA256 verification (`dd26ba28fb9c8dbc82f4be3085e8d112a4e2a4e654e1786a9977a748c24c4912`), builds `NativeShell.xcframework` via `xtask ios-embed --no-catalyst --no-dev`, and bundles `ui/` via `nsh build . --release`.
   - `openuu.xcodeproj/project.pbxproj` sets `DEVELOPMENT_TEAM = SJYU2X9Z6P` and `CODE_SIGN_STYLE = Automatic`; CI must override with `CODE_SIGNING_ALLOWED=NO CODE_SIGNING_REQUIRED=NO CODE_SIGN_IDENTITY=""`.

## 4. Approaches Considered & Selection

### A. Private `nsh-coss` Submodule Resolution
- **Approach 1: Require `GH_PAT` / SSH deploy key secret in Actions to clone `nightwhite/nsh-coss`.**
  - *Tradeoff:* Fragile secret rotation, breaks forks/PRs from external contributors, unnecessary network dependency for one JSON file.
- **Approach 2 (Selected): Vendor `theme.json` into `ui/theme.json` and remove `reference/nsh-coss` submodule.**
  - *Tradeoff:* Copies one 146-line theme definition locally; if upstream `nsh-coss` theme tokens change later, `ui/theme.json` must be updated explicitly. In exchange, `actions/checkout` works with default `GITHUB_TOKEN` everywhere and eliminates dead `@nsh-coss/*` aliases.

### B. GitHub Actions Workflow Topology
- **Approach 1: 5 independent flat workflows running on every push/PR.**
  - *Tradeoff:* Immediately spins up expensive `macos-15` runners (10x minute multiplier) even when `openuu-core` or `ui/` fails lint/unit tests in 90 seconds; scattered required status checks.
- **Approach 2 (Selected): 2-phase DAG in `.github/workflows/ci.yml` + separate `.github/workflows/release-signal.yml`.**
  - *Tradeoff:* Adds ~2-3 minutes of fast Ubuntu gating before macOS/iOS/Android jobs start, but prevents wasted macOS runner minutes on broken commits, provides a single `ci-gate` summary check for branch protection, and keeps `ci.yml` read-only (`contents: read`) while isolating registry push permissions (`packages: write`) in `release-signal.yml`.

### C. Test Progression & Hardware-Boundary Handling (`scripts/verify-e2e.sh`)
- **Approach 1: Auto-detect missing TCC/VideoToolbox/Android/iOS in `verify-e2e.sh` and print `SKIPPED` or switch to software mock.**
  - *Tradeoff:* Violates zero-silent-fallback policy; a broken CI runner or accidentally revoked permission looks green with silent skips.
- **Approach 2 (Selected): Explicit `--profile` contracts (`ci-linux-core`, `ci-ui`, `ci-macos`, `ci-ios`, `ci-android`, `local-mac`) arranged in progressive gates `L0 -> L1 -> L2 -> L3`.**
  - *Tradeoff:* Callers/CI pass an explicit profile (defaulting to `local-mac` when run directly with no `--profile` on macOS, or failing if invoked without `--profile` on Linux unless `ci-linux` is passed — explicitly defined below). Every step inside the active profile is mandatory and fails hard if prerequisites are absent. Zero runtime mocks or skips are injected behind the user's back.

## 5. Detailed Design

### 5.1 Workstream 1: Self-Contained Repository & Dependency Hygiene
1. Copy `reference/nsh-coss/packages/theme/theme.json` verbatim to `ui/theme.json`.
2. Update `ui/nsh.json`:
   - Change `"theme"` to `"./theme.json"`.
   - Remove `"@nsh-coss/theme"` and `"@nsh-coss/ui"` from `resolve.alias`, leaving `"lucide": "./node_modules/lucide/dist/esm/lucide.mjs"`.
3. Remove `reference/nsh-coss` submodule cleanly:
   - Remove its `[submodule "reference/nsh-coss"]` block from `.gitmodules` (leaving only `reference/nsh`).
   - Remove the submodule gitlink entry and local `.git/modules/reference/nsh-coss` metadata.
4. Standardize Android Gradle `8.10.2` execution (without committing an unverified binary `gradle-wrapper.jar`, since this host lacks a local JDK/Gradle toolchain):
   - In `.github/workflows/ci.yml` (`android-app`), use `gradle/actions/setup-gradle@v4` pinned to `gradle-version: "8.10.2"` (matching AGP `8.7.2` and JDK `17`).
   - In `scripts/verify-e2e.sh` (`android-build`), invoke `apps/android/gradlew` if executable, else require `gradle` on `PATH` (failing non-zero if neither exists).
5. Harden existing build helper scripts (without altering runtime app behavior):
   - `apps/macos/scripts/package-macos.sh`:
     - Verify `ui/node_modules/lucide/dist/esm/lucide.mjs` exists up front (fail fast with `Run 'npm ci --prefix ui'` if missing).
     - Pass `--locked` to `cargo build` for both `reference/nsh` (`nsh-cli`) and root `openuu-hostd`.
     - Verify all four embedded binaries (`openuu`, `openuu-hostd`, `openuu-bridge-host`, `openuu-helper`), `capabilities.json` (`"application": true`), and `Contents/Resources/dev.openuu.hostd.plist.template` exist before `codesign --verify --deep --strict`.
   - `apps/android/scripts/build-android-deps.sh`:
     - Verify `ui/node_modules/lucide/dist/esm/lucide.mjs` exists up front.
     - Pass `--locked` to `reference/nsh` `cargo build` / `cargo run`.
     - Default to `--no-dev` (passing `--no-dev` to `xtask android-embed` and accepting `--no-dev` idempotently, with `--with-dev` to opt into `nsh-dev.aar`), cutting NDK compile time in half.
     - Remove silent `Skipping nsh.aar build: ANDROID_HOME / ANDROID_SDK_ROOT not set`: fail exit `1` immediately up front (before building `nsh-cli` or bundling UI) if `ANDROID_HOME`/`ANDROID_SDK_ROOT` is unset, unless `--ui-only` is explicitly passed.
   - `apps/ios/scripts/build-ios-deps.sh` & `apps/ios/scripts/verify-ios-build.sh`:
     - Pass `--locked` to `reference/nsh` `cargo build` / `cargo run` and verify `ui/node_modules/lucide/dist/esm/lucide.mjs` exists.
     - Keep plain `verify-ios-build.sh` scoped to `swift test` (`OpenuuIOSTests`) + `xcrun --sdk iphoneos swiftc` compile/link verification.
     - Add `--xcode` flag (or `OPENUU_IOS_XCODEBUILD=1`) to `verify-ios-build.sh` to run `xcodebuild -project apps/ios/openuu.xcodeproj -scheme openuu -sdk iphoneos -destination 'generic/platform=iOS' -configuration Debug`, controlled by `OPENUU_IOS_CODESIGNING=NO|YES` (default `NO`, passing `CODE_SIGNING_ALLOWED=NO CODE_SIGNING_REQUIRED=NO CODE_SIGN_IDENTITY=""`; `YES` enables signed build verification when developer certificates are present). No silent `SKIPPED` if `--xcode` is requested and the iOS SDK is unavailable.

### 5.2 Workstream 2: Refactored Progressive Test Runner (`scripts/verify-e2e.sh`)

Keep `scripts/verify-e2e.sh` as the single user-facing entry point (preserving existing muscle memory) while modularizing internal functions cleanly (`scripts/verify-e2e.sh` + optional `scripts/lib/verify_common.sh` if length exceeds ~200 lines) and exposing a `--plan` dry-run mode for unit testing the orchestrator itself.

#### CLI Interface
```
scripts/verify-e2e.sh [--profile <name>] [--stage <L0|L1|L2|L3|all>]
                      [--with-ios] [--with-android] [--with-coturn] [--with-docker]
                      [--plan]
```
- **Default `--profile` resolution (explicit, OS-aware, fail-closed):**
  - If `--profile` is omitted: on `Darwin` defaults to `local-mac`; on `Linux` defaults to `ci-linux` (since Linux has no macOS Swift/hardware capture); on unsupported OS exits non-zero.
- **Supported profiles and exact contract matrix:**
  - `ci-linux`: `L0` (`preflight`, `rust-lint`, `rust-unit`, `ui-verify`) -> `L1` (`signal-live-smoke`, plus `signal-docker-smoke` if `--with-docker`).
  - `ci-linux-core`: `L0` (`rust-lint`, `rust-unit`) -> `L1` (`signal-live-smoke`) — no submodules or `ui/node_modules` needed.
  - `ci-ui`: `L0` (`preflight-ui`, `ext-lint`, `ext-unit`, `ui-verify`) — runs on Linux or macOS.
  - `ci-macos`: `L0` (`preflight`, `ext-lint`, `ext-unit`, `ui-verify`, `swift-macos-unit`) -> `L1` (`bridge-ipc-contract` non-TCC JSON-line schema check against `openuu-bridge-host --check-permissions`) -> `L2` (`package-macos`). Hardware capture (`L3`) is explicitly marked `NOT IN PROFILE (hosted VM lacks TCC & hardware VideoToolbox)`.
  - `ci-ios`: `L0` (`preflight-ui`, `swift-ios-unit`) -> `L2` (`ios-deps` via `build-ios-deps.sh`, `ios-build` via `OPENUU_IOS_CODESIGNING=NO bash apps/ios/scripts/verify-ios-build.sh --xcode`).
  - `ci-android`: `L0` (`preflight-android`: verify `ANDROID_HOME`/`ANDROID_SDK_ROOT`, `ui/node_modules/lucide/dist/esm/lucide.mjs`, executable `./gradlew` or `gradle`, JDK 17) -> `L2` (`android-build`: run `build-android-deps.sh --no-dev` first so `app/libs/nsh.aar` and `app/src/main/assets/nsh/` exist for `MainActivity.kt`, then `(cd apps/android && "$GRADLE_BIN" --no-daemon testDebugUnitTest assembleDebug)` and assert `app/build/outputs/apk/debug/app-debug.apk` exists).
  - `local-mac`: `L0` (`preflight`, `rust-lint`, `rust-unit`, `ext-lint`, `ext-unit`, `ui-verify`, `swift-macos-unit`) -> `L1` (`signal-live-smoke`) -> `L2` (`package-macos`) -> `L3` (`hardware-encode-selftest`, `permissions-strict-true`, `real-loopback-smoke`, `sigkill-ledger-recovery`). Optional `--with-ios`, `--with-android`, `--with-coturn`, `--with-docker` explicitly add those targets as mandatory checks (failing if tools are missing).

#### Gate Definitions (`L0 -> L1 -> L2 -> L3`)
1. **L0 — Fast Static & Unit Gates (run before packaging/E2E):**
   - `preflight`: assert `ui/node_modules/lucide/dist/esm/lucide.mjs` exists (for profiles needing UI), required CLIs (`cargo`, `python3`, `curl`, plus `swift`/`xcodebuild`/`sdkmanager` per profile) exist. Build `nsh-cli` with `--locked` only if `$NSH_BIN` is missing or stale.
   - `rust-lint`: `cargo fmt --manifest-path Cargo.toml --all --check` and `cargo clippy --manifest-path Cargo.toml --locked --workspace --all-targets -- -D warnings`.
   - `ext-lint`: `rustfmt --edition 2024 --check crates/openuu-nsh-ext/build.rs crates/openuu-nsh-ext/src/*.rs crates/openuu-nsh-ext/tests/*.rs crates/openuu-nsh-ext/examples/*.rs` (explicit file globs so `reference/nsh` submodule is never traversed) and `cargo clippy --manifest-path crates/openuu-nsh-ext/Cargo.toml --locked --all-targets -- -D warnings`.
   - `rust-unit`: `cargo test --manifest-path Cargo.toml --locked --workspace` (runs `openuu-core`, `openuu-server`, and `openuu-hostd` `MockBridge` full WebRTC/auth/ledger tests).
   - `ext-unit`: `cargo test --manifest-path crates/openuu-nsh-ext/Cargo.toml --locked`.
   - `ui-verify`: `(cd "$ROOT_DIR" && "$NSH_BIN" check ui && "$NSH_BIN" test ui)`.
   - `swift-macos-unit`: `swift test --package-path bridges/macos-host` and `swift test --package-path apps/macos`.
   - `swift-ios-unit`: `swift test --package-path apps/ios`.
2. **L1 — Headless Daemon & Protocol Smoke (no TCC / no VideoToolbox required):**
   - `signal-live-smoke`:
     - Build `openuu-server` (`--locked`), pick ephemeral localhost port, launch via `start_supervised_bg`.
     - `wait_for_condition_or_die` checks `kill -0 "$SIG_PID"` on every 100ms iteration; exits immediately with log dump if the daemon dies.
     - Verify `GET /healthz` returns HTTP 200 `ok` and `GET /v1/ice-config?user=smoke` (missing `host_id`) returns HTTP `403`.
     - Run a self-contained pure Python 3 stdlib RFC 6455 WebSocket client helper (`scripts/lib/ws_register_probe.py`, using only `socket`, `hashlib`, `base64`, `os`, `struct`, `json` — zero external deps, zero `Cargo.lock` edits, zero fake `hostd` bridge stubs) against `ws://127.0.0.1:$SIGNAL_PORT/ws`: send `SignalMessage::RegisterHost`, assert `register_host` ack frame, hold connection open while `curl` asserts `GET /v1/hosts` contains `smoke-mac` and `GET /v1/ice-config?user=smoke&host_id=smoke-mac` returns JSON with non-empty `stun` and `turn[0].credential`.
   - `bridge-ipc-contract` (for `ci-macos`):
     - Build `openuu-bridge-host`, run `openuu-bridge-host --check-permissions`, parse stdout JSON and verify boolean keys `screenRecording`, `accessibility`, `screenLocked` are present without requiring `true`.
   - `signal-docker-smoke` (when `--with-docker`):
     - `docker build -f deploy/coturn/Dockerfile.signal -t openuu-server:ci .` -> run ephemeral container -> poll `http://127.0.0.1:<port>/healthz` -> assert `ok` -> clean `docker rm -f`.
3. **L2 — Packaging & Native App Artifacts:**
   - `package-macos`: run `apps/macos/scripts/package-macos.sh`; verify binaries & strict codesign.
   - `ios-build`: run `apps/ios/scripts/build-ios-deps.sh` followed by `OPENUU_IOS_CODESIGNING=NO bash apps/ios/scripts/verify-ios-build.sh --xcode` (in `ci-ios`; `OPENUU_IOS_CODESIGNING=YES` only when explicitly requested locally).
   - `android-build` (`ci-android` / `--with-android`): run `apps/android/scripts/build-android-deps.sh --no-dev`, assert `apps/android/app/libs/nsh.aar` and `apps/android/app/src/main/assets/nsh` exist, then `(cd apps/android && ./gradlew --no-daemon testDebugUnitTest assembleDebug)` and assert `app/build/outputs/apk/debug/app-debug.apk` exists.
4. **L3 — Real Hardware Capture, TCC & Crash-Recovery E2E (`local-mac` + opt-in relays):**
   - `hardware-encode-selftest`: `"$BRIDGE_BIN_DIR/openuu-bridge-host" --encode-selftest` (must succeed and output `hardware=true`).
   - `permissions-strict-true`: `"$BRIDGE_BIN_DIR/openuu-bridge-host" --check-permissions` asserted `screenRecording == True and accessibility == True and screenLocked == False`; on failure prints the exact `openuu-bridge-host` binary path and macOS Privacy & Security pane required.
   - `real-loopback-smoke`: start supervised `openuu-server` and `openuu-hostd` -> verify `hostd.sock` & `/v1/hosts` -> `start_pairing` -> run `loopback_smoke` -> assert exit `0`.
   - `sigkill-ledger-recovery`: query real display modes via `openuu-bridge-host`, insert unsettled row into `saved_display_modes` in `openuu.sqlite`, issue **intentional** `kill -9` on `openuu-hostd`, restart supervised `openuu-hostd`, wait for `hostd.sock` + `"recovered"` in `hostd-restart.log`.
   - `coturn-live-probe` (only when `--with-coturn`): verify `turnserver` or `docker` is running (fail if not), start temporary Coturn container/process, verify TURN credential authentication and relay reachability.

#### Process Supervision, Failure Diagnostics & Summary Reporting
- **Supervised background start + `wait_for_condition_or_die`:** Every poll checks `kill -0 "$pid"`; if dead, immediately prints `FATAL: <name> exited early (pid=$pid)` and dumps logs without sleeping the remaining timeout.
- **`ERR` / `EXIT` traps:** On any non-zero failure, automatically prints contents of `$SMOKE_DIR/signal.log`, `$SMOKE_DIR/hostd.log`, `$SMOKE_DIR/hostd-restart.log` (when created). On normal teardown, sends `SIGTERM`, waits up to 2s cleanly, and suppresses job-control noise (no `Killed: 9` spam).
- **Stage timing & summary table:** Records `(stage_name, gate, status, duration_s)` for every executed check plus explicit `NOT IN PROFILE` entries for excluded gates; writes Markdown table to stdout and appends to `$GITHUB_STEP_SUMMARY` when set.

#### Self-Tests for the Verification Orchestrator (`scripts/tests/verify_runner_test.sh`)
- Add deterministic test script verifying `--plan` gate ordering (`L0` before `L1` before `L2` before `L3`) for every profile, failure on unknown flags/profiles, failure on missing `ui/node_modules/lucide`, immediate abort on early child process exit in `wait_for_condition_or_die`, and clean `SIGTERM` teardown output free of `Killed: 9`.

### 5.3 Workstream 3: GitHub Actions Workflows

#### Workflow 1: `.github/workflows/ci.yml`
- **Triggers:** `push` (`branches: [main]`), `pull_request` (`branches: [main]`), `workflow_dispatch`.
- **Permissions:** `contents: read`.
- **Concurrency:** `group: ci-${{ github.event.pull_request.number || github.ref }}`, `cancel-in-progress: true`.
- **Env:** `CARGO_INCREMENTAL: "0"`, `CARGO_PROFILE_DEV_DEBUG: "0"`, `CARGO_TERM_COLOR: always`.
- **Jobs:**
  1. `rust-core` (`ubuntu-24.04`, `timeout-minutes: 20`):
     - `actions/checkout@v4` (no submodules)
     - Run `bash scripts/tests/verify_runner_test.sh` (verifies orchestrator `--plan` gate ordering, invalid profile failure, missing `ui/node_modules/lucide` failure, early child exit abort, and clean `SIGTERM` teardown)
     - `dtolnay/rust-toolchain@stable` with `components: rustfmt, clippy`
     - `Swatinem/rust-cache@v2` (root workspace)
     - Run `bash scripts/verify-e2e.sh --profile ci-linux-core`
  2. `ui-and-nsh-ext` (`ubuntu-24.04`, `timeout-minutes: 30`):
     - `actions/checkout@v4` with `submodules: true` (clones public `reference/nsh` only)
     - `sudo apt-get update && sudo apt-get install -y clang libclang-dev pkg-config`
     - `actions/setup-node@v4` (`node-version: "22"`, `cache: npm`, `cache-dependency-path: ui/package-lock.json`)
     - `dtolnay/rust-toolchain@stable` with `components: rustfmt, clippy`
     - `Swatinem/rust-cache@v2` caching `crates/openuu-nsh-ext -> crates/openuu-nsh-ext/target` and `reference/nsh -> reference/nsh/target`
     - `npm ci --prefix ui`
     - `bash scripts/verify-e2e.sh --profile ci-ui`
  3. `signal-container` (`ubuntu-24.04`, `timeout-minutes: 20`):
     - `actions/checkout@v4` (no submodules)
     - `docker/setup-buildx-action@v3`
     - `docker/build-push-action@v6` (`context: .`, `file: deploy/coturn/Dockerfile.signal`, `load: true`, `tags: openuu-server:ci`, GHA build cache)
     - Run container on `127.0.0.1:8443` with smoke env vars and assert `curl -sf http://127.0.0.1:8443/healthz | grep -q ok`, dumping `docker logs` on failure.
  4. `macos-app` (`needs: [rust-core, ui-and-nsh-ext]`, `runs-on: macos-15`, `timeout-minutes: 45`):
     - `actions/checkout@v4` with `submodules: true`
     - `actions/setup-node@v4` (`node-version: "22"`, `cache: npm`, `cache-dependency-path: ui/package-lock.json`)
     - `dtolnay/rust-toolchain@stable` with `components: rustfmt, clippy`
     - `Swatinem/rust-cache@v2` covering root, `crates/openuu-nsh-ext`, and `reference/nsh`
     - Cache SwiftPM `.build` (`bridges/macos-host/.build`, `apps/macos/.build`) keyed on `Package.swift` / `Package.resolved`
     - `npm ci --prefix ui`
     - `bash scripts/verify-e2e.sh --profile ci-macos`
     - Archive `build/macos/openuu.app` and upload with `actions/upload-artifact@v4` (`openuu-macos-app`).
  5. `ios-app` (`needs: [rust-core, ui-and-nsh-ext]`, `runs-on: macos-15`, `timeout-minutes: 45`):
     - `actions/checkout@v4` with `submodules: true`
     - `actions/setup-node@v4` (`node-version: "22"`, `cache: npm`, `cache-dependency-path: ui/package-lock.json`)
     - `dtolnay/rust-toolchain@stable` with `targets: aarch64-apple-ios, aarch64-apple-ios-sim`
     - `Swatinem/rust-cache@v2` covering `reference/nsh`
     - Cache `apps/ios/Frameworks/WebRTC.xcframework` keyed by SHA256 (`dd26ba28fb9c8dbc82f4be3085e8d112a4e2a4e654e1786a9977a748c24c4912`)
     - `npm ci --prefix ui`
     - `bash scripts/verify-e2e.sh --profile ci-ios` (executes `swift test`, `build-ios-deps.sh`, and `OPENUU_IOS_CODESIGNING=NO bash apps/ios/scripts/verify-ios-build.sh --xcode`)
     - Upload unsigned build/verification outputs via `actions/upload-artifact@v4`.
  6. `android-app` (`needs: [rust-core, ui-and-nsh-ext]`, `runs-on: ubuntu-24.04`, `timeout-minutes: 45`):
     - `actions/checkout@v4` with `submodules: true`
     - `sudo apt-get update && sudo apt-get install -y clang libclang-dev`
     - `actions/setup-java@v4` (`distribution: temurin`, `java-version: "17"`)
     - Ensure Android SDK components (`platforms;android-35`, `build-tools;35.0.0`, `ndk;27.2.12479018`) via `sdkmanager`, exporting `ANDROID_NDK_HOME`
     - `actions/setup-node@v4` (`node-version: "22"`, `cache: npm`, `cache-dependency-path: ui/package-lock.json`)
     - `dtolnay/rust-toolchain@stable` with `targets: aarch64-linux-android, armv7-linux-androideabi, x86_64-linux-android`
     - `Swatinem/rust-cache@v2` covering `reference/nsh`
     - `gradle/actions/setup-gradle@v4` with `gradle-version: "8.10.2"`
     - `npm ci --prefix ui`
     - `bash scripts/verify-e2e.sh --profile ci-android`
     - Upload `apps/android/app/build/outputs/apk/debug/app-debug.apk` and `apps/android/app/build/test-results/` via `actions/upload-artifact@v4`.
  7. `ci-gate` (`needs: [rust-core, ui-and-nsh-ext, signal-container, macos-app, ios-app, android-app]`, `if: always()`, `runs-on: ubuntu-24.04`):
     - Inspects each upstream job `result` (`success` required; `failure`/`cancelled`/`skipped` fails `ci-gate`) and writes overall summary to `$GITHUB_STEP_SUMMARY`.

#### Workflow 2: `.github/workflows/release-signal.yml`
- **Triggers:**
  - `push` to `main` on path changes (`Cargo.toml`, `Cargo.lock`, `crates/openuu-core/**`, `crates/openuu-server/**`, `deploy/coturn/Dockerfile.signal*`, `.github/workflows/release-signal.yml`)
  - `push` tags `v*`
  - `workflow_dispatch`
- **Permissions:** `contents: read`, `packages: write`.
- **Job `publish-signal`** (`ubuntu-24.04`):
  - Login to `ghcr.io` using `${{ github.actor }}` / `${{ secrets.GITHUB_TOKEN }}`.
  - Extract metadata tags (`sha-<short>`, `latest` on `main`, semver tag on `v*`).
  - Build `deploy/coturn/Dockerfile.signal` (`platforms: linux/amd64`), verify `/healthz` against built image before pushing, then push to `ghcr.io/${{ github.repository_owner }}/openuu-server`.
  - *Builder/deployment note:* If the GitHub repository is private, GHCR inherits private package visibility by default; Kubernetes/Sealos pulls will either need an `imagePullSecret` or switching the GHCR package visibility / deploying via Sealos Dockerfile build.

### 5.4 Workstream 4: Rust Formatting & Clippy Cleanup (User-Confirmed Scope)
1. Format the root Rust workspace (`cargo fmt --manifest-path Cargo.toml --all`) and all Rust files in `crates/openuu-nsh-ext/` using `rustfmt --edition 2024` on explicit file paths (never invoking `cargo fmt` inside `crates/openuu-nsh-ext` so `reference/nsh` submodule remains untouched).
2. Fix all existing `clippy --all-targets -- -D warnings` diagnostics across:
   - Root workspace (`crates/openuu-core`, `crates/openuu-server`, `crates/openuu-hostd`, including `session.rs:239` collapsible `if` and `virtual_display.rs:44` `.div_ceil(2)` plus any downstream diagnostics exposed once `openuu-core` passes);
   - `crates/openuu-nsh-ext` (both Linux and macOS targets, including `client.rs:786-795` `.values()` / collapsible `if` diagnostics and `mac_ffi.rs` / `video_view.rs`).
3. Keep all fixes purely mechanical/idiomatic with **zero runtime behavior changes** and **zero `#[allow(clippy::...)]` suppressions** masking real lints, re-verifying full `cargo test --locked --workspace` and `crates/openuu-nsh-ext` tests afterwards.

## 6. Design Calls & Builder Boundaries

Explicit design calls made here (highlighted for user review):
1. **Vendor `ui/theme.json` + drop `reference/nsh-coss` submodule** instead of requiring PAT secrets in Actions.
2. **Gate `macos-app`, `ios-app`, `android-app` on `[rust-core, ui-and-nsh-ext]`** inside `ci.yml` so fast Linux failures abort before macOS runners spin up.
3. **Pin Gradle `8.10.2` via `gradle/actions/setup-gradle@v4`** in CI (and support `./gradlew` or `gradle` discovery locally) to match AGP `8.7.2` + JDK 17 deterministically without committing unverified binary `gradle-wrapper.jar` files from a JDK-free host.
4. **Default `build-android-deps.sh` to `--no-dev`** so CI does not compile unused `nsh-dev.aar` across 3 ABIs, while keeping `--with-dev` available; and execute `android-deps` before `./gradlew testDebugUnitTest assembleDebug` in `L2` because `MainActivity.kt` imports `com.longbridge.nsh.*`.
5. **Do not add a root `rust-toolchain.toml`**, relying on `Cargo.toml` (`rust-version = "1.97"`) locally and per-job `dtolnay/rust-toolchain@stable` target lists in CI (avoiding forcing 7 mobile targets onto Linux jobs).
6. **Use a pure Python 3 stdlib RFC 6455 WebSocket client (`scripts/lib/ws_register_probe.py`)** in `signal-live-smoke` so the compiled `openuu-server` binary is tested end-to-end on Linux and macOS without fake `hostd` bridge stubs, external binaries, or `Cargo.lock` edits.
7. **Run `scripts/tests/verify_runner_test.sh` inside the fast `rust-core` CI job** (~2s, no extra runner) so orchestrator gate ordering and failure traps are continuously enforced.
8. **Scope `verify-ios-build.sh --xcode` with default `OPENUU_IOS_CODESIGNING=NO`** as the single authoritative unsigned Xcode build entrypoint called by `ci-ios`.
9. **Build `linux/amd64` only by default in `release-signal.yml`** (fast native Rust build vs slow QEMU `arm64` emulation; multi-arch can be added later with native `ubuntu-24.04-arm` runners if needed).
10. **Defer Sealos Hangzhou deployment** until this CI/CD & test pipeline lands and user completes Sealos Hangzhou login.

Left to the builder / implementation plan:
- Exact GitHub Actions third-party action commit-SHA or major-tag pinning convention (`@v4` vs SHA) and cache key refinements.
- Exact split between `scripts/verify-e2e.sh` and `scripts/lib/verify_common.sh` helper functions.
- Exact NDK minor patch version preinstalled vs explicitly fetched on `ubuntu-24.04` (verified cleanly against `sdkmanager --list_installed` during implementation or pinned `ndk;27.2.12479018`).
