# openuu Unified Account, Passkey Zero-Trust Vault & Device Management Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Deliver a UU-Remote-style unified account and cross-platform grouped device management experience backed by `MasterIdentity` zero-trust cryptography, `openuu-server` SQLite persistence, native WebAuthn Passkey + PRF vault sync across macOS/iOS/Android, automatic mutual-trust Mac connections, and instant revocation.

**Architecture:** `MasterIdentity` (Ed25519) serves as the single root of trust (`owner_id` = truncated SHA-256 of `owner_pubkey`). `openuu-server` stores SQLite accounts, WebAuthn credentials, per-credential PRF-wrapped `EncryptedMasterVault` ciphertexts, `DeviceCertificate` records (binding both controller `device_pubkey` and Mac `host_pubkey` under one `device_id`), and monotonic `RevocationEvent` logs, pushing real-time updates over owner-isolated WebSockets. `openuu-hostd` authenticates autonomously as `actor = "host"`, enforces mutual exclusion against legacy 6-digit pairing once account-bound, and requires `RevocationAck` catch-up before accepting any `ConnectHello`. Shared NSH TSX UI renders a desktop/iPad split-pane left grouped sidebar (`我的电脑` + `手机与平板`) and responsive phone lists backed by native macOS/iOS/Android Passkey bridges and explicit non-PRF / recovery-key / QR flows.

**Tech Stack:** Rust 1.97 (edition 2024, `axum`, `rusqlite` bundled, `ed25519-dalek`, `p256`, `aes-gcm`, `hkdf`, `x25519-dalek`, `ciborium`, `tokio-tungstenite`), NSH + TypeScript/TSX (`ui/`), Swift (`ASAuthorizationController`, `LocalAuthentication`, `Security` Keychain on macOS/iOS), Kotlin (`androidx.credentials`, `BiometricPrompt`, `AndroidKeyStore` on Android).

**Spec:** `docs/superpowers/specs/2026-12-04-account-passkey-device-management-design.md`

---

## Global Constraints

