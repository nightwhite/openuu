# RSDesk GitHub Actions CI/CD & Progressive Testing Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Eliminate RSDesk's private submodule CI blocker, resolve existing Rust fmt/clippy lints, harden platform packaging scripts, refactor `scripts/verify-e2e.sh` into a staged `L0 -> L1 -> L2 -> L3` fail-fast runner, and add full GitHub Actions CI + `rsdesk-signal` GHCR delivery workflows.

**Architecture:** First bring existing Rust crates into clean `rustfmt` and `clippy -D warnings` compliance and vendor `ui/theme.json` so all `actions/checkout` jobs need only `GITHUB_TOKEN`. Next harden Android/iOS/macOS dependency scripts, extract a testable shell/Python verification library (`scripts/lib/verify_common.sh`, `scripts/lib/ws_register_probe.py`) verified by TDD, rebuild `scripts/verify-e2e.sh` around explicit `--profile` gate matrices, and wire `.github/workflows/{ci,release-signal}.yml` to run fast Ubuntu gates before macOS/iOS/Android jobs.

**Tech Stack:** Rust (`rust-version = "1.97"`, edition `2024`), Bash, Python 3 stdlib (`socket`/`hashlib`/`struct`), SwiftPM & `xcodebuild`, Android Gradle (`8.10.2`, AGP `8.7.2`, JDK `17`), Docker Buildx, GitHub Actions.

**Spec:** [docs/superpowers/specs/2026-12-04-actions-ci-and-test-progression-design.md](docs/superpowers/specs/2026-12-04-actions-ci-and-test-progression-design.md)

## Global Constraints

- **Zero silent fallbacks or skips:** Never fall back to software encoding, never spoof or bypass TCC `check_permissions`, and never exit `0` with `SKIPPED` when a requested target/profile lacks prerequisites.
- **No `#[allow(clippy::...)]` suppressions:** Resolve existing clippy diagnostics cleanly with zero runtime behavior changes.
- **Keep `reference/nsh` submodule untouched:** Never run `cargo fmt` inside `crates/rsdesk-nsh-ext` (it traverses into `reference/nsh`); pass explicit paths to `rustfmt --edition 2024`.
- **Self-contained checkout:** `ui/` must reference `./theme.json` and `./node_modules/lucide/dist/esm/lucide.mjs` only; `.gitmodules` must contain only `reference/nsh`.
- **Pinned Rust & Gradle baselines:** Pass `--locked` to all `cargo build`/`cargo test`/`cargo clippy`/`cargo run` calls; pin `gradle/actions/setup-gradle@v4` to `gradle-version: "8.10.2"` (since local host has no JDK/Gradle to generate `gradle-wrapper.jar`).
- **Two-phase CI cost guard:** `macos-app`, `ios-app`, and `android-app` jobs in `ci.yml` must `needs: [rust-core, ui-and-nsh-ext]`.

## Review Focus

1. **Immediate child death in `wait_for_condition_or_die`:** If a daemon (`rsdesk-signal` or `rsdesk-hostd`) crashes immediately on startup, polling must abort on the first dead-PID check (<0.5s) and print the daemon log instead of waiting out the full timeout — pinned in Task 4 (`verify_runner_test.sh`).
2. **RFC 6455 framing & clean teardown in `ws_register_probe.py`:** Must send valid masked client WebSocket frames (`FIN|0x1`, `MASK=1`), decode arbitrary-length server frames (including >125 byte JSON payloads), hold registration alive via `--ready-file`, and exit cleanly on `SIGTERM` — pinned in Task 4 (`verify_runner_test.sh`).
3. **Android missing-SDK failure & `--no-dev` idempotency (`build-android-deps.sh`):** Calling `build-android-deps.sh` without `ANDROID_HOME`/`ANDROID_SDK_ROOT` must exit non-zero unless `--ui-only` is passed, and passing `--no-dev` must stay idempotent with the new default — pinned in Task 3.
4. **Missing `ui/node_modules/lucide` preflight:** Clean checkouts without `npm ci --prefix ui` must fail immediately at preflight with actionable `npm ci --prefix ui` instructions across `verify-e2e.sh` and platform packaging scripts — pinned in Task 3 & Task 4.
5. **Submodule isolation during `crates/rsdesk-nsh-ext` formatting checks:** `ext-lint` must pass `rustfmt --edition 2024 --check` on explicit `crates/rsdesk-nsh-ext/` source paths so `git -C reference/nsh status --porcelain` stays completely clean — pinned in Task 1 & Task 5.

