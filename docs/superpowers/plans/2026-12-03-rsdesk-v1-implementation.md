# RSDesk v1 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build RSDesk v1 — a closed-source, P2P-first remote desktop system with a detached macOS host daemon (`rsdesk-hostd` + Swift system bridge) and native NSH + `nsh-coss` controllers for iOS/iPadOS, Android, and macOS, featuring adaptive 2× HiDPI virtual displays, mobile virtual mouse/scroll-wheel HUD, Mac-to-Mac shortcut passthrough, and passwordless cross-ecosystem cryptographic auth.

**Architecture:** Three clean layers: (1) Rust workspace crates (`rsdesk-core`, `rsdesk-signal`, `rsdesk-hostd`, `rsdesk-nsh-ext`) owning wire schemas, Ed25519/P-256 auth & host-key pinning, SQLite layout/device ledgers, HiDPI virtual-display math, input bounds validation, strict Direct-first → TURN session state machine, and typed TSX bindings; (2) `bridges/macos-host` Swift package (`CGVirtualDisplay` + `rsdesk-helper` mode switcher, `AXUIElement` window/font restoration, `ScreenCaptureKit` + `VideoToolbox` H.264 + Opus, `CGEvent` drag/clickState/Unicode injection, Keychain/Touch ID); (3) Shared NSH + `nsh-coss` TSX UI (`ui/`) hosted by native shells (`apps/macos`, `apps/ios`, `apps/android`) that register native `rsdesk.video` views (`AVSampleBufferDisplayLayer` / `SurfaceView`) and link official platform WebRTC SDKs so media frames never touch JS.

**Tech Stack:** Rust (`rustc 1.99+`, `tokio`, `axum`, `tokio-tungstenite`, `ed25519-dalek`, `p256`, `hmac`, `sha1`, `rusqlite`, `serde`), Swift 6 (`macOS 14+` SDK, `ScreenCaptureKit`, `VideoToolbox`, `CoreGraphics`, `ApplicationServices`, `LocalAuthentication`, `Security`), NSH `0.8.0` (`reference/nsh`, `nsh-coss`), Kotlin (`Android API 26+`, `BiometricPrompt`, `Android Keystore`, `SurfaceView`/`MediaCodec`), official `WebRTC.xcframework` / Android `libwebrtc`, Coturn.

**Spec:** [docs/superpowers/specs/2026-12-03-rsdesk-v1-design.md](../specs/2026-12-03-rsdesk-v1-design.md)

---

## Global Constraints

- Zero code or proprietary protocol copied from `reference/rustdesk` (`AGPLv3`) or `reference/crossdesk` (`GPL-3.0-only`); `reference/snug` (`MIT`) and `reference/nsh` / `reference/nsh-coss` (`Apache-2.0`) compliance required.
- Supported OS floors: `macOS 14+` (controlled host & controller), `iOS 15+` / `iPadOS 15+`, `Android 8+ (API 26+)`.
- Video frames and audio samples never traverse QuickJS/JSON; decoded natively into registered `rsdesk.video` views.
- Dual WebRTC channels: `control` (`ordered: true`, reliable: handshake, `viewport`, windows, `mouse_button`, `key`, `text_commit` `<= 512` UTF-8 bytes, clipboard, audio/screen control); `pointer` (`ordered: false, maxRetransmits: 0`, unreliable: ~60Hz normalized `[0.0, 1.0]` `mouse_move` and `wheel`).
- Strict P2P-first (`iceTransportPolicy: All`); automatic Coturn `Relay` allowed ONLY after direct ICE failure/timeout (`8–10s`), never silent downgrade; no unapproved FPS or resolution reduction (GCC bitrate pacing only); HUD always exposes real path (`直连` / `中继`), `RTT`, `FPS`, and bitrate.
- Virtual display HiDPI constraints: long side `>= 800`, short side `>= 525`, phone portrait base width `>= 540`, `step = 10`, exclude odd widths `w` where `(w + 1) / 2` is registered (`2w - 1` `CGError 1001` bug); mode switching runs in `rsdesk-helper --set-mode` / `--restore-mode`; `placed_windows` and `saved_display_modes` persist BEFORE moving windows; font scale uses `⌘+` / `⌘-` only (never `⌘0`).
- Security & permissions: `CGPreflightScreenCaptureAccess` and `AXIsProcessTrusted` verified upfront; macOS lock screen emits `session_locked` and blocks injection; Ed25519 host key generated in Keychain, pinned via QR / 6-digit / co-signed pairing; password-wallet Ed25519 master recovery key + per-device hardware P-256/Ed25519 subkey gated by biometrics; single active controller with authenticated takeover.
- End-user copy: all UI strings in clean, natural Chinese; zero architectural notes or internal fallback terminology in UI text.
- Local toolchain notes: root directory is not currently a git repo (avoid destructive git ops at root; `reference/` holds nested git checkouts). Android SDK/NDK, `turnserver` (Coturn), and iOS Simulator runtimes are absent on the current dev machine — Android host shell and Coturn deploy files are authored & linted, with APK/device/relay E2E verification explicitly flagged where gated by environment setup.

## Review Focus

1. **Odd `2w - 1` virtual display width & sub-threshold aspect ratios:** An odd width equal to `2 * registered_width - 1` triggers `CGError 1001` leaving macOS stuck in 1× blurry mode, and compact tablets/phones must still satisfy `long >= 800, short >= 525`. Pinned by `virtual_display::tests::excludes_double_minus_one_widths_and_enforces_hidpi_floor` (Task 4).
2. **Stuck modifiers/drag buttons & mid-session `SIGKILL` layout corruption:** Dropping connection mid-drag or killing `rsdesk-hostd` before disconnect cleanup must release held keys/buttons and deterministically restore font deltas, closed/reopened windows, display modes, and virtual display retirement order on next boot. Pinned by `ledger::tests::recovery_orders_font_undo_and_marks_closed_windows_deferred` (Task 3) and `input::tests::disconnect_releases_held_keys_and_buttons` (Task 5).
3. **Oversized `text_commit` & non-finite / out-of-range pointer coordinates:** Malformed payloads (`text_commit > 512` bytes, invalid UTF-8, `NaN`/`Inf`, coords outside `[0.0, 1.0]`) must be rejected before reaching `CGEvent`. Pinned by `protocol::tests::rejects_oversized_text_commit_and_non_finite_coords` (Task 1) and `input::tests::clamps_coords_to_active_display_bounds` (Task 5).
4. **MITM host-key swap & revoked device replay:** Signaling returning a substituted host public key after first pin, or a revoked phone replaying a signed subkey challenge, must be rejected outright. Pinned by `auth::tests::rejects_mismatched_pinned_host_and_revoked_device` (Task 2).
5. **Hidden relay downgrade & lock-screen injection:** Direct-to-Relay transition must only trigger on explicit direct failure/timeout and report `ConnectionPath::Relayed`, while a locked macOS session must transition to `SessionState::Locked` and drop remote input. Pinned by `session::tests::direct_to_relay_transition_and_lock_screen_gate` (Task 5).

---

## File Structure Map