- **Workspace & Branch Hygiene:** Never commit onto `feat/ci-and-verify` (PR #1); execute this plan on a fresh feature branch cut from latest `origin/main` (e.g. `feat/account-passkey-devices`). Never modify `reference/nsh` (`git -C reference/nsh status --porcelain` must remain empty).
- **Zero Silent Fallbacks:** Never silently downgrade security or hide Passkey/PRF/domain failures. When Passkey or PRF is unavailable, or when an Apple app's compiled Associated Domain does not match server `rp_id`, surface explicit user-facing recovery-key autofill or QR enrollment choices.
- **Zero Server Plaintext Private Keys:** `openuu-server` APIs, logs, and SQLite tables must never receive or store plaintext `MasterIdentity` seeds.
- **Pure-Rust Server & Core Dependencies:** New crates in `Cargo.toml` (`aes-gcm`, `hkdf`, `x25519-dalek`, `ciborium`, `hex`, `uuid`) must remain pure Rust with no extra C system library dependencies so `deploy/coturn/Dockerfile.signal` and cross-platform CI builds stay clean.
- **OS Compatibility Floor:** Preserve v1 minimums (`macOS 14+`, `iOS 15+`, `Android 8+ / API 26+`), supporting recovery-key-only account creation and login on devices lacking Passkey/GMS.
- **Passkey Env-Only Server Config:** Configure `OPENUU_DATA_DIR`, `OPENUU_RP_ID`, `OPENUU_RP_ORIGINS`, `OPENUU_APPLE_APP_IDS`, `OPENUU_ANDROID_PACKAGE_NAME`, `OPENUU_ANDROID_CERT_SHA256`, and `OPENUU_ALLOW_LEGACY_MODE` (default `0`) purely via environment variables; never hardcode domains or Team IDs.
- **Clean End-User Chinese UI Copy:** Frontend strings must speak to end users only (e.g., `通行密钥`, `恢复密钥`, `我的电脑`, `手机与平板`, `移除设备`, `本机`) and must never expose internal engineering jargon (`PRF`, `Ed25519`, `SQLite`, `WebAuthn`, `RP ID`, `AASA`, `fallback`, `WebRTC`, `QuickJS`, `ICE`).
- **Mutual Exclusion on Account-Bound Macs:** Once `host_account_binding` exists in `openuu.sqlite`, `openuu-hostd` disables legacy 6-digit pairing (`account_mode_active`) and rejects uncertified `ConnectHello` (`account_cert_required`).

---

## Review Focus

1. **Legacy-bypass & self-wipe on revocation:** A revoked device trying to reconnect via a pre-upgrade legacy `ConnectHello` or cached session token must be rejected (`account_cert_required` / `device_revoked`), any active WebRTC session on `openuu-hostd` must abort and restore display/windows, and the revoked client must immediately wipe local `MasterIdentity`, `DeviceCertificate`, session token, and subkey (pinned in Tasks 3, 5, 7, 9, 10).
2. **Offline Mac reconnect race against a newly revoked device:** When a sleeping Mac reconnects to `openuu-server`, the server must withhold forwarding any `ConnectHello` until the host verifies `DeviceDirectorySnapshot.revocations` and returns a matching `RevocationAck` (pinned in Tasks 3 and 5).
3. **Concurrent device revocations colliding on `RevocationEvent.seq`:** Two devices revoking different targets simultaneously must trigger `409 Conflict` with missing signed events + updated `next_seq` so the losing client verifies the delta and re-signs cleanly instead of dropping a revocation or reporting false success (pinned in Tasks 2, 3, 6).
4. **Android assertion-time PRF & non-PRF / domain-mismatch handling:** Android Credential Manager returning `prf.enabled = true` without `prf.results.first` at registration must run the explicit confirmation assertion to wrap the vault rather than misclassifying the device as non-PRF; truly non-PRF, GMS-free, or mismatched-domain Apple devices must explicitly present recovery-key / QR paths (pinned in Tasks 7, 9, 10).
5. **Compromised `openuu-server` forging certificates or swapping `host_pubkey_b64`:** Controllers must verify every host's `DeviceCertificate` against the locally held `owner_pubkey` before connecting, and hosts must reject any forged `DeviceCertificate` or `RevocationEvent` (pinned in Tasks 1, 5, 6).

---

## Phase 1: Cryptographic Identity Core & Account/Passkey Signaling Server

### Task 1: Core Account Cryptography, Certificates, Encrypted Vault & v2 Signal Protocol

**Files:**
- Modify: `Cargo.toml:16-36`
- Modify: `crates/openuu-core/Cargo.toml:9-20`
- Modify: `crates/openuu-core/src/lib.rs:1-6`
- Create: `crates/openuu-core/src/account.rs`
- Modify: `crates/openuu-core/src/protocol.rs:59-131`

**Interfaces:**
- Consumes: `openuu_core::auth::{MasterIdentity, DeviceSubkeyVerifyingKey, AuthError}` and `openuu_core::protocol::DevicePlatform`.
- Produces:
  - `openuu_core::account::{WEBAUTHN_PRF_EVAL_FIRST, OwnerId, DeviceCapabilities, DeviceCertificate, RevocationEvent, EncryptedMasterVault, QrEnrollmentEnvelope, AccountError}`
  - `OwnerId::from_owner_pubkey(pubkey: &[u8; 32]) -> Self` (32-char lowercase hex of `SHA-256("openuu-owner-v1:" || pubkey)[..16]`; `short_display(&self) -> String` e.g. `8F3A·92C1`)
  - `DeviceCertificate::sign(master: &MasterIdentity, params: DeviceCertParams) -> Self` and `DeviceCertificate::verify(&self, expected_owner_pubkey: &[u8; 32]) -> Result<(), AccountError>`
  - `RevocationEvent::sign(master: &MasterIdentity, seq: u64, revoked_device_id: String, revoked_at_unix: i64) -> Self` and `RevocationEvent::verify(&self, expected_owner_pubkey: &[u8; 32]) -> Result<(), AccountError>`
  - `EncryptedMasterVault::seal(master_seed: &[u8; 32], owner_pubkey: &[u8; 32], cred_id: &[u8], prf_output_first: &[u8; 32], hkdf_salt: [u8; 32], nonce: [u8; 12]) -> Result<Self, AccountError>` and `EncryptedMasterVault::open(&self, owner_pubkey: &[u8; 32], cred_id: &[u8], prf_output_first: &[u8; 32]) -> Result<[u8; 32], AccountError>`
  - `QrEnrollmentEnvelope::seal(master_seed: &[u8; 32], peer_x25519_pub: &[u8; 32]) -> Result<Self, AccountError>` and `QrEnrollmentEnvelope::open(&self, local_x25519_secret: &[u8; 32]) -> Result<[u8; 32], AccountError>`
  - `openuu_core::protocol::{DeviceActor, DirectoryDeviceSummary, SignalMessage::{AuthSession, DeviceDirectorySnapshot, RevocationAck, DevicePresenceChanged, DeviceRenamed, RevocationSync}}` plus optional `device_cert_json: Option<String>` and `known_revocation_seq: Option<u64>` on `SignalMessage::ConnectHello` (with `#[serde(default, skip_serializing_if = "Option::is_none")]`).

- [ ] **Step 1: Add pure-Rust workspace dependencies (`aes-gcm`, `hkdf`, `x25519-dalek`, `ciborium`, `hex`, `uuid`) to `Cargo.toml` and `crates/openuu-core/Cargo.toml`**

  Add `aes-gcm = "0.10"`, `hkdf = "0.12"`, `x25519-dalek = { version = "2", features = ["static_secrets"] }`, `ciborium = "0.2"`, `hex = "0.4"`, `uuid = { version = "1", features = ["v4"] }` under `[workspace.dependencies]` in `Cargo.toml`, and reference `aes-gcm`, `hkdf`, `x25519-dalek`, `hex` in `crates/openuu-core/Cargo.toml`.

- [ ] **Step 2: Write failing unit tests in `crates/openuu-core/src/account.rs` and `crates/openuu-core/src/protocol.rs`**

  ```rust
  #[test]
  fn device_certificate_and_revocation_reject_forged_owner_or_swapped_host_key() {
      let owner = MasterIdentity::generate();
      let attacker = MasterIdentity::generate();
      let host_pk = [9u8; 32];
      let mut cert = DeviceCertificate::sign(
          &owner,
          DeviceCertParams {
              cert_version: 1,
              device_id: "dev_mac_1".into(),
              device_pubkey: DeviceSubkeyVerifyingKey::Ed25519([3u8; 32]),
              host_pubkey_b64: Some(STANDARD.encode(host_pk)),
              platform: DevicePlatform::MacOs,
              capabilities: DeviceCapabilities { can_be_controlled: true, can_control: true },
              issued_at_unix: 1_733_280_000,
          },
      );
      cert.verify(&owner.public_key_bytes()).unwrap();
      assert_eq!(cert.verify(&attacker.public_key_bytes()), Err(AccountError::OwnerKeyMismatch));

      // Compromised signal server swapping host_pubkey_b64 must fail verification (Review Focus #5)
      cert.host_pubkey_b64 = Some(STANDARD.encode([8u8; 32]));
      assert_eq!(cert.verify(&owner.public_key_bytes()), Err(AccountError::InvalidSignature));

      let rev = RevocationEvent::sign(&owner, 1, "dev_lost".into(), 1_733_280_100);
      rev.verify(&owner.public_key_bytes()).unwrap();
      assert_eq!(rev.verify(&attacker.public_key_bytes()), Err(AccountError::OwnerKeyMismatch));
  }

  #[test]
  fn encrypted_master_vault_uses_fixed_prf_eval_constant_and_binds_cred_id_aad() {
      let expected_eval: [u8; 32] = Sha256::digest(b"openuu-v2-webauthn-prf-eval-v1").into();
      assert_eq!(WEBAUTHN_PRF_EVAL_FIRST, expected_eval);

      let owner = MasterIdentity::generate();
      let seed = owner.seed_bytes();
      let vault = EncryptedMasterVault::seal(
          &seed, &owner.public_key_bytes(), b"cred-icloud-1", &[0x42u8; 32], [0x11u8; 32], [0x22u8; 12]
      ).unwrap();
      let opened = vault.open(&owner.public_key_bytes(), b"cred-icloud-1", &[0x42u8; 32]).unwrap();
      assert_eq!(opened, seed);
      assert_eq!(
          vault.open(&owner.public_key_bytes(), b"cred-other", &[0x42u8; 32]),
          Err(AccountError::VaultDecryptFailed)
      );
      assert_eq!(
          vault.open(&owner.public_key_bytes(), b"cred-icloud-1", &[0x99u8; 32]),
          Err(AccountError::VaultDecryptFailed)
      );
  }

  #[test]
  fn qr_enrollment_envelope_roundtrips_e2e_without_plaintext_exposure() {
      let secret = [0x55u8; 32];
      let pub_key = x25519_public_from_secret(&secret);
      let master = MasterIdentity::generate();
      let env = QrEnrollmentEnvelope::seal(&master.seed_bytes(), &pub_key).unwrap();
      assert_eq!(env.open(&secret).unwrap(), master.seed_bytes());
      assert_eq!(env.open(&[0x66u8; 32]), Err(AccountError::VaultDecryptFailed));
  }
  ```
  Also add a protocol test `signal_v2_messages_and_legacy_connect_hello_roundtrip` verifying both legacy `ConnectHello` JSON (without `device_cert_json`) and v2 `AuthSession` / `DeviceDirectorySnapshot` / `RevocationAck` / `RevocationSync` / `DevicePresenceChanged` / `DeviceRenamed` serialize/deserialize cleanly.

- [ ] **Step 3: Run tests to verify RED**

  Run: `cargo test -p openuu-core`
  Expected: FAIL with missing `account` module and undefined v2 `SignalMessage` variants.

- [ ] **Step 4: Implement `crates/openuu-core/src/account.rs`, expose `pub mod account;` in `lib.rs`, add `MasterIdentity::seed_bytes(&self) -> [u8; 32]` in `auth.rs`, and extend `SignalMessage` in `protocol.rs`**

  Use deterministic length-prefixed canonical byte transcripts for signing (`openuu-v2-device-cert:` and `openuu-v2-revoke:`), HKDF-SHA256 (`info = b"openuu-v2-vault-wrap"`) + AES-256-GCM (`aad = b"openuu-v2-vault-aad:" || owner_pubkey || cred_id`) for `EncryptedMasterVault`, and ephemeral X25519 + HKDF-SHA256 + AES-256-GCM for `QrEnrollmentEnvelope`. Keep `ConnectHello`'s new fields optional with `#[serde(default, skip_serializing_if = "Option::is_none")]` so existing tests remain wire-compatible.

- [ ] **Step 5: Run tests to verify GREEN**

  Run: `cargo test -p openuu-core`
  Expected: PASS with all existing + new `account` and `protocol` tests green.

- [ ] **Step 6: Commit**

  ```bash
  git add Cargo.toml Cargo.lock crates/openuu-core/
  git commit -m "feat(core): add zero-trust account certificates, PRF vault, and v2 signal types"
  ```

---

### Task 2: `openuu-server` SQLite Persistent Account Directory & Pure-Rust WebAuthn Verifier

**Files:**
- Modify: `crates/openuu-server/Cargo.toml:9-23`
- Create: `crates/openuu-server/src/storage.rs`
- Create: `crates/openuu-server/src/webauthn.rs`

**Interfaces:**
- Consumes: `openuu_core::account::{OwnerId, DeviceCertificate, RevocationEvent, EncryptedMasterVault}` and `rusqlite` / `ciborium` / `p256` / `ed25519_dalek`.
- Produces:
  - `SignalStorage::open(path: &Path) -> anyhow::Result<Self>` and `SignalStorage::open_in_memory() -> anyhow::Result<Self>`
  - `SignalStorage::{upsert_account, get_account, insert_passkey, get_passkey, list_passkeys, update_passkey_usage, delete_passkey, upsert_vault_wrap, get_vault_wrap, enroll_device, list_devices, get_device, update_device_meta, touch_device_seen, start_revocation, finish_revocation, list_revocations_since}`
  - `RevocationStartInfo { next_seq: u64, missing_events: Vec<RevocationEvent> }` and `RevocationConflictError { next_seq: u64, missing_events: Vec<RevocationEvent> }`
  - `WebAuthnConfig { rp_id: Option<String>, rp_origins: Vec<String>, apple_app_ids: Vec<String>, android_package_name: String, android_cert_sha256: Vec<String> }`
  - `WebAuthnVerifier::{new, is_enabled, build_aasa_json, build_assetlinks_json, verify_registration, verify_assertion}` returning `VerifiedRegistration { cred_id: Vec<u8>, public_key_cose: Vec<u8>, sign_count: u32 }` and `VerifiedAssertion { cred_id: Vec<u8>, sign_count: u32 }`.

- [ ] **Step 1: Add `rusqlite`, `ciborium`, `p256`, `ed25519-dalek`, `sha2`, `hex`, `uuid` (all `.workspace = true`) to `crates/openuu-server/Cargo.toml`**

- [ ] **Step 2: Write failing unit tests in `crates/openuu-server/src/storage.rs` and `crates/openuu-server/src/webauthn.rs`**

  ```rust
  #[test]
  fn storage_enforces_monotonic_cert_version_blocks_revoked_reenroll_and_cas_revocation_seq() {
      let store = SignalStorage::open_in_memory().unwrap();
      let owner = MasterIdentity::generate();
      let owner_id = OwnerId::from_owner_pubkey(&owner.public_key_bytes());
      store.upsert_account(&owner_id, &owner.public_key_bytes(), "我的账户", 100).unwrap();

      // Enroll Mac v1 (controller-only), then upgrade to v2 with host_pubkey_b64
      let cert_v1 = make_mac_cert(&owner, "dev_mac", 1, None);
      store.enroll_device(&owner_id, "MacBook", &cert_v1, 100).unwrap();
      let cert_v2 = make_mac_cert(&owner, "dev_mac", 2, Some([7u8; 32]));
      store.enroll_device(&owner_id, "MacBook", &cert_v2, 105).unwrap();
      // Downgrade cert_version must fail
      assert!(store.enroll_device(&owner_id, "MacBook", &cert_v1, 106).is_err());

      // Two-step CAS revocation conflict (Review Focus #3)
      let start_a = store.start_revocation(&owner_id, 0).unwrap();
      let start_b = store.start_revocation(&owner_id, 0).unwrap();
      assert_eq!(start_a.next_seq, 1);
      assert_eq!(start_b.next_seq, 1);
      let ev_a = RevocationEvent::sign(&owner, 1, "dev_mac".into(), 110);
      let ev_b = RevocationEvent::sign(&owner, 1, "dev_phone".into(), 111);
      store.finish_revocation(&owner_id, &ev_a).unwrap();
      let conflict = store.finish_revocation(&owner_id, &ev_b).unwrap_err();
      assert_eq!(conflict.next_seq, 2);
      assert_eq!(conflict.missing_events, vec![ev_a]);

      // Re-enrolling revoked device_id even with higher cert_version must fail
      let cert_v3 = make_mac_cert(&owner, "dev_mac", 3, Some([7u8; 32]));
      assert!(store.enroll_device(&owner_id, "MacBook", &cert_v3, 120).is_err());
  }

  #[test]
  fn webauthn_verifier_validates_es256_registration_and_assertion_and_renders_well_known() {
      // Synthesize a real P-256 COSE key + attestationObject + clientDataJSON + authenticatorData,
      // verify registration succeeds, verify assertion succeeds, and verify wrong RP ID hash,
      // wrong origin, or tampered signature fails. Also assert AASA contains TEAM.dev.openuu.app
      // and assetlinks.json contains delegate_permission/common.get_login_creds.
  }
  ```

- [ ] **Step 3: Run tests to verify RED**

  Run: `cargo test -p openuu-server storage webauthn`
  Expected: FAIL because `storage.rs` and `webauthn.rs` do not exist yet.

- [ ] **Step 4: Implement `crates/openuu-server/src/storage.rs` and `crates/openuu-server/src/webauthn.rs`**

  - `storage.rs`: Create exact 5 tables from Spec §5.3.2 (`accounts`, `passkey_credentials`, `account_vault_wraps`, `devices` with `sharing_enabled` & `cert_version`, `revocations`), WAL mode, `PRAGMA foreign_keys = ON`, mutex-guarded `Connection` wrapped for async use. In `finish_revocation`, verify `event.verify(&account.owner_pubkey)` AND enforce `event.seq == current_max_seq + 1` inside an `IMMEDIATE` SQLite transaction; on mismatch return `RevocationConflictError { next_seq: current_max_seq + 1, missing_events }`.
  - `webauthn.rs`: Parse `clientDataJSON` (check `type`, exact `challenge`, allowed `origin`), parse `authData` (check `SHA-256(rp_id)`, UP bit `0x01`), extract attested credential data + COSE key (`ES256` alg `-7` via `p256`, `EdDSA` alg `-8` via `ed25519-dalek`), verify assertion signature over `authData || SHA-256(clientDataJSON)`, and enforce sign_count progression when non-zero. Render `.well-known/apple-app-site-association` and `.well-known/assetlinks.json` from `WebAuthnConfig`.

- [ ] **Step 5: Run tests to verify GREEN**

  Run: `cargo test -p openuu-server`
  Expected: PASS for all storage, webauthn, and existing `signal_flow` tests.

- [ ] **Step 6: Commit**

  ```bash
  git add crates/openuu-server/
  git commit -m "feat(signal): add SQLite account directory storage and pure-Rust WebAuthn verifier"
  ```

---

### Task 3: `openuu-server` Account/Passkey/Device REST API & Owner-Isolated Real-Time WebSocket

**Files:**
- Create: `crates/openuu-server/src/account_api.rs`
- Modify: `crates/openuu-server/src/lib.rs:1-377`
- Modify: `crates/openuu-server/src/main.rs:1-41`
- Modify: `deploy/coturn/Dockerfile.signal:1-12`
- Create: `crates/openuu-server/tests/account_flow.rs`

**Interfaces:**
- Consumes: `SignalStorage`, `WebAuthnVerifier`, `openuu_core::account::*`, `openuu_core::protocol::SignalMessage`.
- Produces:
  - `SignalConfig` extended with `data_dir: Option<PathBuf>`, `webauthn: WebAuthnConfig`, `allow_legacy_mode: bool` (default `false`; tests can opt into legacy mode explicitly).
  - HTTP routes in `build_router`:
    - `GET /.well-known/apple-app-site-association`, `GET /.well-known/assetlinks.json`, `GET /v2/server-info`
    - `POST /v2/auth/passkey/register/start|finish`, `POST /v2/auth/passkey/vault`, `POST /v2/auth/passkey/login/start|finish`
    - `POST /v2/auth/recovery/challenge|verify` (supports `create_if_missing: true` for recovery-key-only account creation)
    - `POST /v2/auth/device/challenge|verify` (`actor: "controller" | "host"`, returns `403 device_revoked` if revoked)
    - `GET /v2/account/passkeys`, `DELETE /v2/account/passkeys/{cred_id}`
    - `GET /v2/devices`, `POST /v2/devices/enroll`, `PATCH /v2/devices/{device_id}` (validates 1–40 char `display_name` and optional `sharing_enabled`), `POST /v2/devices/{device_id}/revoke/start|finish` (returns `409 Conflict` with missing delta on seq race)
    - `POST /v2/enroll-qr/slot` & `GET /v2/enroll-qr/slot/{slot_id}` (120s TTL single-use opaque ciphertext relay for QR device enrollment; server never sees plaintext)
    - `GET /v1/ice-config` updated to accept `Authorization: Bearer <session_token>` (owner-scoped account mode) while preserving query-based access only when `allow_legacy_mode == true`
  - Owner-isolated `/ws` hub with `AuthSession`, `DeviceDirectorySnapshot`, mandatory host `RevocationAck` gate withholding `ConnectHello` until `applied_seq >= max_revocation_seq`, live `DevicePresenceChanged`/`DeviceRenamed`/`RevocationSync` broadcasts, and immediate `device_revoked` close on revoked target.

- [ ] **Step 1: Write failing end-to-end HTTP + WebSocket integration tests in `crates/openuu-server/tests/account_flow.rs`**

  Cover these 6 explicit scenarios:
  1. `recovery_key_creates_account_enrolls_mac_and_phone_and_streams_presence_and_rename`
  2. `passkey_register_vault_wrap_and_login_returns_ciphertext_and_isolates_accounts` (two owners on same server cannot see each other's devices or forward `ConnectHello` cross-owner)
  3. `host_reconnect_withholds_connect_hello_until_revocation_ack_matches_max_seq` (Review Focus #2)
  4. `concurrent_revoke_returns_409_delta_and_revoked_device_ws_is_kicked_with_device_revoked` (Review Focus #1 & #3)
  5. `legacy_hosts_endpoint_is_disabled_by_default_and_isolated_when_enabled` (default `allow_legacy_mode: false` returns `404` on `/v1/hosts` and rejects unauthenticated `/ws` `RegisterHost`)
  6. `well_known_aasa_assetlinks_and_server_info_reflect_env_config` (returns `503 passkey_not_configured` when `rp_id` is unset).

- [ ] **Step 2: Run integration tests to verify RED**

  Run: `cargo test -p openuu-server --test account_flow`
  Expected: FAIL because `/v2/*` routes and `AuthSession` handling do not exist yet.

- [ ] **Step 3: Implement `crates/openuu-server/src/account_api.rs`, update `lib.rs`, `main.rs`, and `deploy/coturn/Dockerfile.signal`**

  - Maintain short-lived HMAC-signed or in-memory random bearer session tokens scoped to `(owner_id, device_id_opt, actor, master_verified)` with TTL cleanup.
  - Keep existing `crates/openuu-server/tests/signal_flow.rs` passing by setting `allow_legacy_mode: true` in that legacy test fixture while keeping production default `OPENUU_ALLOW_LEGACY_MODE=0`.
  - In `Dockerfile.signal`, create `/data` directory, set `ENV OPENUU_DATA_DIR=/data`, and declare `VOLUME ["/data"]`.

- [ ] **Step 4: Run full `openuu-server` test suite to verify GREEN**

  Run: `cargo test -p openuu-server`
  Expected: PASS for both `signal_flow` and all 6 `account_flow` tests + unit tests.

- [ ] **Step 5: Commit**

  ```bash
  git add crates/openuu-server/ deploy/coturn/Dockerfile.signal
  git commit -m "feat(signal): add v2 account/Passkey REST API and owner-isolated WS directory hub"
  ```

---

## Phase 2: `openuu-hostd` Account Binding, Zero-QR Auto-Trust & Instant Revocation

### Task 4: `openuu-core` Ledger Account Tables & `openuu-hostd` Account Binding / IPC Mutual Exclusion

**Files:**
- Modify: `crates/openuu-core/src/ledger.rs:129-260`
- Modify: `crates/openuu-hostd/src/runtime.rs:16-223`
- Modify: `crates/openuu-hostd/src/main.rs:11-74`
- Modify: `crates/openuu-hostd/src/lib.rs:112-165`

**Interfaces:**
- Consumes: `openuu_core::account::{OwnerId, DeviceCertificate, RevocationEvent}`.
- Produces:
  - `openuu_core::ledger::{HostAccountBinding, LedgerStore::{get_host_account_binding, bind_host_account_clearing_legacy, unbind_host_account, set_host_sharing_enabled, update_host_display_name, apply_revocation_events, list_revocation_events, max_revocation_seq, is_account_device_revoked}}`
  - `openuu_hostd::runtime::ControlSocketRequest::{BindAccount, UpdateHostName, SetSharingEnabled, SyncRevocations, UnbindAccount}` and `HostStatusPayload` extended with `account_bound: bool`, `owner_id: Option<String>`, `sharing_enabled: bool`, `device_id: String`, `legacy_trusted_count: usize`.
  - `HostDaemon::account_reload_notify: Arc<Notify>` triggered on `BindAccount` / `UnbindAccount` / `SetSharingEnabled` / `UpdateHostName` so the signaling loop immediately reconnects or broadcasts state.

- [ ] **Step 1: Write failing tests in `crates/openuu-core/src/ledger.rs` and `crates/openuu-hostd/tests/daemon_lifecycle.rs`**

  ```rust
  #[test]
  fn binding_host_account_clears_legacy_trusted_devices_and_tracks_monotonic_revocations() {
      let store = LedgerStore::open_in_memory().unwrap();
      store.upsert_trusted_device(&make_legacy_device("old-iphone")).unwrap();
      assert_eq!(store.list_trusted_devices().unwrap().len(), 1);

      let owner = MasterIdentity::generate();
      let binding = make_binding(&owner, "dev_mac_1");
      store.bind_host_account_clearing_legacy(&binding).unwrap();
      assert!(store.list_trusted_devices().unwrap().is_empty());
      assert_eq!(store.get_host_account_binding().unwrap().unwrap().device_id, "dev_mac_1");

      let ev1 = RevocationEvent::sign(&owner, 1, "dev_lost".into(), 200);
      assert_eq!(store.apply_revocation_events(&owner.public_key_bytes(), &[ev1]).unwrap(), 1);
      assert!(store.is_account_device_revoked("dev_lost").unwrap());
      assert_eq!(store.max_revocation_seq().unwrap(), 1);
  }
  ```
  Also add a daemon IPC test asserting that once `BindAccount` succeeds, `ControlSocketRequest::StartPairing` returns `ControlSocketResponse::Error { error: "account_mode_active" }`.

- [ ] **Step 2: Run tests to verify RED**

  Run: `cargo test -p openuu-core ledger && cargo test -p openuu-hostd --test daemon_lifecycle`
  Expected: FAIL with missing ledger methods and IPC variants.

- [ ] **Step 3: Implement ledger account tables & `openuu-hostd` IPC + persisted binding loader**

  - In `ledger.rs`, add `host_account_binding` (single-row `id = 1 CHECK (id = 1)`) and `revocation_events (seq INT PRIMARY KEY, revoked_device_id TEXT NOT NULL, event_json TEXT NOT NULL)`. `bind_host_account_clearing_legacy` runs in one transaction deleting legacy `trusted_devices` rows and upserting `host_account_binding`.
  - In `runtime.rs`, handle `BindAccount` (verifies `DeviceCertificate` signature and that `cert.host_pubkey_b64` matches `daemon.identity.public_key_bytes()` before saving!), `UpdateHostName`, `SetSharingEnabled`, `SyncRevocations`, `UnbindAccount`, and guard `StartPairing` when bound.
  - In `main.rs`, read persisted `host_account_binding` on startup unless explicitly overridden by `OPENUU_FORCE_LEGACY_ENV=1`.

- [ ] **Step 4: Run tests to verify GREEN**

  Run: `cargo test -p openuu-core && cargo test -p openuu-hostd --test daemon_lifecycle`
  Expected: PASS.

- [ ] **Step 5: Commit**

  ```bash
  git add crates/openuu-core/src/ledger.rs crates/openuu-hostd/
  git commit -m "feat(hostd): persist account binding, IPC controls, and disable legacy pairing when bound"
  ```

---

### Task 5: `openuu-hostd` Autonomous `actor="host"` Auth, Zero-QR Certificate Handshake & Instant Revocation Abort

**Files:**
- Modify: `crates/openuu-hostd/src/webrtc_peer.rs:143-460`
- Create: `crates/openuu-hostd/tests/account_host_flow.rs`

**Interfaces:**
- Consumes: `openuu-server` `/v2/auth/device/challenge|verify` (`actor = "host"`), `SignalMessage::{AuthSession, DeviceDirectorySnapshot, RevocationAck, RevocationSync, ConnectHello}`.
- Produces: Account-mode signaling loop in `run_signaling_loop` that:
  1. Authenticates autonomously via `HostIdentity` (`actor = "host"`), opens `/ws` with `AuthSession { session_token, device_id, actor: Host, last_revocation_seq }`, and waits for `DeviceDirectorySnapshot` → verifies & persists revocations → emits `RevocationAck { applied_seq }` before accepting any `ConnectHello`.
  2. Verifies `ConnectHello.device_cert_json` against bound `owner_pubkey` (rejects missing cert with `account_cert_required`, forged cert with `invalid_device_cert`, disabled sharing with `sharing_disabled`, revoked device with `device_revoked`).
  3. On `RevocationSync`, verifies signatures, persists revocations, aborts any matching active controller session via `session_abort_notify`, and triggers `end_session_and_restore()`.

- [ ] **Step 1: Write failing integration tests in `crates/openuu-hostd/tests/account_host_flow.rs`**

  Spin up a real in-process `openuu-server` (SQLite in-memory, `allow_legacy_mode: false`) + real `HostDaemon` with `MockSystemBridge` and test:
  1. `account_bound_host_authenticates_autonomously_and_accepts_certified_controller_without_qr` (new device with valid `DeviceCertificate` completes `ConnectHello` → `ConnectChallenge` → `ConnectResponse` without prior 6-digit pairing).
  2. `account_bound_host_rejects_uncertified_legacy_connect_and_forged_cert` (Review Focus #1 & #5: missing cert → `account_cert_required`; cert signed by wrong master → `invalid_device_cert`).
  3. `host_respects_sharing_disabled_toggle_and_rejects_with_sharing_disabled`.
  4. `live_revocation_sync_aborts_active_session_and_restores_windows` (Review Focus #1).
  5. `offline_host_reconnect_applies_missed_revocation_before_accepting_connect_hello` (Review Focus #2).

- [ ] **Step 2: Run integration tests to verify RED**

  Run: `cargo test -p openuu-hostd --test account_host_flow`
  Expected: FAIL because `run_signaling_loop` only implements legacy `RegisterHost` and `trusted_devices` lookup.

- [ ] **Step 3: Implement account-mode signaling loop in `crates/openuu-hostd/src/webrtc_peer.rs`**

  - Add `authenticate_host_session(signal_url, device_id, &HostIdentity)` calling `/v2/auth/device/challenge` and `/verify` with `actor: "host"`.
  - Add `select!` branch for `daemon.account_reload_notify` so `BindAccount`/`UnbindAccount`/`SetSharingEnabled` trigger immediate reconnect or `PATCH /v2/devices/{id}` presence update.
  - Enforce `snapshot_synced: bool` gate before accepting `ConnectHello`; fetch ICE config using the host's bearer token on `/v1/ice-config`.

- [ ] **Step 4: Run full workspace Rust tests to verify GREEN**

  Run: `cargo test --workspace`
  Expected: PASS across `openuu-core`, `openuu-server`, and `openuu-hostd`.

- [ ] **Step 5: Commit**

  ```bash
  git add crates/openuu-hostd/
  git commit -m "feat(hostd): add autonomous host auth, zero-QR certificate verification, and revocation abort"
  ```

---

## Phase 3: Rust Account Client Bridge & Cross-Platform Grouped-Sidebar Device Management UI

### Task 6: `openuu-nsh-ext` Native Account Client, Local Persistence, WS Directory Stream & Host Cert Pinning

**Files:**
- Modify: `crates/openuu-nsh-ext/Cargo.toml:12-36`
- Create: `crates/openuu-nsh-ext/src/account_client.rs`
- Modify: `crates/openuu-nsh-ext/src/client.rs:40-150`
- Modify: `crates/openuu-nsh-ext/src/lib.rs:48-150`
- Create: `crates/openuu-nsh-ext/tests/account_client_flow.rs`

**Interfaces:**
- Consumes: `openuu_core::account::*`, `openuu-server` `/v2/*` REST + `/ws`, `host_ipc::call_hostd`.
- Produces:
  - `#[module] pub struct OpenuuAccount` exported under `openuu/native` with methods:
    - `load_local_state() -> Result<String, String>` (returns cached account, device_id, server_url, cached grouped devices snapshot)
    - `probe_server_info(signal_url: String) -> Result<String, String>`
    - `register_with_recovery_key(signal_url: String, device_name: String, recovery_secret_opt: String) -> Result<String, String>` (empty secret generates fresh `MasterIdentity` and returns `{ recoverySecret, state }`)
    - `login_with_recovery_key(signal_url: String, device_name: String, recovery_secret: String) -> Result<String, String>`
    - `complete_passkey_register(params_json: String) -> Result<String, String>` & `complete_passkey_login(params_json: String) -> Result<String, String>`
    - `unlock_vault_with_prf(cred_id_b64: String, prf_output_b64: String, vault_json: String) -> Result<String, String>`
    - `create_qr_enrollment_session() -> Result<String, String>` & `join_via_qr_enrollment(qr_uri: String, device_name: String) -> Result<String, String>`
    - `enable_local_mac_sharing(enabled: bool) -> Result<String, String>` (upgrades `cert_version` with `hostd` `host_pubkey_b64` if needed, calls `POST /v2/devices/enroll`, sends `BindAccount`/`SetSharingEnabled` to `hostd.sock`)
    - `rename_device(device_id: String, new_name: String) -> Result<String, String>`
    - `revoke_device(device_id: String) -> Result<String, String>` (two-step CAS with `409 Conflict` delta verify + single automatic retry)
    - `list_passkeys() -> Result<String, String>` & `delete_passkey(cred_id_b64: String) -> Result<bool, String>`
    - `sign_out_local_device() -> Result<bool, String>` (unbinds `hostd` if Mac + wipes local account state)
    - `export_recovery_secret() -> Result<String, String>` (biometric-gated)
    - `verify_host_cert_and_extract_pubkey(device_cert_json: String) -> Result<String, String>` (Review Focus #5)
  - `#[class] pub struct AccountDirectorySession` with `connect()` / `disconnect()` / `next_event() -> Result<String, String>` streaming `snapshot`, `presence`, `renamed`, `revoked_self` (after wiping local disk state!), and `connection_state` (`connected` | `reconnecting`).
  - `OpenuuSession::configure` extended to accept optional `device_cert_json` and `known_revocation_seq` so `ConnectHello` carries the signed certificate.

- [ ] **Step 1: Add `uuid = { version = "1", features = ["v4"] }` and `hex = "0.4"` directly to `crates/openuu-nsh-ext/Cargo.toml` (standalone crate workspace, do not use `.workspace = true`) and write failing tests in `crates/openuu-nsh-ext/tests/account_client_flow.rs`**

  Test against a real in-process `openuu-server`:
  1. `account_client_registers_enrolls_renames_streams_presence_and_verifies_host_cert` (also asserts tampered `host_pubkey_b64` in `device_cert_json` is rejected by `verify_host_cert_and_extract_pubkey` — Review Focus #5).
  2. `account_client_revoke_retries_on_409_conflict_and_revoked_peer_wipes_local_state` (Review Focus #1 & #3: after revocation, peer's local `account_state.json` and cached seed file are deleted on disk).
  3. `qr_enrollment_transfers_master_identity_e2e_encrypted_and_enrolls_new_device`.

- [ ] **Step 2: Run tests to verify RED**

  Run: `cargo test --manifest-path crates/openuu-nsh-ext/Cargo.toml --test account_client_flow`
  Expected: FAIL with missing `account_client` module.

- [ ] **Step 3: Implement `crates/openuu-nsh-ext/src/account_client.rs`, wire `OpenuuAccount` & `AccountDirectorySession` in `lib.rs`, and pass `device_cert_json` in `client.rs`**

  - Store non-sensitive account metadata + cached device snapshot in `<data_dir>/account_state.json` (mode `0600`) and protect `MasterIdentity` seed via macOS Keychain FFI (`mac_ffi`) on macOS (or mode `0600` isolated test dir when `OPENUU_DATA_DIR` is overridden in headless tests, never silently downgrading in production builds without explicit test env).
  - Always call `wipe_local_account_files()` immediately before emitting `revoked_self` event.

- [ ] **Step 4: Run `openuu-nsh-ext` tests to verify GREEN**

  Run: `cargo test --manifest-path crates/openuu-nsh-ext/Cargo.toml`
  Expected: PASS for `exports`, unit tests, and `account_client_flow`.

- [ ] **Step 5: Commit**

  ```bash
  git add crates/openuu-nsh-ext/
  git commit -m "feat(nsh-ext): add OpenuuAccount client, WS directory stream, and host cert verification"
  ```

---

### Task 7: Shared UI Account Store, Bridge Extensions, Auth Screen & Account Security Screen (`ui/`)

**Files:**
- Modify: `ui/src/state/bridge.ts:1-390`
- Create: `ui/src/state/accountStore.ts`
- Modify: `ui/src/state/sessionStore.ts:10-280`
- Modify: `ui/App.tsx:1-32` (add `"auth"` and `"account_security"` screen routes so Task 7 is independently testable)
- Create: `ui/src/screens/AuthScreen.tsx`
- Create: `ui/src/screens/AccountSecurityScreen.tsx`
- Create: `ui/src/components/EnrollDeviceModal.tsx`

**Interfaces:**
- Consumes: `openuu/native` (`OpenuuAccount`, `AccountDirectorySession`) on desktop, and `host.call("openuu.account.*", ...)` / `host.call("openuu.passkey.*", ...)` on embedded iOS/Android hosts.
- Produces:
  - `AccountDevice { deviceId, displayName, platform, canBeControlled, canControl, sharingEnabled, hostPubkeyB64?, deviceCertJson, online, lastSeenAt, isCurrentDevice }`
  - `accountStore`: reactive signals `accountState`, `devices` (derived `computerDevices` sorted online → current → lastSeen, `mobileDevices`), `selectedDeviceId`, `syncStatus` (`"synced" | "reconnecting" | "offline"`), `passkeyCapability` (`{ supported, prfSupported, domainMatched, reason? }`), `authNotice`, and actions `probeServer`, `signInWithPasskey`, `createAccountWithPasskey`, `signInWithRecoveryKey`, `createAccountWithRecoveryKey`, `joinWithQr`, `renameDevice`, `revokeDevice`, `toggleLocalMacSharing`, `signOutCurrentDevice`, `handleDirectoryEvent`.
  - Clean end-user Chinese UI screens `AuthScreen`, `AccountSecurityScreen`, `EnrollDeviceModal`.

- [ ] **Step 1: Write failing UI tests in `ui/tests/ui.test.tsx`**

  Add tests:
  1. `auth screen shows explicit passkey domain mismatch notice and recovery-key / QR entry without silent fallback` (Review Focus #4: server reports `passkeyEnabled: true, rpId: "other.example.com"`, client reports `domainMatched: false` → Passkey button is disabled with clear Chinese notice, recovery-key autofill & QR buttons work).
  2. `android assertion-time PRF notice and non-PRF explicit recovery prompt render cleanly` (Review Focus #4: `prfState: "needs_assertion"` prompts confirmation; `prfState: "unsupported"` explicitly opens recovery-key unlock without silent bypass).
  3. `revoked_self event wipes session and redirects to auth screen with clear Chinese notice` (Review Focus #1: `app.host.send("accountEvent", { type: "revoked_self" })` clears `devices` and shows `"此设备已被移除授权"`).
  4. `account security screen lists passkeys, allows adding/deleting, and never leaks forbidden engineering jargon` (asserts none of `PRF`, `Ed25519`, `SQLite`, `WebAuthn`, `RP ID`, `AASA`, `fallback`, `WebRTC`, `QuickJS`, `ICE` appear in any rendered text).

- [ ] **Step 2: Run UI tests to verify RED**

  Run: `RUSTFLAGS="-C debuginfo=0" ./reference/nsh/target/debug/nsh test ui`
  Expected: FAIL because `AuthScreen`, `AccountSecurityScreen`, and `accountStore` do not exist yet.

- [ ] **Step 3: Implement `ui/src/state/bridge.ts` account/Passkey methods, `ui/src/state/accountStore.ts`, `AuthScreen.tsx`, `AccountSecurityScreen.tsx`, and `EnrollDeviceModal.tsx`**

  - In `bridge.ts`, dispatch uniformly between `isEmbeddedMobileHost()` (`host.call("openuu.account.*")` / `host.call("openuu.passkey.*")`) and desktop `getNative().OpenuuAccount` / `AccountDirectorySession`.
  - In `sessionStore.ts`, update `startControlSession` to verify `hostItem.deviceCertJson` (via `accountBridge.verifyHostCert`) and pass `deviceCertJson` + `knownRevocationSeq` into `s.connect(...)`.
  - Keep every UI string natural end-user Chinese (e.g., `"使用通行密钥登录"`, `"使用恢复密钥登录"`, `"扫码加入已有账户"`, `"未连接服务器 · 重连中"`, `"账户与安全"`).

- [ ] **Step 4: Run UI tests to verify GREEN**

  Run: `RUSTFLAGS="-C debuginfo=0" ./reference/nsh/target/debug/nsh test ui`
  Expected: PASS for all existing + 4 new auth/security/revocation tests.

- [ ] **Step 5: Commit**

  ```bash
  git add ui/App.tsx ui/src/state/ ui/src/screens/AuthScreen.tsx ui/src/screens/AccountSecurityScreen.tsx ui/src/components/EnrollDeviceModal.tsx ui/tests/ui.test.tsx
  git commit -m "feat(ui): add account store, Passkey/recovery auth flow, and account security screen"
  ```

---

### Task 8: UU-Remote-Style Left Grouped Sidebar Workspace & Mobile Responsive Device Management (`ui/`)

**Files:**
- Create: `ui/src/components/DeviceDetailPanel.tsx`
- Create: `ui/src/screens/WorkspaceShell.tsx`
- Modify: `ui/src/screens/DevicesScreen.tsx:1-95`
- Modify: `ui/App.tsx:1-32`
- Modify: `ui/tests/ui.test.tsx`

**Interfaces:**
- Consumes: `accountStore` (`computerDevices`, `mobileDevices`, `selectedDeviceId`, `syncStatus`, actions), `sessionStore` (`formFactor`, `screen`, `startControlSession`, `endControlSession`).
- Produces:
  - `WorkspaceShell`:
    - Wide mode (`formFactor() === "desktop" || formFactor() === "tablet"`): fixed left sidebar (~252pt) with account header (`账户 XXXX·XXXX · 已同步` / `重连中` + `账户与安全` button), Group 1 `我的电脑 (N)` (online green / paused yellow / offline gray dot, `本机` badge), Group 2 `手机与平板 (M)`, bottom `+ 添加新设备` button; right pane rendering `<DeviceDetailPanel />`.
    - Narrow mode (`formFactor() === "phone"`): grouped home list (`我的电脑` cards with quick `连接` button + tap card for details; `手机与平板` cards opening detail view).
  - `DeviceDetailPanel`:
    - Remote Mac: primary `连接桌面` button (disabled when offline or sharing paused), online/last-seen status, inline remark rename (`设备备注名` + `保存`), `移除此设备` (biometric-gated).
    - Local Mac (`isCurrentDevice && platform === "mac_os"`): no self-connect button; inline host sharing toggle (`允许远程连接`), screen recording & accessibility badges, start/stop host daemon button, rename, `+ 添加新设备`.
    - Phone/Tablet: platform, online/last-seen, inline rename, `移除此设备` (for other devices) or `退出此设备` (for current device, warning if it is the last device in the account).
  - `App.tsx`: defaults to `AuthScreen` when signed out (while still supporting `initialScreen` test params and standalone legacy pairing screen via explicit entry), `WorkspaceShell` when signed in, and returns to `WorkspaceShell` preserving `selectedDeviceId` when ending a `DesktopViewer`/`MobileHud` session.

- [ ] **Step 1: Write failing UI tests in `ui/tests/ui.test.tsx`**

  Add tests:
  1. `desktop workspace renders left grouped sidebar with computers and mobile devices and right detail panel` (verifies `我的电脑`, `手机与平板`, `本机` badge on current Mac, selecting current Mac shows `允许远程连接` instead of `连接桌面`, selecting remote Mac shows `连接桌面`, inline rename calls `openuu.account.renameDevice`, clicking `连接桌面` enters `DesktopViewer`, clicking `断开` returns to `WorkspaceShell` preserving selection).
  2. `phone narrow layout renders grouped lists, quick connect on Mac, and sign-out on current phone`.
  3. `offline startup displays cached device list with reconnecting status banner` (no blank screen).
  4. Update/verify existing 5 UI tests so clean Chinese copy and control HUD behavior remain 100% intact.

- [ ] **Step 2: Run UI tests to verify RED**

  Run: `RUSTFLAGS="-C debuginfo=0" ./reference/nsh/target/debug/nsh test ui`
  Expected: FAIL because `WorkspaceShell` and `DeviceDetailPanel` are not wired yet.

- [ ] **Step 3: Implement `DeviceDetailPanel.tsx`, `WorkspaceShell.tsx`, update `DevicesScreen.tsx` & `App.tsx`**

  Keep `DevicesScreen.tsx` delegating cleanly to `WorkspaceShell` when signed in (or standalone legacy pairing view only when explicitly in standalone mode) and preserve `PairingWalletScreen.tsx` / `HostMenuScreen.tsx` compatibility if referenced by standalone mode.

- [ ] **Step 4: Run full UI check and test suite to verify GREEN**

  Run: `RUSTFLAGS="-C debuginfo=0" ./reference/nsh/target/debug/nsh check ui && RUSTFLAGS="-C debuginfo=0" ./reference/nsh/target/debug/nsh test ui`
  Expected: PASS with 0 errors and all UI tests passing.

- [ ] **Step 5: Commit**

  ```bash
  git add ui/
  git commit -m "feat(ui): add UU-remote-style grouped left sidebar and cross-platform device management"
  ```

---

## Phase 4: Three-Platform Native Passkey + PRF Bridges, Associated Domains & E2E Verification

### Task 9: macOS & iOS Native Passkey (`ASAuthorizationController` + PRF), Biometric Keychain Vault & Associated Domains Packaging

**Files:**
- Create: `apps/macos/Sources/OpenuuMacCore/PasskeyBridgeCore.swift`
- Create: `apps/macos/Sources/OpenuuMacKit/MacPasskeyBridge.swift`
- Modify: `apps/macos/Sources/OpenuuMacKit/CExports.swift:120-260`
- Modify: `crates/openuu-nsh-ext/src/mac_ffi.rs`
- Modify: `apps/macos/scripts/package-macos.sh:34-91`
- Create: `apps/macos/Tests/OpenuuMacTests/PasskeyBridgeCoreTests.swift`
- Create: `apps/ios/Sources/OpenuuIOSCore/IOSAccountCore.swift`
- Create: `apps/ios/Sources/OpenuuIOS/PasskeyAuthManager.swift`
- Modify: `apps/ios/Sources/OpenuuIOS/DeviceKeyStore.swift:27-140`
- Modify: `apps/ios/Sources/OpenuuIOS/MainViewController.swift:78-220`
- Modify: `apps/ios/Resources/Info.plist:1-77`
- Create: `apps/ios/Resources/openuu.entitlements`
- Create: `apps/ios/Tests/OpenuuIOSTests/IOSAccountCoreTests.swift`
- Modify: `scripts/tests/build_scripts_test.sh`

**Interfaces:**
- Consumes: `WEBAUTHN_PRF_EVAL_FIRST` (`SHA-256("openuu-v2-webauthn-prf-eval-v1")`), server `GET /v2/server-info` (`rp_id`), build-time `OPENUU_PASSKEY_DOMAIN`.
- Produces:
  - Pure testable Swift cores (`PasskeyBridgeCore` on macOS, `IOSAccountCore` on iOS):
    - `PasskeyDomainMatcher.matches(serverRpId: String, compiledDomains: [String]) -> Bool`
    - `PrfRegistrationOutcome`: `.wrappedImmediate(prfFirst: Data)` | `.needsConfirmationAssertion` | `.unsupported`
    - `MasterVaultCrypto` (CryptoKit HKDF-SHA256 + AES.GCM seal/open matching `openuu-core` byte-for-byte test vectors!)
    - `AccountOfflineCache` (Codable snapshot persistence + `wipeAll()`)
  - macOS C FFI exports in `CExports.swift` (`openuu_mac_passkey_capability`, `openuu_mac_passkey_register`, `openuu_mac_passkey_login`, `openuu_mac_keychain_save_master`, `openuu_mac_keychain_load_master`, `openuu_mac_keychain_wipe_account`) bridged into `crates/openuu-nsh-ext/src/mac_ffi.rs`.
  - iOS host handlers in `MainViewController.swift` (`openuu.passkey.capability`, `openuu.passkey.register`, `openuu.passkey.login`, `openuu.account.*`) + `DeviceKeyStore.wipeAllAccountMaterial()`.
  - `package-macos.sh`: when `OPENUU_PASSKEY_DOMAIN` is non-empty, writes `OPENUUPasskeyDomain` into `Info.plist` and generates `com.apple.developer.associated-domains` entitlement passed to `codesign --entitlements`.

- [ ] **Step 1: Write failing Swift unit tests in `PasskeyBridgeCoreTests.swift` and `IOSAccountCoreTests.swift`, plus `build_scripts_test.sh` entitlement contract**

  Test:
  1. `PasskeyDomainMatcher` rejects mismatched `rp_id` and empty compiled domains (Review Focus #4).
  2. `MasterVaultCrypto` decrypts an exact fixture vector produced by `openuu-core::account::EncryptedMasterVault::seal` and rejects wrong `cred_id` AAD (cross-language Rust ↔ Swift vector compatibility!).
  3. `PrfRegistrationOutcome` classifier maps all 3 states accurately.
  4. `AccountOfflineCache.wipeAll()` deletes persisted snapshot and tokens completely (Review Focus #1).
  5. `build_scripts_test.sh` checks `package-macos.sh` recognizes `OPENUU_PASSKEY_DOMAIN`.

- [ ] **Step 2: Run Swift & script tests to verify RED**

  Run: `swift test --package-path apps/macos && swift test --package-path apps/ios && bash scripts/tests/build_scripts_test.sh`
  Expected: FAIL with missing types/files.

- [ ] **Step 3: Implement macOS & iOS Passkey bridges (`ASAuthorizationController` with `#available(macOS 15.0, *)` / `#available(iOS 18.0, *)` PRF input/output), Keychain biometric vault + wipe, and entitlements packaging**

  - On macOS 14 / iOS 16–17, return `passkeySupported = domainMatched, prfSupported = false` honestly (no silent bypass).
  - On iOS 15, return `passkeySupported = false, prfSupported = false` honestly.
  - On macOS, guard Keychain master seed access with `SecAccessControlCreateWithFlags(..., .biometryCurrentSet, ...)` (or `.userPresence` where Touch ID unavailable on desktop Mac without Touch ID keyboard, explicitly prompted by macOS `LAContext`).

- [ ] **Step 4: Run Swift, Rust & build script tests to verify GREEN**

  Run: `swift test --package-path apps/macos && swift test --package-path apps/ios && bash scripts/tests/build_scripts_test.sh`
  Expected: PASS.

- [ ] **Step 5: Commit**

  ```bash
  git add apps/macos/ apps/ios/ crates/openuu-nsh-ext/src/mac_ffi.rs scripts/tests/build_scripts_test.sh
  git commit -m "feat(apple): add macOS/iOS native Passkey+PRF bridges, biometric Keychain vault, and Associated Domains packaging"
  ```

---

### Task 10: Android Native Passkey (`CredentialManager` + Assertion-Time PRF), Local Wipe & End-to-End Verification

**Files:**
- Modify: `apps/android/app/build.gradle.kts:38-50`
- Modify: `apps/android/app/src/main/java/dev/openuu/app/AndroidAuthCore.kt`
- Create: `apps/android/app/src/main/java/dev/openuu/app/PasskeyManager.kt`
- Modify: `apps/android/app/src/main/java/dev/openuu/app/KeystoreBiometricAuth.kt:30-160`
- Modify: `apps/android/app/src/main/java/dev/openuu/app/MainActivity.kt:120-386`
- Create: `apps/android/app/src/test/java/dev/openuu/app/AndroidAccountFlowTest.kt`
- Modify: `scripts/verify-e2e.sh`
- Modify: `deploy/coturn/README.md` (or create `deploy/coturn/signal-account.env.example`)

**Interfaces:**
- Consumes: `WEBAUTHN_PRF_EVAL_FIRST`, `openuu-server` `/v2/*` & `/ws`, `androidx.credentials:credentials:1.5.0`.
- Produces:
  - Pure JVM-testable `AndroidAuthCore` extensions:
    - `AndroidPrfStateMachine`: handles Android Credential Manager's 3-state registration output (`results.first` present → `WRAPPED`; `enabled == true && results.first == null` → `NEEDS_CONFIRMATION_ASSERTION`; `enabled == false` → `UNSUPPORTED`) — Review Focus #4!
    - `AndroidVaultCrypto`: HKDF-SHA256 + AES-256-GCM matching `openuu-core` byte-for-byte test vector!
    - `PasskeyJsonCodec`: builds standard WebAuthn JSON with `extensions.prf.eval.first = base64url(WEBAUTHN_PRF_EVAL_FIRST)`.
  - `PasskeyManager`: wraps `CredentialManager.createCredential` / `getCredential` (`CreatePublicKeyCredentialRequest` / `GetPublicKeyCredentialOption`), catching missing GMS / `CreateCredentialProviderConfigurationException` and reporting `passkeySupported = false` honestly.
  - `KeystoreBiometricAuth`: biometric-gated AES-GCM storage for `MasterIdentity` seed + `wipeAllAccountMaterial()` deleting Keystore aliases and SharedPreferences on `device_revoked`.
  - `scripts/verify-e2e.sh`: adds `L0:account-signal-e2e` running `cargo test -p openuu-server --test account_flow` and `cargo test -p openuu-hostd --test account_host_flow` under `ci-linux-core`.

- [ ] **Step 1: Add `androidx.credentials` dependencies to `apps/android/app/build.gradle.kts` and write failing JVM unit tests in `AndroidAccountFlowTest.kt`**

  Test:
  1. `prfStateMachineTransitionsToNeedsConfirmationAssertionWhenAndroidReturnsEnabledWithoutOutput` (Review Focus #4).
  2. `androidVaultCryptoDecryptsRustCoreGoldenVectorAndRejectsWrongCredId` (cross-language Rust ↔ Kotlin verification!).
  3. `passkeyJsonCodecEmbedsProtocolConstantPrfEvalFirst`.

- [ ] **Step 2: Run Android JVM unit tests to verify RED**

  Run: `gradle -p apps/android :app:testDebugUnitTest`
  Expected: FAIL with missing `AndroidPrfStateMachine` and `AndroidVaultCrypto`.

- [ ] **Step 3: Implement `AndroidAuthCore.kt`, `PasskeyManager.kt`, `KeystoreBiometricAuth.kt` wipe/vault methods, `MainActivity.kt` host handlers, `scripts/verify-e2e.sh`, and `deploy/coturn/signal-account.env.example`**

  - In `MainActivity.kt`, wire `openuu.passkey.capability`, `openuu.passkey.register`, `openuu.passkey.login`, `openuu.account.*`, and WS directory event bridge to `nsh.send("accountEvent", ...)`.
  - In `deploy/coturn/signal-account.env.example`, document all Sealos single-container env vars (`OPENUU_DATA_DIR=/data`, `OPENUU_RP_ID`, `OPENUU_RP_ORIGINS`, `OPENUU_APPLE_APP_IDS`, `OPENUU_ANDROID_PACKAGE_NAME`, `OPENUU_ANDROID_CERT_SHA256`, `OPENUU_ALLOW_LEGACY_MODE=0`).

- [ ] **Step 4: Run full cross-platform verification suite to verify GREEN**

  Run:
  ```bash
  cargo test --workspace
  cargo test --manifest-path crates/openuu-nsh-ext/Cargo.toml
  RUSTFLAGS="-C debuginfo=0" ./reference/nsh/target/debug/nsh test ui
  swift test --package-path apps/macos
  swift test --package-path apps/ios
  bash scripts/tests/verify_runner_test.sh
  bash scripts/tests/build_scripts_test.sh
  python3 scripts/tests/check_workflows.py
  git -C reference/nsh status --porcelain
  ```
  (Plus `gradle -p apps/android :app:testDebugUnitTest` when Gradle/Android SDK is available locally, and CI `android-app` verifies on PR.)
  Expected: ALL PASS, `reference/nsh` porcelain output empty.

- [ ] **Step 5: Commit**

  ```bash
  git add apps/android/ scripts/verify-e2e.sh deploy/coturn/
  git commit -m "feat(android): add Credential Manager Passkey+PRF bridge, revocation wipe, and E2E gates"
  ```