---

### Task 1: Format & Fix Clippy Diagnostics Across Workspace & `rsdesk-nsh-ext`

**Files:**
- Modify: `crates/rsdesk-core/src/{auth.rs,ledger.rs,protocol.rs,session.rs,virtual_display.rs}`
- Modify: `crates/rsdesk-signal/src/{lib.rs,main.rs}` and `crates/rsdesk-signal/tests/signal_flow.rs`
- Modify: `crates/rsdesk-hostd/src/{bridge_ipc.rs,lib.rs,webrtc_peer.rs}` and `crates/rsdesk-hostd/tests/daemon_lifecycle.rs`
- Modify: `crates/rsdesk-nsh-ext/{build.rs,src/{client.rs,host_ipc.rs,lib.rs,mac_ffi.rs,video_view.rs},tests/exports.rs,examples/loopback_smoke.rs}`

**Interfaces:**
- Consumes: Existing `Cargo.lock` & `crates/rsdesk-nsh-ext/Cargo.lock` (do not modify lockfiles).
- Produces: Clean `cargo fmt --check`, explicit `rustfmt --edition 2024 --check`, and `cargo clippy --locked --all-targets -- -D warnings` gates on both workspaces.

- [ ] **Step 1: Verify current lint failures (RED)**

Run:
```bash
cargo fmt --manifest-path Cargo.toml --all -- --check
cargo clippy --manifest-path Cargo.toml --locked --workspace --all-targets -- -D warnings
```
Expected: FAIL with formatting diffs and `collapsible_if` / `manual_div_ceil` in `rsdesk-core`.

- [ ] **Step 2: Apply formatting cleanly without touching `reference/nsh`**

Run:
```bash
cargo fmt --manifest-path Cargo.toml --all
rustfmt --edition 2024 crates/rsdesk-nsh-ext/build.rs crates/rsdesk-nsh-ext/src/*.rs crates/rsdesk-nsh-ext/tests/*.rs crates/rsdesk-nsh-ext/examples/*.rs
```

- [ ] **Step 3: Fix all clippy diagnostics across `rsdesk-core`, `rsdesk-signal`, `rsdesk-hostd`, and `rsdesk-nsh-ext`**

Apply strictly mechanical/idiomatic fixes with zero behavior changes and zero `#[allow]`:
- `crates/rsdesk-core/src/session.rs:239`: collapse `if let SessionState::GracePeriod { ... } = self.state && now_ms >= expires_at_ms`.
- `crates/rsdesk-core/src/virtual_display.rs:44`: replace `(w + 1) / 2` with `w.div_ceil(2)`.
- `crates/rsdesk-signal/src/lib.rs:255`: collapse nested `if let Some(existing)` + `if !existing.tx...`.
- `crates/rsdesk-hostd/src/bridge_ipc.rs`: collapse lines `137`, `147`; replace `.unwrap_or_else(|| json!(false))` at lines `337`, `362`, `391`, `403`, `413` with `.unwrap_or(Value::Bool(false))` (avoids `unnecessary_lazy_evaluations` for constant constructor).
- `crates/rsdesk-hostd/src/webrtc_peer.rs`: introduce private `struct OfferContext { daemon, media_rx, host_id, device_id, out_tx, peer_alive, audio_enabled, telemetry }` so `accept_webrtc_offer(offer_sdp: String, ice_servers: Vec<RTCIceServer>, ctx: OfferContext)` takes 3 arguments; iterate `for report in stats.reports.values()` at line `256`; collapse nested `if`/`if let` blocks at lines `234`, `257`, `261`, `266`, `482`, `528`, `635`, `709`, `714`, `720`.
- `crates/rsdesk-hostd/tests/daemon_lifecycle.rs`: replace `assert_eq!(..., false)` with `assert!(!...)` at lines `316-317`; collapse nested `if` at line `619`.
- `crates/rsdesk-nsh-ext/src/client.rs`: collapse nested `if` blocks at lines `151`, `565-566`, `787`, `791`; iterate `for report in stats.reports.values()` at line `786`.
- Re-run clippy after fixing `rsdesk-core` to catch and fix any remaining target-gated warnings if present, then re-run `cargo fmt` / `rustfmt --edition 2024`.

