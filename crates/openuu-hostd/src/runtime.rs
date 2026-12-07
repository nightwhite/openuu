use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::bail;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use openuu_core::account::{DeviceCertificate, OwnerId, RevocationEvent};
use openuu_core::auth::{HostIdentity, PairingToken};
use openuu_core::ledger::{HostAccountBinding, LedgerStore, TrustedDeviceRecord};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixListener;

use crate::{HostDaemon, HostDaemonConfig};

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ControlSocketRequest {
    Status,
    StartPairing,
    ListTrustedDevices,
    RevokeDevice {
        device_id: String,
    },
    BindAccount {
        owner_id: String,
        owner_pubkey_b64: String,
        device_id: String,
        signal_url: String,
        display_name: String,
        device_cert_json: String,
        #[serde(default = "default_true")]
        sharing_enabled: bool,
    },
    UpdateHostName {
        display_name: String,
    },
    SetSharingEnabled {
        enabled: bool,
    },
    SyncRevocations {
        events: Vec<RevocationEvent>,
    },
    UnbindAccount,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Serialize, Deserialize)]
pub struct HostStatusPayload {
    pub host_id: String,
    pub host_name: String,
    pub host_pubkey_b64: String,
    pub fingerprint: String,
    pub active_virtual_display: Option<u32>,
    pub screen_recording: bool,
    pub accessibility: bool,
    pub screen_locked: bool,
    #[serde(default)]
    pub account_bound: bool,
    #[serde(default)]
    pub owner_id: Option<String>,
    #[serde(default = "default_true")]
    pub sharing_enabled: bool,
    #[serde(default)]
    pub device_id: String,
    #[serde(default)]
    pub legacy_trusted_count: usize,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ControlSocketResponse {
    Status(HostStatusPayload),
    Pairing(PairingToken),
    Devices(Vec<TrustedDeviceRecord>),
    Ack { ok: bool },
    Error { error: String },
}

pub fn load_or_create_host_identity(data_dir: &Path) -> anyhow::Result<HostIdentity> {
    std::fs::create_dir_all(data_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(data_dir, std::fs::Permissions::from_mode(0o700));
    }
    let seed_path = data_dir.join("host_ed25519.seed");
    if seed_path.exists() {
        let bytes = std::fs::read(&seed_path)?;
        if bytes.len() != 32 {
            bail!(
                "corrupted host identity seed file {} (expected 32 bytes, got {}); refusing to regenerate",
                seed_path.display(),
                bytes.len()
            );
        }
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&bytes);
        return Ok(HostIdentity::from_seed(arr));
    }

