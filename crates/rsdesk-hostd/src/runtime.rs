use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::bail;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rsdesk_core::auth::{HostIdentity, PairingToken};
use rsdesk_core::ledger::{LedgerStore, TrustedDeviceRecord};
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
    RevokeDevice { device_id: String },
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
                        match d.bridge.check_permissions() {
                            Ok(perms) => {
                                let pinned = d.identity.pinned();
                                ControlSocketResponse::Status(HostStatusPayload {
                                    host_id: cfg.host_id.clone(),
                                    host_name: cfg.host_name.clone(),
                                    host_pubkey_b64: STANDARD.encode(pinned.pubkey),
                                    fingerprint: pinned.fingerprint,
                                    active_virtual_display: d.active_virtual_display,
                                    screen_recording: perms.screen_recording,
                                    accessibility: perms.accessibility,
                                    screen_locked: perms.screen_locked,
                                })
                            }
                            Err(e) => ControlSocketResponse::Error {
                                error: e.to_string(),
                            },
                        }
                    }
                    Ok(ControlSocketRequest::StartPairing) => {
                        let now = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs() as i64;
                        let mut d = daemon.lock().unwrap();
                        let token = PairingToken::generate(
                            cfg.host_id.clone(),
                            cfg.host_name.clone(),
                            cfg.signal_url.clone(),
                            d.identity.public_key_bytes(),
                            now,
                            300,
                        );
                        d.current_pairing = Some(token.clone());
                        ControlSocketResponse::Pairing(token)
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
    let db = LedgerStore::open(&data_dir.join("rsdesk.sqlite"))?;
    Ok(db)
}