- [ ] **Step 4: Run all lint and unit test gates (GREEN)**

Run:
```bash
cargo fmt --manifest-path Cargo.toml --all -- --check
rustfmt --edition 2024 --check crates/rsdesk-nsh-ext/build.rs crates/rsdesk-nsh-ext/src/*.rs crates/rsdesk-nsh-ext/tests/*.rs crates/rsdesk-nsh-ext/examples/*.rs
cargo clippy --manifest-path Cargo.toml --locked --workspace --all-targets -- -D warnings
cargo clippy --manifest-path crates/rsdesk-nsh-ext/Cargo.toml --locked --all-targets -- -D warnings
cargo test --manifest-path Cargo.toml --locked --workspace
cargo test --manifest-path crates/rsdesk-nsh-ext/Cargo.toml --locked
test -z "$(git -C reference/nsh status --porcelain)"
```
Expected: All commands exit `0` with zero warnings and clean `reference/nsh`.

- [ ] **Step 5: Commit**

```bash
git add Cargo.toml crates/
git commit -m "chore: format Rust crates and resolve clippy warnings"
```

---

### Task 2: Vendor `ui/theme.json` and Remove Private `reference/nsh-coss` Submodule

**Files:**
- Create: `ui/theme.json`
- Modify: `ui/nsh.json`
- Modify: `.gitmodules`
- Delete: `reference/nsh-coss` (submodule deinit + `git rm`)

**Interfaces:**
- Consumes: `reference/nsh-coss/packages/theme/theme.json`
- Produces: Self-contained `ui/theme.json` and `ui/nsh.json` requiring no private submodule access during `actions/checkout` (`submodules: true` clones only `reference/nsh`).

- [ ] **Step 1: Verify `ui/theme.json` is absent and `.gitmodules` still references `nsh-coss` (RED)**

Run:
```bash
test ! -f ui/theme.json && grep -q "nsh-coss" .gitmodules ui/nsh.json
```
Expected: Exit `0` (confirming pre-change state).

- [ ] **Step 2: Vendor `theme.json`, update `ui/nsh.json`, and remove `reference/nsh-coss` submodule**

1. Copy `reference/nsh-coss/packages/theme/theme.json` verbatim to `ui/theme.json`.
2. Edit `ui/nsh.json` so `"theme"` is `"./theme.json"` and `resolve.alias` contains only `"lucide": "./node_modules/lucide/dist/esm/lucide.mjs"` (preserving `"name"`, `"id"`, `"version"`, `"appearance"`, `"rust"`, `"capabilities"`).
3. Remove the private submodule cleanly:
```bash
git submodule deinit -f reference/nsh-coss
git rm -f reference/nsh-coss
rm -rf .git/modules/reference/nsh-coss
```
4. Confirm `.gitmodules` contains only `[submodule "reference/nsh"]`.

- [ ] **Step 3: Verify `nsh check ui` and `nsh test ui` pass with zero `nsh-coss` references (GREEN)**

Run:
```bash
test ! -e reference/nsh-coss
! grep -rn "nsh-coss" .gitmodules ui/ crates/ apps/ bridges/
./reference/nsh/target/debug/nsh check ui
./reference/nsh/target/debug/nsh test ui
```
*(Build `./reference/nsh/target/debug/nsh` with `cargo build --manifest-path reference/nsh/Cargo.toml --locked -p nsh-cli` first if absent.)*
Expected: All `nsh check ui` and `nsh test ui` assertions pass; `grep` finds zero matches.

- [ ] **Step 4: Commit**

```bash
git add .gitmodules ui/theme.json ui/nsh.json
git commit -m "chore: vendor UI theme and drop private nsh-coss submodule"
```

---

### Task 3: Harden Platform Build Helper Scripts (`macOS`, `iOS`, `Android`)