    let mut seed = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut seed);
    let tmp_path = data_dir.join("host_ed25519.seed.tmp");
    std::fs::write(&tmp_path, seed)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp_path, &seed_path)?;
    Ok(HostIdentity::from_seed(seed))
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub async fn serve_control_socket(
    sock_path: &Path,
    daemon: Arc<Mutex<HostDaemon>>,
    config: HostDaemonConfig,
) -> anyhow::Result<()> {
    if sock_path.exists() {
        let _ = std::fs::remove_file(sock_path);
    }
    if let Some(parent) = sock_path.parent() {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    let listener = UnixListener::bind(sock_path)?;
    struct SocketCleanupGuard(std::path::PathBuf);
    impl Drop for SocketCleanupGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _sock_guard = SocketCleanupGuard(sock_path.to_path_buf());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(sock_path, std::fs::Permissions::from_mode(0o600))?;
    }
    let expected_uid = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            std::fs::metadata(sock_path)?.uid()
        }
        #[cfg(not(unix))]
        {
            0u32
        }
    };

    loop {
        let (stream, _) = listener.accept().await?;
        #[cfg(unix)]
        {
            let Ok(cred) = stream.peer_cred() else {
                continue;
            };
            if cred.uid() != expected_uid {
                continue;
            }
        }
        let daemon = Arc::clone(&daemon);
        let cfg = config.clone();
        tokio::spawn(async move {
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let resp = match serde_json::from_str::<ControlSocketRequest>(&line) {
                    Ok(ControlSocketRequest::Status) => {
                        let d = daemon.lock().unwrap();
                        let (binding, legacy_count) = {
                            let ledger = d.ledger.lock().unwrap();
                            let b = ledger.get_host_account_binding().ok().flatten();
                            let c = ledger.list_trusted_devices().map(|v| v.len()).unwrap_or(0);
                            (b, c)
                        };
                        match d.bridge.check_permissions() {
                            Ok(perms) => {
                                let pinned = d.identity.pinned();
                                let (
                                    account_bound,
                                    owner_id,
                                    sharing_enabled,
                                    device_id,
                                    host_name,
                                ) = match binding {
                                    Some(b) => (
                                        true,
                                        Some(b.owner_id),
                                        b.sharing_enabled,
                                        b.device_id,
                                        b.display_name,
                                    ),
                                    None => (
                                        false,
                                        None,
                                        true,
                                        cfg.host_id.clone(),
                                        cfg.host_name.clone(),
                                    ),
                                };
                                ControlSocketResponse::Status(HostStatusPayload {
                                    host_id: device_id.clone(),
                                    host_name,
                                    host_pubkey_b64: STANDARD.encode(pinned.pubkey),
                                    fingerprint: pinned.fingerprint,
                                    active_virtual_display: d.active_virtual_display,
                                    screen_recording: perms.screen_recording,
                                    accessibility: perms.accessibility,
                                    screen_locked: perms.screen_locked,
                                    account_bound,
                                    owner_id,
                                    sharing_enabled,
                                    device_id,
                                    legacy_trusted_count: legacy_count,
                                })
                            }
                            Err(e) => ControlSocketResponse::Error {
                                error: e.to_string(),
                            },
                        }
                    }
                    Ok(ControlSocketRequest::StartPairing) => {
                        let mut d = daemon.lock().unwrap();
                        let is_bound = d
                            .ledger
                            .lock()
                            .unwrap()
                            .get_host_account_binding()
                            .ok()
                            .flatten()
                            .is_some();
                        if is_bound {
                            ControlSocketResponse::Error {
                                error: "account_mode_active".into(),
                            }
                        } else {
                            let token = PairingToken::generate(
                                cfg.host_id.clone(),
                                cfg.host_name.clone(),
                                cfg.signal_url.clone(),
                                d.identity.public_key_bytes(),
                                unix_now(),
                                300,
                            );
                            d.current_pairing = Some(token.clone());
                            ControlSocketResponse::Pairing(token)
                        }
                    }
                    Ok(ControlSocketRequest::ListTrustedDevices) => {
                        let d = daemon.lock().unwrap();
                        let ledger = d.ledger.lock().unwrap();
                        match ledger.list_trusted_devices() {
                            Ok(list) => ControlSocketResponse::Devices(list),
                            Err(e) => ControlSocketResponse::Error {
                                error: e.to_string(),
                            },
                        }
                    }
                    Ok(ControlSocketRequest::RevokeDevice { device_id }) => {
                        let outcome = {
                            let d = daemon.lock().unwrap();
                            let res = d.ledger.lock().unwrap().revoke_device(&device_id);
                            if matches!(res, Ok(true)) {
                                d.session_abort_notify.notify_waiters();
                            }
                            res
                        };
                        match outcome {
                            Ok(ok) => ControlSocketResponse::Ack { ok },
                            Err(e) => ControlSocketResponse::Error {
                                error: e.to_string(),
                            },
                        }
                    }
                    Ok(ControlSocketRequest::BindAccount {
                        owner_id,
                        owner_pubkey_b64,
                        device_id,
                        signal_url,
                        display_name,
                        device_cert_json,
                        sharing_enabled,
                    }) => {
                        let mut d = daemon.lock().unwrap();
                        match (|| -> anyhow::Result<()> {
                            let owner_pk_vec = STANDARD.decode(&owner_pubkey_b64)?;
                            let owner_pk: [u8; 32] = owner_pk_vec.try_into().map_err(|_| {
                                anyhow::anyhow!("owner_pubkey_b64 must be 32 bytes")
                            })?;
                            let derived = OwnerId::from_owner_pubkey(&owner_pk);
                            // An account created by a build between the rename
                            // and the wire-format freeze is keyed by the
                            // renamed derivation; accept either spelling of
                            // the same public key.
                            let renamed = OwnerId::renamed_from_owner_pubkey(&owner_pk);
                            if derived.as_str() != owner_id && renamed.as_str() != owner_id {
                                bail!("owner_id mismatch");
                            }
                            let cert: DeviceCertificate = serde_json::from_str(&device_cert_json)?;
                            cert.verify(&owner_pk)?;
                            if cert.device_id != device_id {
                                bail!("device_cert device_id mismatch");
                            }
                            let cert_host_pk_b64 =
                                cert.host_pubkey_b64.as_deref().ok_or_else(|| {
                                    anyhow::anyhow!("device_cert missing host_pubkey_b64")
                                })?;
                            let cert_host_pk = STANDARD.decode(cert_host_pk_b64)?;
                            if cert_host_pk.as_slice() != d.identity.public_key_bytes() {
                                bail!(
                                    "device_cert host_pubkey_b64 does not match local HostIdentity"
                                );
                            }
                            let trimmed_name = display_name.trim();
                            let len = trimmed_name.chars().count();
                            if !(1..=40).contains(&len) {
                                bail!("display_name must be 1..=40 characters");
                            }
                            let binding = HostAccountBinding {
                                owner_id,
                                owner_pubkey_b64,
                                device_id,
                                signal_url,
                                display_name: trimmed_name.to_string(),
                                sharing_enabled,
                                device_cert_json,
                                bound_at: unix_now(),
                            };
                            d.ledger
                                .lock()
                                .unwrap()
                                .bind_host_account_clearing_legacy(&binding)?;
                            d.current_pairing = None;
                            d.session_abort_notify.notify_waiters();
                            d.account_reload_notify.notify_waiters();
                            Ok(())
                        })() {
                            Ok(()) => ControlSocketResponse::Ack { ok: true },
                            Err(e) => ControlSocketResponse::Error {
                                error: e.to_string(),
                            },
                        }
                    }
                    Ok(ControlSocketRequest::UpdateHostName { display_name }) => {
                        let d = daemon.lock().unwrap();
                        let res = d
                            .ledger
                            .lock()
                            .unwrap()
                            .update_host_display_name(&display_name);
                        match res {
                            Ok(ok) => {
                                if ok {
                                    d.account_reload_notify.notify_waiters();
                                }
                                ControlSocketResponse::Ack { ok }
                            }
                            Err(e) => ControlSocketResponse::Error {
                                error: e.to_string(),
                            },
                        }
                    }
                    Ok(ControlSocketRequest::SetSharingEnabled { enabled }) => {
                        let d = daemon.lock().unwrap();
                        let res = d.ledger.lock().unwrap().set_host_sharing_enabled(enabled);
                        match res {
                            Ok(ok) => {
                                if ok {
                                    if !enabled {
                                        d.session_abort_notify.notify_waiters();
                                    }
                                    d.account_reload_notify.notify_waiters();
                                }
                                ControlSocketResponse::Ack { ok }
                            }
                            Err(e) => ControlSocketResponse::Error {
                                error: e.to_string(),
                            },
                        }
                    }
                    Ok(ControlSocketRequest::SyncRevocations { events }) => {
                        let d = daemon.lock().unwrap();
                        let res = (|| -> anyhow::Result<bool> {
                            let mut ledger = d.ledger.lock().unwrap();
                            let Some(binding) = ledger.get_host_account_binding()? else {
                                bail!("host is not bound to an account");
                            };
                            let owner_pk = binding.owner_pubkey_bytes()?;
                            ledger.apply_revocation_events(&owner_pk, &events)?;
                            let active_revoked = d
                                .active_controller_id
                                .as_deref()
                                .map(|id| ledger.is_account_device_revoked(id).unwrap_or(false))
                                .unwrap_or(false);
                            Ok(active_revoked)
                        })();
                        match res {
                            Ok(active_revoked) => {
                                if active_revoked {
                                    d.session_abort_notify.notify_waiters();
                                }
                                ControlSocketResponse::Ack { ok: true }
                            }
                            Err(e) => ControlSocketResponse::Error {
                                error: e.to_string(),
                            },
                        }
                    }
                    Ok(ControlSocketRequest::UnbindAccount) => {
                        let d = daemon.lock().unwrap();
                        let res = d.ledger.lock().unwrap().unbind_host_account();
                        match res {
                            Ok(()) => {
                                d.session_abort_notify.notify_waiters();
                                d.account_reload_notify.notify_waiters();
                                ControlSocketResponse::Ack { ok: true }
                            }
                            Err(e) => ControlSocketResponse::Error {
                                error: e.to_string(),
                            },
                        }
                    }
                    Err(e) => ControlSocketResponse::Error {
                        error: e.to_string(),
                    },
                };
                if let Ok(mut out) = serde_json::to_string(&resp) {
                    out.push('\n');
                    if writer.write_all(out.as_bytes()).await.is_err() {
                        break;
                    }
                }
            }
        });
    }
}

pub fn open_daemon_ledger(data_dir: &Path) -> anyhow::Result<LedgerStore> {
    std::fs::create_dir_all(data_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(data_dir, std::fs::Permissions::from_mode(0o700));
    }
    let db = LedgerStore::open(&data_dir.join("openuu.sqlite"))?;
    Ok(db)
}