```
rsdesk/
├── Cargo.toml                                  # Workspace: rsdesk-core, rsdesk-signal, rsdesk-hostd, rsdesk-nsh-ext
├── crates/
│   ├── rsdesk-core/                            # Pure Rust core (protocol, auth, ledger, virtual_display, input, session)
│   ├── rsdesk-signal/                          # Axum WSS signaling server + Coturn HMAC credential endpoint
│   ├── rsdesk-hostd/                           # Controlled macOS daemon (signaling client, bridge IPC, recovery, transport)
│   └── rsdesk-nsh-ext/                         # NSH #[native_module("rsdesk/native")] + #[native_components(macos)]
├── bridges/
│   └── macos-host/                             # Swift Package: CGVirtualDisplayBridge, RSDeskCore, RSDeskSystem, rsdesk-helper
├── ui/                                         # Shared NSH + nsh-coss TSX UI (iOS/iPadOS/Android/macOS)
├── apps/
│   ├── macos/                                  # macOS native host + WebRTC.xcframework + rsdesk.video + LaunchAgent + .app packager
│   ├── ios/                                    # iOS/iPadOS Xcode project (NativeShell.xcframework + rsdesk.video + WebRTC)
│   └── android/                                # Android Gradle/Kotlin shell (NshView + SurfaceView + BiometricPrompt + libwebrtc)
└── deploy/
    └── coturn/                                 # turnserver.conf + docker-compose.yml (rsdesk-signal + Coturn)
```

---

### Task 1: Workspace Scaffold & `rsdesk-core::protocol`

**Files:**
- Create: `Cargo.toml`
- Create: `crates/rsdesk-core/Cargo.toml`
- Create: `crates/rsdesk-core/src/lib.rs`
- Create: `crates/rsdesk-core/src/protocol.rs`
- Test: `crates/rsdesk-core/src/protocol.rs` (`#[cfg(test)] mod tests`)

**Interfaces:**
- Produces:
  - `DevicePlatform` (`Ios`, `IpadOs`, `Android`, `MacOs`)
  - `ViewportSpec { pub width: u32, pub height: u32, pub scale: f64, pub orientation: Orientation, pub virtual_display: bool }`
  - `SignalMessage` (`RegisterHost`, `PairRequest`, `PairApprove`, `ConnectChallenge`, `ConnectResponse`, `Offer`, `Answer`, `IceCandidate`, `TakeoverNotice`, `Error`)
  - `ControlMessage` (`Handshake`, `WindowList`, `SwitchWindow`, `RestorePhysicalDisplay`, `MouseButton`, `KeyEvent`, `TextCommit`, `ClipboardText`, `AudioControl`, `SessionLocked`, `PathReport`)
  - `PointerMessage` (`MouseMove { x: f64, y: f64 }`, `Wheel { dx: f64, dy: f64, precise: bool }`)
  - `MAX_TEXT_COMMIT_BYTES: usize = 512`, `MAX_CONTROL_FRAME_BYTES: usize = 65_536`, `MAX_POINTER_FRAME_BYTES: usize = 256`
  - `ControlMessage::decode_checked(bytes: &[u8]) -> Result<Self, ProtocolError>`
  - `PointerMessage::decode_checked(bytes: &[u8]) -> Result<Self, ProtocolError>`

- [ ] **Step 1: Create root workspace `Cargo.toml` and `crates/rsdesk-core/Cargo.toml` + `src/lib.rs`**

Define workspace members (`crates/rsdesk-core`, `crates/rsdesk-signal`, `crates/rsdesk-hostd`, `crates/rsdesk-nsh-ext`) with `edition = "2024"`, `rust-version = "1.97"`, and core dependencies (`serde`, `serde_json`, `thiserror`, `ed25519-dalek`, `p256`, `rand`, `sha2`, `hmac`, `sha1`, `base64`, `rusqlite`, `tokio`). Stub `pub mod protocol;` in `crates/rsdesk-core/src/lib.rs`.

- [ ] **Step 2: Write the failing protocol validation tests in `crates/rsdesk-core/src/protocol.rs`**