**Files:**
- Modify: `apps/macos/scripts/package-macos.sh`
- Modify: `apps/android/scripts/build-android-deps.sh`
- Modify: `apps/ios/scripts/build-ios-deps.sh`
- Modify: `apps/ios/scripts/verify-ios-build.sh`
- Create: `scripts/tests/build_scripts_test.sh`

**Interfaces:**
- Consumes: `ui/node_modules/lucide/dist/esm/lucide.mjs`, `Cargo.lock`, `reference/nsh/Cargo.lock`
- Produces:
  - `apps/android/scripts/build-android-deps.sh [--no-dev|--with-dev] [--ui-only]`
  - `apps/ios/scripts/verify-ios-build.sh [--xcode]` (reads `RSDESK_IOS_XCODEBUILD=0|1`, `RSDESK_IOS_CODESIGNING=NO|YES` default `NO`)
  - `apps/macos/scripts/package-macos.sh` (fails fast on missing `lucide` or missing bundle artifacts; uses `--locked`)

- [ ] **Step 1: Write failing script contract tests in `scripts/tests/build_scripts_test.sh` (RED)**

Write `scripts/tests/build_scripts_test.sh` asserting:
1. All modified scripts (`package-macos.sh`, `build-android-deps.sh`, `build-ios-deps.sh`) pass `--locked` to every `cargo build` / `cargo run` call and explicitly check `ui/node_modules/lucide/dist/esm/lucide.mjs`.
2. Running `env -u ANDROID_HOME -u ANDROID_SDK_ROOT bash apps/android/scripts/build-android-deps.sh` fails non-zero with `"ANDROID_HOME"` in stderr (unless `--ui-only` is passed), and `--no-dev` is accepted idempotently alongside `--with-dev`.
3. Passing an unknown flag to `build-android-deps.sh` or `verify-ios-build.sh` exits non-zero.
4. `verify-ios-build.sh` supports `--xcode` and `RSDESK_IOS_CODESIGNING=NO` (`CODE_SIGNING_ALLOWED=NO CODE_SIGNING_REQUIRED=NO CODE_SIGN_IDENTITY=""`) without silently skipping when `--xcode` is passed.

Run: `bash scripts/tests/build_scripts_test.sh`
Expected: FAIL (current scripts lack `--locked`, `--ui-only`, `--xcode`, and silently skip `nsh.aar`).

- [ ] **Step 2: Harden the four build scripts**

- **`apps/macos/scripts/package-macos.sh`:**
  - Verify `[[ -f "$ROOT_DIR/ui/node_modules/lucide/dist/esm/lucide.mjs" ]]` up front; exit 1 with `Run 'npm ci --prefix ui' first` if absent.
  - Add `--locked` to `cargo build --manifest-path "$ROOT_DIR/reference/nsh/Cargo.toml" --locked -p nsh-cli` and both `rsdesk-hostd` `cargo build` lines.
  - Assert `RSDesk`, `rsdesk-hostd`, `rsdesk-bridge-host`, `rsdesk-helper` are executable and `dev.rsdesk.hostd.plist.template` exists before signing.
- **`apps/android/scripts/build-android-deps.sh`:**
  - Parse `--no-dev` (default behavior, accepted idempotently), `--with-dev`, `--ui-only`, rejecting unknown flags exit 2.
  - Check `ui/node_modules/lucide/dist/esm/lucide.mjs` up front.
  - If `--ui-only` is NOT set, verify `[[ -n "${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}" ]]` **before** building `nsh-cli` or bundling UI (failing immediately with exit `1` to stderr if unset).
  - Pass `--locked` to `reference/nsh` Cargo invocations (`nsh-cli` and `xtask -- android-embed`), passing `--no-dev` unless `--with-dev` was set, and assert `apps/android/app/libs/nsh.aar` exists after build.
- **`apps/ios/scripts/build-ios-deps.sh`:**
  - Check `ui/node_modules/lucide/dist/esm/lucide.mjs` up front; pass `--locked` to `cargo run` (`xtask ios-embed`) and `cargo build` (`nsh-cli`).
- **`apps/ios/scripts/verify-ios-build.sh`:**
  - Parse `--xcode` (or `RSDESK_IOS_XCODEBUILD=1`), rejecting unknown flags exit 2.
  - Keep plain invocation running `swift test` + `xcrun --sdk iphoneos swiftc` check only.
  - When `--xcode` / `RSDESK_IOS_XCODEBUILD=1` is enabled, read `RSDESK_IOS_CODESIGNING="${RSDESK_IOS_CODESIGNING:-NO}"`; for `NO`, run `xcodebuild -project "$IOS_DIR/RSDesk.xcodeproj" -scheme RSDesk -sdk iphoneos -destination 'generic/platform=iOS' -configuration Debug CODE_SIGNING_ALLOWED=NO CODE_SIGNING_REQUIRED=NO CODE_SIGN_IDENTITY="" build`; for `YES`, run `CODE_SIGNING_ALLOWED=YES`; for any other value, fail exit 2. Never print `SKIPPED`.

- [ ] **Step 3: Re-run `scripts/tests/build_scripts_test.sh` and `package-macos.sh` (GREEN)**

Run:
```bash
bash scripts/tests/build_scripts_test.sh
bash apps/macos/scripts/package-macos.sh
```
Expected: Both exit `0`.

- [ ] **Step 4: Commit**

```bash
git add apps/macos/scripts/package-macos.sh apps/android/scripts/build-android-deps.sh apps/ios/scripts/build-ios-deps.sh apps/ios/scripts/verify-ios-build.sh scripts/tests/build_scripts_test.sh
git commit -m "chore: harden macOS/iOS/Android build scripts with locked cargo and explicit errors"
```

---

### Task 4: Verification Orchestrator Helpers, Python WebSocket Probe & Runner TDD Tests

**Files:**
- Create: `scripts/lib/verify_common.sh`
- Create: `scripts/lib/ws_register_probe.py`
- Create: `scripts/tests/verify_runner_test.sh`

**Interfaces:**
- Produces in `scripts/lib/verify_common.sh`:
  - `resolve_profile_steps <profile> <stage> <with_ios> <with_android> <with_coturn> <with_docker>` -> emits ordered `GATE:STEP` lines (`L0:...`, `L1:...`, `L2:...`, `L3:...`) or exits non-zero on unknown input.
  - `require_ui_deps <root_dir>` -> fails non-zero if `ui/node_modules/lucide/dist/esm/lucide.mjs` is missing.
  - `start_supervised_bg <pid_var> <log_file> <cmd...>`
  - `wait_for_condition_or_die <pid> <name> <log_file> <max_iters> <interval_s> <check_fn_or_cmd>` -> polls up to `max_iters`, aborts immediately if `! kill -0 "$pid"` dumping `<log_file>`, and dumps `<log_file>` on timeout.
  - `stop_bg_clean <pid>` -> sends `SIGTERM`, waits cleanly up to 2s without `Killed: 9` spam, escalates only if stubborn.
  - `record_stage_result <gate> <step> <status> <duration_s>` & `emit_summary_markdown <summary_file>`
- Produces in `scripts/lib/ws_register_probe.py`:
  - CLI: `python3 scripts/lib/ws_register_probe.py --url ws://127.0.0.1:<port>/ws --host-id <id> --host-name <name> --pubkey-b64 <b64> --ready-file <path>`
  - Connects via pure Python 3 stdlib (`socket`, `hashlib`, `base64`, `os`, `struct`, `json`, `signal`), verifies HTTP 101 `Sec-WebSocket-Accept`, sends masked `RegisterHost` text frame, parses variable-length server response frames asserting `register_host` echo, writes `--ready-file`, and holds WS open until `SIGTERM`/`SIGINT`.

- [ ] **Step 1: Write failing tests in `scripts/tests/verify_runner_test.sh` (RED)**