Include:
- `roundtrips_signal_and_control_messages` asserting JSON serialization/deserialization fidelity for `Handshake`, `TextCommit`, `WindowList`, and `SignalMessage::Offer`.
- `rejects_oversized_text_commit_and_non_finite_coords` (Review Focus #3):
  - `TextCommit { text: "字".repeat(171) }` (513 UTF-8 bytes) fails `ControlMessage::decode_checked` with `ProtocolError::TextCommitTooLarge { len: 513, max: 512 }`.
  - `TextCommit { text: "a".repeat(512) }` passes.
  - `PointerMessage::MouseMove { x: f64::NAN, y: 0.5 }` and `MouseMove { x: -0.01, y: 0.5 }` fail `PointerMessage::decode_checked` with `ProtocolError::InvalidCoordinate`.
  - Input frame `> 256` bytes fails `PointerMessage::decode_checked` with `ProtocolError::FrameTooLarge`.

- [ ] **Step 3: Run test to verify it fails**

Run: `cargo test -p rsdesk-core protocol`
Expected: FAIL (unimplemented module/types).

- [ ] **Step 4: Implement `crates/rsdesk-core/src/protocol.rs`**

Implement tagged `#[serde(tag = "type", rename_all = "snake_case")]` enums `SignalMessage`, `ControlMessage`, `PointerMessage`, `ProtocolError`, `Orientation`, `DevicePlatform`, `MouseButtonKind`, `KeyAction`, `WindowSummary`, and `decode_checked` enforcing frame size caps, finite `[0.0, 1.0]` coordinate bounds for `MouseMove`, finite wheel deltas, and `<= 512` byte UTF-8 `TextCommit`.

- [ ] **Step 5: Run tests to verify pass**

Run: `cargo test -p rsdesk-core protocol`
Expected: PASS (all tests green, 0 failures).

---

### Task 2: `rsdesk-core::auth` — Master Recovery Key, Host Key Pinning, Pairing & Device Subkeys

**Files:**
- Modify: `crates/rsdesk-core/src/lib.rs` (export `pub mod auth;`)
- Create: `crates/rsdesk-core/src/auth.rs`
- Test: `crates/rsdesk-core/src/auth.rs` (`#[cfg(test)] mod tests`)

**Interfaces:**
- Consumes: `DevicePlatform` (`Task 1`)
- Produces:
  - `MasterIdentity` (Ed25519 keypair encodeable as password-wallet recovery secret `rsdesk-rk1:...` & public key)
  - `HostIdentity` (Ed25519 host keypair + fingerprint `SHA-256` Base64 prefix)
  - `PinnedHost { pubkey: [u8; 32], fingerprint: String }`
  - `PairingToken { code_6digit: String, host_pubkey: [u8; 32], expires_at_unix: i64 }`
  - `DeviceSubkeyVerifyingKey` (P-256 SPKI or Ed25519 raw 32-byte key)
  - `SignedChallenge { device_id: String, nonce: [u8; 32], signature: Vec<u8>, issued_at_unix: i64 }`
  - `HostIdentity::sign_handshake_nonce(nonce: &[u8; 32], controller_id: &str) -> Vec<u8>`
  - `PinnedHost::verify_host_handshake(presented_pubkey: &[u8; 32], nonce: &[u8; 32], controller_id: &str, sig: &[u8]) -> Result<(), AuthError>`
  - `verify_device_challenge(key: &DeviceSubkeyVerifyingKey, challenge: &SignedChallenge, expected_nonce: &[u8; 32], revoked: bool) -> Result<(), AuthError>`
  - `PairingToken::verify_submission(code: &str, now_unix: i64) -> Result<(), AuthError>`

- [ ] **Step 1: Write failing tests in `crates/rsdesk-core/src/auth.rs`**

Include:
- `master_recovery_key_roundtrips_for_password_wallet`: generates `MasterIdentity`, exports `to_wallet_secret()` (`rsdesk-rk1:...`), parses back with `from_wallet_secret(...)`, verifies signatures across roundtrip.
- `pairing_code_and_qr_payload_validate_within_ttl`: generates 6-digit numeric code + QR payload carrying `host_pubkey`, rejects expired code (`now_unix > expires_at_unix`) and mismatched digits.
- `rejects_mismatched_pinned_host_and_revoked_device` (Review Focus #4):
  - Pins `host_a.verifying_key()`, presents signature from `host_b` → `Err(AuthError::HostKeyMismatch)`.
  - Verifies P-256 ECDSA challenge signature and Ed25519 signature when `revoked = false` → `Ok(())`; when `revoked = true` → `Err(AuthError::DeviceRevoked)`.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p rsdesk-core auth`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/rsdesk-core/src/auth.rs`**

Use `ed25519-dalek` for `MasterIdentity` and `HostIdentity`, `p256::ecdsa::{VerifyingKey, Signature}` alongside Ed25519 for hardware subkeys (supporting both Apple Secure Enclave P-256 and Android Keystore StrongBox/TEE P-256), canonical domain-separated transcript bytes (`b"rsdesk-v1-host-handshake"`, `b"rsdesk-v1-device-auth"`), constant-time code comparison (`subtle::ConstantTimeEq`), and `AuthError`.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p rsdesk-core auth`
Expected: PASS.

---

### Task 3: `rsdesk-core::ledger` — SQLite Ledgers & Crash-Recovery Plan

**Files:**
- Modify: `crates/rsdesk-core/src/lib.rs` (export `pub mod ledger;`)
- Create: `crates/rsdesk-core/src/ledger.rs`
- Test: `crates/rsdesk-core/src/ledger.rs` (`#[cfg(test)] mod tests`)

**Interfaces:**
- Consumes: `DevicePlatform`, `Orientation` (`Task 1`), `DeviceSubkeyVerifyingKey` (`Task 2`)
- Produces:
  - `LedgerStore::open(path: &Path) -> Result<Self, LedgerError>` and `open_in_memory() -> Result<Self, LedgerError>`
  - Schema tables matching Spec §5 verbatim: `trusted_devices`, `virtual_screen_profiles`, `placed_windows`, `saved_display_modes`
  - `PlacedWindowRecord { id, screen_id, pid, window_id, orig_x, orig_y, orig_w, orig_h, was_fullscreen, was_minimized, font_delta, updated_at }`
  - `SavedDisplayModeRecord { display_id, mode_json, saved_at }`
  - `RecoveryStep` (`UndoFontDelta { pid, window_id, steps }`, `RestoreWindowFrame(PlacedWindowRecord)`, `RestoreDisplayMode(SavedDisplayModeRecord)`, `RetireVirtualDisplay { screen_id }`)
  - `LedgerStore::record_window_placement_atomic(&mut self, screen_id: u32, record: &PlacedWindowRecord, modes: &[SavedDisplayModeRecord]) -> Result<(), LedgerError>`
  - `LedgerStore::build_recovery_plan(&self) -> Result<Vec<RecoveryStep>, LedgerError>`
  - `LedgerStore::mark_window_restored(&mut self, id: &str) -> Result<(), LedgerError>`

- [ ] **Step 1: Write failing tests in `crates/rsdesk-core/src/ledger.rs`**

Include:
- `persists_trusted_devices_and_revocation`: inserts device, lists non-revoked, revokes by `device_id`, verifies `is_device_revoked` returns `true`.
- `persists_virtual_screen_profiles_and_saved_display_modes`: upserts and fetches `VirtualScreenProfile` (`base_width >= 540`, `aspect_w`, `aspect_h`, `font_step`) and display modes.
- `recovery_orders_font_undo_and_marks_closed_windows_deferred` (Review Focus #2):
  - Inserts 2 `placed_windows` records (`font_delta: 2` and `font_delta: 0`) and 1 `saved_display_modes` inside `record_window_placement_atomic`.
  - Asserts `build_recovery_plan()` emits steps in strict order: `UndoFontDelta` (inverse order of `updated_at`) → `RestoreWindowFrame` → `RestoreDisplayMode` → `RetireVirtualDisplay`.
  - Asserts transactional rollback if placement insertion fails so partial state is never written.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p rsdesk-core ledger`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/rsdesk-core/src/ledger.rs`**

Create `LedgerStore` backed by `rusqlite::Connection` (`WAL` journal mode + `FOREIGN_KEYS = ON`), running idempotent `CREATE TABLE IF NOT EXISTS` migrations matching Spec §5, transactional `record_window_placement_atomic`, and deterministic `build_recovery_plan`.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p rsdesk-core ledger`
Expected: PASS.

---

### Task 4: `rsdesk-core::virtual_display` — Adaptive 2× HiDPI Mode Ladder Math

**Files:**
- Modify: `crates/rsdesk-core/src/lib.rs` (export `pub mod virtual_display;`)
- Create: `crates/rsdesk-core/src/virtual_display.rs`
- Test: `crates/rsdesk-core/src/virtual_display.rs` (`#[cfg(test)] mod tests`)

**Interfaces:**
- Consumes: `Orientation`, `DevicePlatform`, `ViewportSpec` (`Task 1`)
- Produces:
  - Constants: `MIN_LONG_SIDE: u32 = 800`, `MIN_SHORT_SIDE: u32 = 525`, `MIN_PHONE_PORTRAIT_WIDTH: u32 = 540`, `LADDER_STEP: u32 = 10`, `PORTRAIT_MAX_PIXELS: (u32, u32) = (2160, 4320)`, `LANDSCAPE_MAX_PIXELS: (u32, u32) = (6144, 3840)`
  - `LogicalMode { pub width: u32, pub height: u32 }`
  - `DisplayModePlan { pub base_width: u32, pub ratio: f64, pub modes_ascending: Vec<LogicalMode>, pub registration_order: Vec<LogicalMode> }`
  - `compute_mode_plan(viewport: &ViewportSpec, platform: DevicePlatform, chosen_base_width: Option<u32>) -> Result<DisplayModePlan, VirtualDisplayError>`
  - `width_to_fit_window(plan: &DisplayModePlan, window_w: f64, window_h: f64, usable_w: f64, usable_h: f64, current_width: u32) -> u32`

- [ ] **Step 1: Write failing tests in `crates/rsdesk-core/src/virtual_display.rs`**

Include:
- `phone_portrait_starts_at_540_and_meets_hidpi_floor`: iPhone 17 Pro Max (`1320×2868`, `scale=3`, `Portrait`) produces `base_width = 540`, every mode satisfies `max(w, h) >= 800 && min(w, h) >= 525`, and `registration_order[0].width >= plan.base_width`.
- `tablet_landscape_scales_for_readability`: iPad (`2048×2732`, `Landscape`) computes readable `base_width` and stays within `LANDSCAPE_MAX_PIXELS / 2`.
- `excludes_double_minus_one_widths_and_enforces_hidpi_floor` (Review Focus #1):
  - Tests candidate set containing `w` and `2*w - 1` (e.g., `base_width = 871` alongside `1741`) and asserts `1741` is excluded from `modes_ascending` and `registration_order`.
  - Tests degenerate aspect ratios (`width: 0` or `height: 0`) return `Err(VirtualDisplayError::InvalidViewport)`.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p rsdesk-core virtual_display`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/rsdesk-core/src/virtual_display.rs`**

Implement `compute_mode_plan` enforcing `min_long = 800`, `min_short = 525`, `min_phone_width = 540`, `step = 10`, pixel bounds `2160×4320` (portrait) / `6144×3840` (landscape), filtering out any odd `w` where `(w + 1) / 2` is present in the ladder, reversing into `registration_order` so widest is registered first, plus `width_to_fit_window` with `2.0pt` tolerance.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p rsdesk-core virtual_display`
Expected: PASS.

---

### Task 5: `rsdesk-core::input` & `rsdesk-core::session` — Input Bounds/State & P2P-First Session Machine

**Files:**
- Modify: `crates/rsdesk-core/src/lib.rs` (export `pub mod input; pub mod session;`)
- Create: `crates/rsdesk-core/src/input.rs`
- Create: `crates/rsdesk-core/src/session.rs`
- Test: `crates/rsdesk-core/src/input.rs`, `crates/rsdesk-core/src/session.rs`

**Interfaces:**
- Consumes: `ControlMessage`, `PointerMessage`, `MouseButtonKind`, `KeyAction`, `ViewportSpec` (`Task 1`)
- Produces:
  - `DisplayRect { pub x: f64, pub y: f64, pub width: f64, pub height: f64 }`
  - `InjectedAction` (`Move { x: f64, y: f64, dragged_button: Option<MouseButtonKind> }`, `Button { x: f64, y: f64, button: MouseButtonKind, pressed: bool }`, `Wheel { dx: f64, dy: f64, precise: bool }`, `Key { key_code: u16, modifiers: u64, down: bool }`, `UnicodeText(String)`)
  - `InputStateTracker::apply_pointer(&mut self, msg: &PointerMessage, target: &DisplayRect) -> Result<InjectedAction, InputError>`
  - `InputStateTracker::apply_control(&mut self, msg: &ControlMessage, target: &DisplayRect) -> Result<Option<InjectedAction>, InputError>`
  - `InputStateTracker::release_all(&mut self) -> Vec<InjectedAction>`
  - `ConnectionPath` (`Direct`, `Relayed`)
  - `IcePolicy` (`All`, `Relay`)
  - `SessionState` (`Idle`, `ProbingDirect { deadline_ms: u64 }`, `Active { controller_id: String, path: ConnectionPath }`, `SwitchingToRelay`, `Locked { controller_id: String }`, `GracePeriod { controller_id: String, expires_at_ms: u64 }`, `Ended`)
  - `SessionMachine::begin_connect(&mut self, controller_id: String, now_ms: u64) -> SessionDirective`
  - `SessionMachine::on_ice_state(&mut self, ice_failed: bool, now_ms: u64, has_turn: bool, selected_is_relay: bool) -> SessionDirective`
  - `SessionMachine::on_takeover(&mut self, new_controller_id: String) -> SessionDirective`
  - `SessionMachine::on_host_lock_changed(&mut self, locked: bool) -> Option<ControlMessage>`

- [ ] **Step 1: Write failing tests in `input.rs` and `session.rs`**

Include:
- `clamps_coords_to_active_display_bounds` (Review Focus #3): maps `(0.0, 0.0)` and `(1.0, 1.0)` onto a secondary display at `x=1920, y=0, w=540, h=950`, ensuring coordinates remain strictly inside `[1920.0, 2460.0]` × `[0.0, 950.0]` and never touch physical display bounds.
- `disconnect_releases_held_keys_and_buttons` (Review Focus #2): simulates `Left` mouse down + `Key(0x37 /* Command */)` down, verifies `Move` emits `dragged_button: Some(Left)`, then calls `release_all()` and asserts release actions for `Left` button and `0x37` key in reverse order.
- `direct_to_relay_transition_and_lock_screen_gate` (Review Focus #5):
  - `begin_connect` mandates `IcePolicy::All` (never `Relay` upfront).
  - Before timeout/failure (`now_ms = 5000`), `on_ice_state` stays `ProbingDirect`.
  - When `ice_failed = true` or `now_ms >= 9000` with `has_turn = true`, emits explicit cleanup + `IcePolicy::Relay`; when `has_turn = false`, emits `Error::DirectFailedNoTurn` (no silent loop).
  - When `on_host_lock_changed(true)` fires, transitions to `SessionState::Locked`, emits `ControlMessage::SessionLocked`, and `can_inject_input()` returns `false`.
  - `on_takeover("ipad-2")` seamlessly replaces `"iphone-1"` after auth without dropping virtual screen ownership.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p rsdesk-core input && cargo test -p rsdesk-core session`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/rsdesk-core/src/input.rs` and `crates/rsdesk-core/src/session.rs`**

Implement `InputStateTracker` tracking held `HashSet<MouseButtonKind>` and `HashSet<u16>` keycodes, `DisplayRect` mapping with strict clamping, and `SessionMachine` enforcing `DIRECT_PROBE_TIMEOUT_MS = 9_000`, `RECONNECT_GRACE_MS = 15_000`, authenticated takeover, and lock-screen gate.

- [ ] **Step 4: Run tests to verify pass**

Run: `cargo test -p rsdesk-core`
Expected: PASS (all unit tests in `rsdesk-core` green).

---

### Task 6: `crates/rsdesk-signal` — Axum WSS Signaling & Coturn HMAC Credentials

**Files:**
- Create: `crates/rsdesk-signal/Cargo.toml`
- Create: `crates/rsdesk-signal/src/lib.rs`
- Create: `crates/rsdesk-signal/src/main.rs`
- Test: `crates/rsdesk-signal/tests/signal_flow.rs`

**Interfaces:**
- Consumes: `SignalMessage` (`Task 1`), `PinnedHost` / `SignedChallenge` (`Task 2`)
- Produces:
  - `SignalConfig { bind_addr: SocketAddr, stun_urls: Vec<String>, turn_urls: Vec<String>, turn_shared_secret: Option<String>, turn_ttl_secs: u64 }`
  - `TurnCredentials { username: String, credential: String, ttl_secs: u64 }`
  - `mint_turn_credentials(secret: &str, user_id: &str, now_unix: u64, ttl_secs: u64) -> TurnCredentials` (Coturn REST API format: `username = "{expiry}:{user_id}"`, `credential = base64(HMAC-SHA1(secret, username))`)
  - `build_router(state: AppState) -> axum::Router` (`GET /healthz`, `GET /ws` WebSocket peer router + `/v1/ice-config`)

- [ ] **Step 1: Write failing tests in `crates/rsdesk-signal/tests/signal_flow.rs`**

Include:
- `coturn_hmac_credential_matches_rfc_format`: tests deterministic HMAC-SHA1 output for fixed secret, timestamp, and `ttl = 3600`.
- `ice_config_separates_stun_and_turn_without_leaking_secret`: queries `/v1/ice-config` over `axum` test router and verifies `stun` and `turn` arrays + absent raw `turn_shared_secret`.
- `routes_offer_answer_ice_between_host_and_controller_preserving_pubkey`: opens two WebSocket clients (`host` and `controller`), forwards `PairRequest` / `Offer` / `Answer` / `IceCandidate` verbatim, and verifies unknown target `host_id` returns structured `Error`.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p rsdesk-signal`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/rsdesk-signal/src/lib.rs` and `src/main.rs`**

Implement `mint_turn_credentials` using `hmac` + `sha1` + `base64`, `DashMap`/`RwLock<HashMap<String, mpsc::Sender<Message>>>` peer registry, pairing code TTL lookup, and stateless forwarding of `SignalMessage` envelopes (signaling server never holds plaintext session keys or decrypts media).

- [ ] **Step 4: Run test to verify pass**

Run: `cargo test -p rsdesk-signal`
Expected: PASS.

---

### Task 7: `bridges/macos-host` Part A — `CGVirtualDisplay`, `rsdesk-helper` & `AXWindowManager`

**Files:**
- Create: `bridges/macos-host/Package.swift`
- Create: `bridges/macos-host/Sources/CGVirtualDisplayBridge/Bridge.m`
- Create: `bridges/macos-host/Sources/CGVirtualDisplayBridge/include/CGVirtualDisplay.h`
- Create: `bridges/macos-host/Sources/RSDeskBridgeCore/ModePlan.swift`
- Create: `bridges/macos-host/Sources/RSDeskSystem/VirtualDisplayManager.swift`
- Create: `bridges/macos-host/Sources/RSDeskSystem/AXWindowManager.swift`
- Create: `bridges/macos-host/Sources/RSDeskHelper/main.swift` (`--set-mode` / `--restore-mode`)
- Test: `bridges/macos-host/Tests/RSDeskBridgeTests/ModeAndWindowTests.swift`

**Interfaces:**
- Consumes: Mode plans matching Task 4 schema (`base_width`, `registration_order`, `CGVirtualDisplay.h` declarations)
- Produces:
  - `VirtualDisplayManager.createDisplay(name: String, modesDescending: [DisplayModeSpec], targetWidth: Int) async throws -> CGDirectDisplayID`
  - `VirtualDisplayManager.reshapeDisplay(_ id: CGDirectDisplayID, modesDescending: [DisplayModeSpec], targetWidth: Int) async -> Bool`
  - `VirtualDisplayManager.retireDisplay(_ id: CGDirectDisplayID) async -> Bool` (moves cursor off virtual display to main display first, drops strong ref inside `autoreleasepool`, waits for offline)
  - `rsdesk-helper --set-mode <displayID> <width> <height> <hiDPI>` and `--restore-mode <json>`
  - `AXWindowManager.listWindows() -> [WindowInfo]`
  - `AXWindowManager.moveAndFillWindow(pid: pid_t, windowID: CGWindowID, displayID: CGDirectDisplayID, bottomSafeInset: CGFloat, fontSteps: Int) throws` (sends `⌘+` or `⌘-` count, never `⌘0`)
  - `AXWindowManager.restoreWindow(record: WindowRestoreSpec) -> Bool`

- [ ] **Step 1: Scaffold SwiftPM `bridges/macos-host/Package.swift` and failing `ModeAndWindowTests.swift`**

Write unit tests in `RSDeskBridgeTests` covering:
- `cursorLeavesVirtualDisplayBeforeRetirement`: mocks display bounds & cursor warp verification before `CGVirtualDisplay` release.
- `fontAdjustmentUsesPlusMinusNeverZero`: records keystrokes emitted for `+2` and `-2` undo, asserting key codes match `=` (`kVK_ANSI_Equal`) and `-` (`kVK_ANSI_Minus`) with `Command` mask, never `kVK_ANSI_0`.
- `helperCommandArgsSerializeExactMode`: verifies CLI parsing of `--set-mode` and `--restore-mode`.

- [ ] **Step 2: Run Swift tests to verify failure**

Run: `swift test --package-path bridges/macos-host`
Expected: FAIL.

- [ ] **Step 3: Implement `CGVirtualDisplayBridge`, `VirtualDisplayManager`, `AXWindowManager`, and `RSDeskHelper`**

Keep `CGVirtualDisplay` creation/retirement on `@MainActor`, invoke `rsdesk-helper` subprocess for `CGConfigureDisplayWithDisplayMode` to avoid 40s+ teardown stalls (matching Spec §4.1), capture `CGDisplayCopyAllDisplayModes` JSON for `saved_display_modes`, move cursor back to main display prior to retirement, and expose clean Swift async APIs.

- [ ] **Step 4: Run Swift tests & build `rsdesk-helper`**

Run: `swift test --package-path bridges/macos-host && swift build --package-path bridges/macos-host --product rsdesk-helper`
Expected: `swift test` PASS, `rsdesk-helper` binary builds cleanly on `arm64`.

---

### Task 8: `bridges/macos-host` Part B — `ScreenCaptureKit`, `VideoToolbox`, `InputInjector`, Keychain & Lock Detector

**Files:**
- Create: `bridges/macos-host/Sources/RSDeskSystem/MediaBridge.swift`
- Create: `bridges/macos-host/Sources/RSDeskSystem/InputInjector.swift`
- Create: `bridges/macos-host/Sources/RSDeskSystem/SecurityAndPermissions.swift`
- Create: `bridges/macos-host/Sources/RSDeskBridgeHost/main.swift` (NDJSON/Length-prefixed IPC daemon bridge + `--check-permissions` + `--encode-selftest`)
- Test: `bridges/macos-host/Tests/RSDeskBridgeTests/InputAndPermissionTests.swift`

**Interfaces:**
- Consumes: `VirtualDisplayManager`, `AXWindowManager` (`Task 7`)
- Produces:
  - `MediaBridge`: captures target `SCDisplay` video + system audio via `SCStream`, encodes H.264 Annex-B via `VTCompressionSession` (`RealTime = true`, `AllowFrameReordering = false`), supports live display/resolution reconfiguration + 1-frame `kVTEncodeFrameOptionKey_ForceKeyFrame`, emits audio PCM/Opus packets.
  - `InputInjector`: handles `move(x, y, draggedButton)`, `mouseButton(x, y, button, down)` with time/distance `clickState` (double/triple-click), `wheel(dx, dy, precise)`, `key(keyCode, modifiers, down)`, `unicodeText(String)` via `CGEventKeyboardSetUnicodeString`, and `releaseAll()`.
  - `SecurityAndPermissions`: `preflightPermissions() -> PermissionStatus` (`CGPreflightScreenCaptureAccess()`, `AXIsProcessTrusted()`), `isScreenLocked() -> Bool` (`CGSessionCopyCurrentDictionary` `"CGSSessionScreenIsLocked"`), Keychain `SecItem` store/load for Ed25519 host key, Touch ID (`LAContext`) verification helper.

- [ ] **Step 1: Write failing tests in `InputAndPermissionTests.swift`**

Include:
- `dragMoveSynthesizesDraggedEventType`: asserts `InputInjector.eventTypeForMove(activeButton: .left)` -> `.leftMouseDragged`, `.right` -> `.rightMouseDragged`, `nil` -> `.mouseMoved`.
- `clickStateIncrementsWithinDoubleClickWindow`: tests successive clicks within `NSEvent.doubleClickInterval` & `<= 5pt` distance increment `clickState` from `1 -> 2 -> 3`, and resets on distant click.
- `unicodeCommitSplitsIntoValidUtf16Chunks`: verifies Chinese/emoji UTF-8 strings (`"你好RSDesk"`) produce valid `UniChar` sequences without truncation.

- [ ] **Step 2: Run test to verify it fails**

Run: `swift test --package-path bridges/macos-host`
Expected: FAIL.

- [ ] **Step 3: Implement `MediaBridge.swift`, `InputInjector.swift`, `SecurityAndPermissions.swift`, and `RSDeskBridgeHost/main.swift`**

Ensure `SCStreamConfiguration.scalesToFit = true` (`VideoToolbox` uses hardware acceleration on Apple Silicon), `VTCompressionSession` emits H.264 NALUs over shared socket/pipe to `rsdesk-hostd` / WebRTC native adapter, `SecurityAndPermissions` never fakes or bypasses permissions/lock screen, and `RSDeskBridgeHost` speaks length-prefixed JSON control frames + binary media frames over UNIX socket.

- [ ] **Step 4: Run Swift tests & build `RSDeskBridgeHost`**

Run: `swift test --package-path bridges/macos-host && swift build --package-path bridges/macos-host --product rsdesk-bridge-host`
Expected: PASS.

---

### Task 9: `crates/rsdesk-hostd` — Detached Host Daemon, Startup Recovery & WebRTC Coordinator

**Files:**
- Create: `crates/rsdesk-hostd/Cargo.toml`
- Create: `crates/rsdesk-hostd/src/lib.rs`
- Create: `crates/rsdesk-hostd/src/main.rs`
- Test: `crates/rsdesk-hostd/tests/daemon_lifecycle.rs`

**Interfaces:**
- Consumes: `rsdesk-core::{protocol, auth, ledger, virtual_display, input, session}`, `rsdesk-bridge-host` (`Task 8`), `rsdesk-helper` (`Task 7`)
- Produces:
  - `HostDaemonConfig { data_dir: PathBuf, signal_url: String, host_name: String, bridge_bin: PathBuf, helper_bin: PathBuf }`
  - `HostDaemon::run_startup_recovery(ledger: &mut LedgerStore, bridge: &dyn SystemBridge) -> Result<usize, DaemonError>`
  - `HostDaemon::handle_incoming_session(...)` (enforces `auth::verify_device_challenge`, `session::SessionMachine`, `virtual_display::compute_mode_plan`, `ledger::record_window_placement_atomic`, `input::InputStateTracker`, lock-screen polling)
  - Local control UNIX socket (`hostd.sock`) for the macOS menu bar UI (`rsdesk-nsh-ext`) to read status, generate 6-digit/QR pairing tokens, list/revoke `trusted_devices`, and trigger immediate disconnect cleanup without killing active sessions when UI closes.

- [ ] **Step 1: Write failing integration tests in `crates/rsdesk-hostd/tests/daemon_lifecycle.rs`**

Using an in-memory `LedgerStore` and a `MockSystemBridge`:
- `startup_recovery_executes_unsettled_ledger_after_crash`: pre-populates `placed_windows` + `saved_display_modes`, starts `HostDaemon::run_startup_recovery`, asserts mock bridge receives `undo_font`, `restore_window`, `restore_display_mode`, `retire_virtual_display` in order and ledger empties.
- `refuses_window_move_if_permissions_missing`: mock bridge returns `screen_recording = false` or `accessibility = false`; asserts `Handshake` rejects with `PermissionDenied` and moves 0 windows.
- `authenticated_takeover_keeps_virtual_display_and_clears_old_input`: connects device A (`MouseButton(Left, down)`), connects device B with valid signature, asserts device A's held button is released before B takes over.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p rsdesk-hostd`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/rsdesk-hostd/src/lib.rs` and `src/main.rs`**

Wire `tokio` event loop connecting: WSS `rsdesk-signal` peer loop, `webrtc` peer connection manager (`IcePolicy::All` → `Relay` after failure/timeout), `control` & `pointer` DataChannel handlers, `bridges/macos-host` UNIX socket supervisor, lock-screen watcher, and `hostd.sock` IPC for menu bar UI.

- [ ] **Step 4: Run test to verify pass**

Run: `cargo test -p rsdesk-hostd`
Expected: PASS.

---

### Task 10: `crates/rsdesk-nsh-ext` — NSH Native Module (`rsdesk/native`) & `rsdesk.video` Component

**Files:**
- Create: `crates/rsdesk-nsh-ext/Cargo.toml`
- Create: `crates/rsdesk-nsh-ext/src/lib.rs`
- Create: `crates/rsdesk-nsh-ext/src/client.rs`
- Create: `crates/rsdesk-nsh-ext/src/host_ipc.rs`
- Create: `crates/rsdesk-nsh-ext/src/video_view.rs` (`#[cfg(target_os = "macos")]`)
- Test: `crates/rsdesk-nsh-ext/tests/exports.rs`

**Interfaces:**
- Consumes: `rsdesk-core::{auth, virtual_display, protocol}`, `reference/nsh/crates/nsh-core`, `reference/nsh/crates/nsh-platform-macos`
- Produces (`#[native_module("rsdesk/native")]`):
  - `#[module] impl RsdeskAuth`: `create_wallet_secret() -> String`, `import_wallet_secret(secret: String) -> Result<String, String>`, `parse_pairing_qr(uri: String) -> Result<String, String>`
  - `#[class] struct RsdeskSession`: `connect(host_id: String, viewport_json: String)`, `disconnect()`, `send_pointer_move(x: f64, y: f64)`, `send_wheel(dx: f64, dy: f64, precise: bool)`, `send_mouse_button(x: f64, y: f64, button: String, down: bool)`, `send_key(key_code: u32, modifiers: u32, down: bool)`, `send_text_commit(text: String)`, `switch_window(window_id: u32)`, `restore_physical_display()`, `on_state(cb: Callback)`
  - `#[module] impl HostControl`: `status() -> Promise<String>`, `start_pairing() -> Promise<String>`, `list_trusted_devices() -> Promise<String>`, `revoke_device(device_id: String) -> Promise<()>`
  - `#[native_components(macos)]`: registers `"rsdesk.video"` backed by an AppKit `NSView` hosting `AVSampleBufferDisplayLayer` (receives session stream handle prop `streamId`, zero video bytes cross JS).

- [ ] **Step 1: Write failing tests in `crates/rsdesk-nsh-ext/tests/exports.rs`**

Verify that `rsdesk_nsh_ext::registry()` produces valid TypeScript declarations (`nsh_core::element::description::Description`) containing `RsdeskAuth`, `RsdeskSession`, `HostControl`, and no video byte buffer methods exposed to TSX.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p rsdesk-nsh-ext`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/rsdesk-nsh-ext`**

Implement `#[native_module("rsdesk/native")]` matching `reference/nsh/examples/rust-exports/native/src/lib.rs`, `#[native_components(macos)]` registering `rsdesk.video` (`AVSampleBufferDisplayLayer`), and IPC client to `hostd.sock` for `HostControl`.

- [ ] **Step 4: Run test to verify pass**

Run: `cargo test -p rsdesk-nsh-ext`
Expected: PASS.

---

### Task 11: `ui/` — Shared NSH + `nsh-coss` TSX Application

**Files:**
- Create: `ui/nsh.json`
- Create: `ui/package.json`
- Create: `ui/tsconfig.json`
- Create: `ui/App.tsx`
- Create: `ui/src/state/sessionStore.ts`
- Create: `ui/src/screens/PairingWalletScreen.tsx`
- Create: `ui/src/screens/DevicesScreen.tsx`
- Create: `ui/src/screens/MobileHud.tsx`
- Create: `ui/src/screens/DesktopViewer.tsx`
- Create: `ui/src/screens/HostMenuScreen.tsx`
- Create: `ui/src/components/VirtualMousePad.tsx`
- Create: `ui/src/components/ScrollWheelRail.tsx`
- Create: `ui/src/components/WindowDrawer.tsx`
- Create: `ui/tests/ui.test.tsx`

**Interfaces:**
- Consumes: `rsdesk/native` (`Task 10`), `nsh/host` native channel (`biometrics`, `keychain`, `qrScan`, `webrtcAttach`), `nativeComponent("rsdesk.video")`, `@nsh-coss/theme`, `@nsh-coss/ui`
- Produces:
  - Cross-platform NSH bundle (`nsh build ui`) and TypeScript check (`nsh check ui`)
  - Clean Chinese end-user copy throughout (`直连`, `中继`, `窗口`, `左键`, `右键`, `拖拽`, `触控板`, `直点`, `滚轮`, `切回 Mac 物理屏`, `快捷键直达`)

- [ ] **Step 1: Create `ui/nsh.json`, `ui/package.json`, `ui/tsconfig.json`, and write failing UI tests `ui/tests/ui.test.tsx`**

Configure `ui/nsh.json` with `"theme": "../reference/nsh-coss/packages/theme/theme.json"`, `"rust": "../crates/rsdesk-nsh-ext"`, and aliases `@nsh-coss/theme` / `@nsh-coss/ui`.
Write headless NSH UI tests (`ui/tests/ui.test.tsx`) asserting:
- Mobile viewport (`390×844`) renders top HUD (`直连 12 ms` / `中继 38 ms`), `窗口` button, `左键` / `右键` / `拖拽` / mode toggle buttons, edge `ScrollWheelRail` dockable left/right, and `WindowDrawer` showing `切回 Mac 物理屏`.
- Drag-lock toggles active pressed state (`down=true` on first press, `down=false` on second press).
- Desktop Mac-to-Mac mode renders physical display switcher & `快捷键直达` toggle without showing mobile virtual mouse bar.
- Zero internal dev jargon or English architecture strings leak into visible UI text.

- [ ] **Step 2: Run NSH test to verify failure**

Run: `cargo run --manifest-path reference/nsh/Cargo.toml -p nsh-cli -- test ui`
Expected: FAIL.

- [ ] **Step 3: Implement `ui/App.tsx`, screens, and touch/desktop HUD components**

Follow Spec §4.4:
- `MobileHud`: `<RsdeskVideo streamId={...} />` behind `VirtualMousePad` (relative trackpad delta vs direct coordinate mode), fixed bottom action bar (`左键`, `右键`, `拖拽`, `触控板/直点`, quick keys `Esc`/`Tab`/`⌘C`/`⌘V`/`⌘W`/`⏎`/软键盘), dockable edge `ScrollWheelRail` (smooth `wheel` deltas + up/down step buttons), `WindowDrawer` (`窗口` + `切回 Mac 物理屏` + `⌘+`/`⌘-` 字号调节).
- `DesktopViewer`: display selector + `快捷键直达` toggle + latency/FPS/bitrate pill.
- `HostMenuScreen` & `PairingWalletScreen`: 6-digit/QR code display, password-wallet recovery secret backup/import, `trusted_devices` single-device revoke action, permission prompts if Screen Recording / Accessibility missing.

- [ ] **Step 4: Run NSH check and headless tests**

Run: `cargo run --manifest-path reference/nsh/Cargo.toml -p nsh-cli -- check ui && cargo run --manifest-path reference/nsh/Cargo.toml -p nsh-cli -- test ui`
Expected: Type check PASS, all UI tests PASS.

---

### Task 12: `apps/macos` — macOS Native Shell, WebRTC Engine, Shortcut Passthrough & `.app` Packaging

**Files:**
- Create: `apps/macos/Package.swift` (or Xcode project)
- Create: `apps/macos/Sources/RSDeskMac/AppDelegate.swift`
- Create: `apps/macos/Sources/RSDeskMac/WebRtcTransport.swift` (`WebRTC.xcframework` + `VideoToolbox` decode -> `AVSampleBufferDisplayLayer`)
- Create: `apps/macos/Sources/RSDeskMac/ShortcutInterceptor.swift` (`NSEvent` monitor forwarding `⌘Tab`, `⌘W`, `⌘Q`, `⌘Space` when `快捷键直达` enabled)
- Create: `apps/macos/Sources/RSDeskMac/LaunchAgentManager.swift` (`SMAppService` / `~/Library/LaunchAgents/dev.rsdesk.hostd.plist`)
- Create: `apps/macos/scripts/package-macos.sh` (builds `rsdesk-hostd`, `rsdesk-bridge-host`, `rsdesk-helper`, packages NSH `.app` outside MAS sandbox, codesigns)

**Interfaces:**
- Consumes: `ui/` (`Task 11`), `crates/rsdesk-hostd` (`Task 9`), `bridges/macos-host` (`Task 7-8`), `crates/rsdesk-nsh-ext` (`Task 10`)
- Produces: Installable standalone `RSDesk.app` (signed with local `Apple Development` / Developer ID, embedding `rsdesk-hostd`, `rsdesk-bridge-host`, `rsdesk-helper`)

- [ ] **Step 1: Write macOS packaging & unit check for shortcut passthrough & ICE policy enforcement**

Add Swift test asserting `WebRtcConfigurationBuilder.build(policy: .all, ...)` sets `iceTransportPolicy = .all` initially and only switches to `.relay` when explicit `build(policy: .relay, ...)` is called; assert `ShortcutInterceptor` captures `⌘Tab` / `⌘W` / `⌘Space` only when viewer window is key & passthrough enabled.

- [ ] **Step 2: Run test to verify failure**

Run: `swift test --package-path apps/macos`
Expected: FAIL.

- [ ] **Step 3: Implement `apps/macos` Swift sources and `package-macos.sh`**

Wire `WebRTC.xcframework` (official Apple binary release), `VideoToolbox` hardware decode -> `AVSampleBufferDisplayLayer` registered for `rsdesk.video`, `LocalAuthentication` Touch ID gate before Keychain private-key signing, `ShortcutInterceptor`, and `LaunchAgentManager`.

- [ ] **Step 4: Run tests and build standalone `.app`**

Run: `swift test --package-path apps/macos && bash apps/macos/scripts/package-macos.sh`
Expected: `swift test` PASS; `build/RSDesk.app` produced and `codesign --verify --deep --strict` PASS.

---

### Task 13: `apps/ios` — iOS & iPadOS Native Host (`NativeShell.xcframework` + `WebRTC.xcframework`)

**Files:**
- Create: `apps/ios/project.yml` (XcodeGen or `.xcodeproj` configured for `SJYU2X9Z6P` signing identity, iOS/iPadOS `15.0+`)
- Create: `apps/ios/Sources/RSDeskVideoView.swift` (`AVSampleBufferDisplayLayer` `NshComponent`)
- Create: `apps/ios/Sources/DeviceKeyStore.swift` (Secure Enclave P-256 + `LocalAuthentication` Face ID / Touch ID + Keychain host pin)
- Create: `apps/ios/Sources/WebRtcClient.swift` (official `WebRTC.xcframework`, P2P-first → TURN, dual DataChannels, soft keyboard `UITextInput` bridge emitting `text_commit`)
- Create: `apps/ios/Sources/MainViewController.swift` (`NshAppView` embedding compiled `ui/dist/nsh` bundle + `nsh/host` handlers)
- Create: `apps/ios/scripts/build-ios-deps.sh` (runs `cargo xtask ios-embed` in `reference/nsh` + `nsh build ui --release`)
- Test: `apps/ios/Tests/RSDeskIOSTests/DeviceKeyStoreTests.swift`

**Interfaces:**
- Consumes: `ui/` (`Task 11`), `reference/nsh` `NativeShell.xcframework`, `WebRTC.xcframework`
- Produces: Compilable iOS + iPadOS Xcode target signed for `iphoneos` (`Apple Development: ... (SJYU2X9Z6P)`).

- [ ] **Step 1: Build `NativeShell.xcframework` (device slice) and bundle `ui/`**

Run `cargo xtask --manifest-path reference/nsh/Cargo.toml ios-embed --no-catalyst` (adding `aarch64-apple-ios` target if needed) and `nsh build ui --release --out apps/ios/Resources/nsh`.

- [ ] **Step 2: Write unit tests for `DeviceKeyStore` & `WebRtcClient` ICE policy transitions**

Verify P-256 key generation/signing contract and `iceTransportPolicy: .all` vs explicit `.relay` switch only after direct failure.

- [ ] **Step 3: Implement iOS/iPadOS Swift host sources (`RSDeskVideoView`, `DeviceKeyStore`, `WebRtcClient`, `MainViewController`)**

Register `rsdesk.video` on `NshAppView`, bridge `host.call("biometricSign")` / `host.call("scanQr")` / `host.call("attachSession")` via `nsh/host`, wire soft keyboard text commit -> `control` DataChannel `text_commit` (`<= 512` UTF-8 bytes), and configure adaptive `viewport` orientation events (`UIDevice` / `viewWillTransition`) so Mac reshapes the virtual display automatically on rotate.

- [ ] **Step 4: Compile iOS device build (`xcodebuild`)**

Run: `xcodebuild -project apps/ios/RSDesk.xcodeproj -scheme RSDesk -sdk iphoneos -configuration Debug CODE_SIGNING_ALLOWED=YES build`
Expected: Build succeeds (`** BUILD SUCCEEDED **`). *(Note: Simulator build/run requires downloading an iOS Simulator runtime; real device deploy tests on tethered iPhone/iPad.)*

---

### Task 14: `apps/android`, `deploy/coturn` & Final Verification Gate

**Files:**
- Create: `apps/android/settings.gradle.kts`
- Create: `apps/android/app/build.gradle.kts` (`minSdk = 26`, `targetSdk = 35`, `nsh.aar` + official `io.getstream:stream-webrtc-android` or `org.webrtc:google-webrtc`)
- Create: `apps/android/app/src/main/java/dev/rsdesk/app/MainActivity.kt` (`NshView` + `nsh/host` bridge)
- Create: `apps/android/app/src/main/java/dev/rsdesk/app/RsdeskVideoComponent.kt` (`SurfaceView` + `MediaCodec` hardware decode)
- Create: `apps/android/app/src/main/java/dev/rsdesk/app/KeystoreBiometricAuth.kt` (`Android Keystore` StrongBox/TEE P-256 + `BiometricPrompt`, works on GMS-free devices)
- Create: `apps/android/app/src/main/java/dev/rsdesk/app/WebRtcClient.kt` (P2P-first → TURN + dual DataChannels + Chinese IME `text_commit`)
- Create: `apps/android/app/src/test/java/dev/rsdesk/app/WebRtcPolicyTest.kt`
- Create: `deploy/coturn/turnserver.conf`
- Create: `deploy/coturn/docker-compose.yml`
- Create: `scripts/verify-e2e.sh`

**Interfaces:**
- Consumes: `ui/` (`Task 11`), `crates/rsdesk-signal` (`Task 6`), `crates/rsdesk-hostd` (`Task 9`)
- Produces: Complete Android host codebase, deployable `rsdesk-signal` + Coturn compose stack, and reproducible E2E verification script.

- [ ] **Step 1: Author `apps/android` Kotlin host shell + unit test + `deploy/coturn` templates**

Write `KeystoreBiometricAuth.kt` (no Play Services dependency), `RsdeskVideoComponent.kt` (`SurfaceView` registering `"rsdesk.video"`), `WebRtcClient.kt`, `MainActivity.kt`, and `WebRtcPolicyTest.kt`. Write `deploy/coturn/turnserver.conf` (`use-auth-secret`, TLS/DTLS placeholders, `no-multicast-peers`, `no-loopback-peers`) + `docker-compose.yml`.

- [ ] **Step 2: Author `scripts/verify-e2e.sh` verification suite**

Automate reproducible checks:
1. `cargo test --locked` across workspace (`rsdesk-core`, `rsdesk-signal`, `rsdesk-hostd`, `rsdesk-nsh-ext`)
2. `swift test --package-path bridges/macos-host` & `apps/macos`
3. `nsh check ui && nsh test ui`
4. Local macOS loopback session smoke test (`rsdesk-signal` + `rsdesk-hostd` + `RSDesk.app` measuring frame rate `>= 30 fps`, round-trip input latency `< 60 ms`, `2×` HiDPI virtual display mode creation, and `SIGKILL` recovery restoration)
5. Explicitly verify & report local environment dependencies for gated tests: `xcodebuild` iOS device build (`apps/ios`), Coturn relay switch test (requires `turnserver` or Docker), and Android APK build (requires Android SDK/NDK installation).

- [ ] **Step 3: Execute verification suite**

Run: `bash scripts/verify-e2e.sh`
Expected: All locally runnable suites PASS (`0` failures); any skipped environment-gated checks (Android APK without SDK/NDK, Coturn without `turnserver`) clearly printed with exact next install commands.

---

## Self-Review Checklist

- **Spec coverage:** Every section (§2.1–§7) maps to explicit tasks: `rsdesk-core` (Tasks 1–5), `rsdesk-signal` + Coturn (Tasks 6, 14), `bridges/macos-host` (Tasks 7–8), `rsdesk-hostd` (Task 9), `rsdesk-nsh-ext` (Task 10), `ui/` (Task 11), `apps/macos` (Task 12), `apps/ios` (Task 13), `apps/android` (Task 14).
- **Type & signature consistency:** Shared types (`ViewportSpec`, `ControlMessage`, `PointerMessage`, `PlacedWindowRecord`, `SavedDisplayModeRecord`, `DisplayModePlan`, `SessionState`, `ConnectionPath`, `"rsdesk.video"`, `"rsdesk/native"`) use identical names and field bounds across Tasks 1–14.
- **Review Focus coverage:** All 5 high-risk failure modes have dedicated named tests in Tasks 1, 2, 3, 4, and 5.
- **Proportion:** Concise contracts, exact paths, signatures, constants, and verification commands without bloated source-code transcripts.