Cover all Review Focus requirements:
1. `resolve_profile_steps` returns strict `L0 -> L1 -> L2 -> L3` order for every profile (`ci-linux`, `ci-linux-core`, `ci-ui`, `ci-macos`, `ci-ios`, `ci-android`, `local-mac`) and excludes `hardware-encode-selftest`/`permissions-strict-true`/`real-loopback-smoke` from all `ci-*` profiles.
2. `resolve_profile_steps` rejects unknown profile or unknown stage with non-zero exit.
3. `require_ui_deps` exits non-zero with `"npm ci --prefix ui"` message on a temp dir lacking `ui/node_modules/lucide/dist/esm/lucide.mjs`.
4. `wait_for_condition_or_die` exits non-zero in under `1.0s` (on a 5s budget) and outputs log contents when given a subprocess that writes `"boom fatal"` and exits `1` immediately.
5. `stop_bg_clean` stops a `sleep 30` child cleanly with zero `"Killed: 9"` string in stdout/stderr.
6. End-to-end `ws_register_probe.py` test against an ephemeral local Python RFC 6455 test server sending a >200-byte JSON echo frame: verifies `--ready-file` appears only after `RegisterHost` ack, verifies clean WebSocket handshake & masked decoding on server, and verifies `SIGTERM` stops the probe with exit `0`.

Run: `bash scripts/tests/verify_runner_test.sh`
Expected: FAIL (`scripts/lib/verify_common.sh` and `scripts/lib/ws_register_probe.py` do not exist yet).

- [ ] **Step 2: Implement `scripts/lib/verify_common.sh` and `scripts/lib/ws_register_probe.py`**

Implement clean, modular functions matching exact interfaces above:
- Keep `verify_common.sh` Bash 3.2+ compatible (macOS default `/bin/bash` is 3.2 — no associative arrays `declare -A`, use simple indexed arrays and `case` statements!).
- In `ws_register_probe.py`, handle 7-bit, 16-bit (`126`), and 64-bit (`127`) WebSocket payload lengths and WebSocket Ping (`0x9` -> reply masked Pong `0xA`) cleanly.

- [ ] **Step 3: Run `scripts/tests/verify_runner_test.sh` (GREEN)**

Run: `bash scripts/tests/verify_runner_test.sh`
Expected: All 6 test cases PASS in < 3 seconds.

- [ ] **Step 4: Commit**

```bash
git add scripts/lib/verify_common.sh scripts/lib/ws_register_probe.py scripts/tests/verify_runner_test.sh
git commit -m "feat: add supervised verification helper library and RFC 6455 probe"
```

---

### Task 5: Refactor `scripts/verify-e2e.sh` into Progressive Staged Gate Runner

**Files:**
- Modify: `scripts/verify-e2e.sh`
- Modify: `scripts/tests/verify_runner_test.sh` (add `--plan` & CLI integration tests for `scripts/verify-e2e.sh`)

**Interfaces:**
- Consumes: `scripts/lib/verify_common.sh`, `scripts/lib/ws_register_probe.py`, `apps/macos/scripts/package-macos.sh`, `apps/ios/scripts/{build-ios-deps.sh,verify-ios-build.sh}`, `apps/android/scripts/build-android-deps.sh`
- Produces CLI contract:
  `bash scripts/verify-e2e.sh [--profile <ci-linux|ci-linux-core|ci-ui|ci-macos|ci-ios|ci-android|local-mac>] [--stage <L0|L1|L2|L3|all>] [--with-ios] [--with-android] [--with-coturn] [--with-docker] [--plan]`

- [ ] **Step 1: Add failing `verify-e2e.sh --plan` tests to `scripts/tests/verify_runner_test.sh` (RED)**

Append tests asserting:
1. `bash scripts/verify-e2e.sh --profile ci-linux-core --plan` prints `L0:rust-lint`, `L0:rust-unit`, `L1:signal-live-smoke` in order.
2. `bash scripts/verify-e2e.sh --profile ci-ui --plan` prints `L0:preflight-ui`, `L0:ext-lint`, `L0:ext-unit`, `L0:ui-verify`.
3. `bash scripts/verify-e2e.sh --profile ci-macos --plan` prints `L0:* -> L1:bridge-ipc-contract -> L2:package-macos` and prints `NOT IN PROFILE` for `L3` hardware checks.
4. `bash scripts/verify-e2e.sh --profile ci-android --plan` puts `L0:preflight-android` before `L2:android-build`.
5. `bash scripts/verify-e2e.sh --profile local-mac --stage L0 --plan` stops at `L0` without planning `L1..L3`.
6. Unknown flags exit non-zero.

Run: `bash scripts/tests/verify_runner_test.sh`
Expected: FAIL (`scripts/verify-e2e.sh` does not yet support `--profile` / `--plan`).

- [ ] **Step 2: Refactor `scripts/verify-e2e.sh`**

Source `scripts/lib/verify_common.sh` and implement each discrete step function:
- **Preflight & `L0`:** `preflight_ui` (`require_ui_deps`), `preflight_android` (assert `ANDROID_HOME`/`ANDROID_SDK_ROOT`, `ui/node_modules/lucide`, and executable `apps/android/gradlew` or `gradle` on `PATH`), `rust-lint` (`cargo fmt --check` + `cargo clippy --locked --workspace --all-targets -- -D warnings`), `ext-lint` (`rustfmt --edition 2024 --check` on explicit `crates/rsdesk-nsh-ext` files + `cargo clippy --manifest-path crates/rsdesk-nsh-ext/Cargo.toml --locked --all-targets -- -D warnings`), `rust-unit`, `ext-unit`, `ui-verify` (builds `nsh-cli --locked` if absent, runs `nsh check ui` & `nsh test ui`), `swift-macos-unit`, `swift-ios-unit`.
- **`L1`:**
  - `signal-live-smoke`: builds `rsdesk-signal --locked`, starts with `start_supervised_bg`, polls `/healthz` with `wait_for_condition_or_die`, checks `/v1/ice-config` 403 without `host_id`, runs `ws_register_probe.py` against `/ws`, verifies `/v1/hosts` & `/v1/ice-config?user=smoke&host_id=smoke-mac`, stops cleanly with `stop_bg_clean`.
  - `bridge-ipc-contract`: builds `rsdesk-bridge-host`, executes `--check-permissions`, validates JSON contains boolean keys `screenRecording`, `accessibility`, `screenLocked` (does not require `true`).
  - `signal-docker-smoke` (when `--with-docker`): builds `deploy/coturn/Dockerfile.signal`, starts ephemeral container, probes `/healthz`, cleans up container on `EXIT`.
- **`L2`:** `package-macos`, `ios-build` (`build-ios-deps.sh` + `RSDESK_IOS_CODESIGNING=NO bash apps/ios/scripts/verify-ios-build.sh --xcode`), `android-build` (`build-android-deps.sh --no-dev` + assert `nsh.aar` & `assets/nsh` + `(cd apps/android && "$GRADLE_BIN" --no-daemon testDebugUnitTest assembleDebug)` + assert `app-debug.apk`).
- **`L3` (`local-mac` + `--with-coturn`):** `hardware-encode-selftest`, `permissions-strict-true` (requires all `screenRecording == true`, `accessibility == true`, `screenLocked == false`), `real-loopback-smoke` (supervised `rsdesk-signal` + `rsdesk-hostd` + `loopback_smoke`), `sigkill-ledger-recovery` (intentional `kill -9` + restart + `"recovered"` log check), `coturn-live-probe` (fails if neither `turnserver` nor running Docker daemon exists).
- **Traps & Summary:** `ERR` trap dumps all active smoke logs; `EXIT` trap cleans temp dir and stops background PIDs cleanly via `stop_bg_clean` (zero `Killed: 9`); prints final Markdown stage table and appends to `$GITHUB_STEP_SUMMARY` if set.

- [ ] **Step 3: Run self-tests and real local verification profiles (GREEN)**

Run:
```bash
bash scripts/tests/verify_runner_test.sh
bash scripts/verify-e2e.sh --profile ci-linux-core
bash scripts/verify-e2e.sh --profile ci-ui
bash scripts/verify-e2e.sh --profile ci-macos
```
*(If local TCC permissions & VideoToolbox are granted on this Mac, also run `bash scripts/verify-e2e.sh --profile local-mac` and report exact outcome; if TCC isn't granted in headless terminal, report `local-mac` exact failure output honestly without bypassing it.)*
Expected: `verify_runner_test.sh`, `ci-linux-core`, `ci-ui`, and `ci-macos` all exit `0` cleanly with stage summary table and clean `git -C reference/nsh status --porcelain`.

- [ ] **Step 4: Commit**

```bash
git add scripts/verify-e2e.sh scripts/tests/verify_runner_test.sh
git commit -m "refactor: implement staged L0-L3 progressive verification runner"
```

---

### Task 6: Add GitHub Actions CI & `rsdesk-signal` GHCR Release Workflows

**Files:**
- Create: `.github/workflows/ci.yml`
- Create: `.github/workflows/release-signal.yml`
- Create: `scripts/tests/check_workflows.py`

**Interfaces:**
- Consumes: `scripts/tests/verify_runner_test.sh`, `scripts/verify-e2e.sh`, `deploy/coturn/Dockerfile.signal`, `ui/package-lock.json`, `Cargo.lock`, `crates/rsdesk-nsh-ext/Cargo.lock`, `reference/nsh/Cargo.lock`
- Produces:
  - `.github/workflows/ci.yml`: Phase A (`rust-core`, `ui-and-nsh-ext`, `signal-container`) -> Phase B (`macos-app`, `ios-app`, `android-app` with `needs: [rust-core, ui-and-nsh-ext]`) -> Phase C (`ci-gate` `if: always()`)
  - `.github/workflows/release-signal.yml`: builds & `/healthz`-verifies `linux/amd64` `rsdesk-signal` container and pushes to `ghcr.io/${{ github.repository_owner }}/rsdesk-signal`

- [ ] **Step 1: Write failing workflow contract test in `scripts/tests/check_workflows.py` (RED)**

Write `scripts/tests/check_workflows.py` (parsing YAML to JSON via stdlib `ruby -ryaml -rjson -e 'puts JSON.generate(YAML.safe_load_file(ARGV[0]))'` so no third-party `PyYAML` package is required) asserting:
1. Both `.github/workflows/ci.yml` and `.github/workflows/release-signal.yml` parse as valid YAML.
2. `ci.yml` defines `permissions: contents: read`, concurrency cancellation, Phase A jobs (`rust-core`, `ui-and-nsh-ext`, `signal-container`), Phase B jobs (`macos-app`, `ios-app`, `android-app`) each declaring `needs: [rust-core, ui-and-nsh-ext]`, and `ci-gate` depending on all 6 jobs with `if: always()`.
3. Every `--profile <name>` passed in `ci.yml` is accepted by `bash scripts/verify-e2e.sh --profile <name> --plan`.
4. `rust-core` runs `scripts/tests/verify_runner_test.sh`; `ui-and-nsh-ext` and `macos-app` include `rustfmt` & `clippy` toolchain components; `android-app` pins `gradle/actions/setup-gradle@v4` `gradle-version: "8.10.2"` and `java-version: "17"`; `ios-app` caches `WebRTC.xcframework` by SHA256 `dd26ba28fb9c8dbc82f4be3085e8d112a4e2a4e654e1786a9977a748c24c4912`.
5. `release-signal.yml` grants `packages: write` and verifies `/healthz` before pushing to `ghcr.io/${{ github.repository_owner }}/rsdesk-signal`.

Run: `python3 scripts/tests/check_workflows.py`
Expected: FAIL (`.github/workflows/ci.yml` does not exist yet).

- [ ] **Step 2: Create `.github/workflows/ci.yml` and `.github/workflows/release-signal.yml`**

Author both workflow YAML files exactly matching Spec Section 5.3 (with `actions/checkout@v4`, `dtolnay/rust-toolchain@stable`, `Swatinem/rust-cache@v2`, `actions/setup-node@v4`, `actions/setup-java@v4`, `gradle/actions/setup-gradle@v4`, `docker/setup-buildx-action@v3`, `docker/build-push-action@v6`, `actions/upload-artifact@v4`, and Android SDK `platforms;android-35`, `build-tools;35.0.0`, `ndk;27.2.12479018`).

- [ ] **Step 3: Validate workflows and run `actionlint` if installed (GREEN)**

Run:
```bash
python3 scripts/tests/check_workflows.py
if command -v actionlint >/dev/null 2>&1; then actionlint .github/workflows/*.yml; fi
```
Expected: `check_workflows.py` exits `0` (and `actionlint`, if present, passes with zero diagnostics).

- [ ] **Step 4: Commit**

```bash
git add .github/workflows/ci.yml .github/workflows/release-signal.yml scripts/tests/check_workflows.py
git commit -m "ci: add multi-platform CI gates and rsdesk-signal GHCR release workflow"
```
