use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::bail;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use openuu_core::account::{DeviceCertificate, OwnerId, RevocationEvent};
use openuu_core::auth::{HostIdentity, MasterIdentity, PairingToken};
use openuu_core::ledger::{HostAccountBinding, LedgerStore, TrustedDeviceRecord};
use openuu_core::migration::CONTROLLER_SEED_FILE;
use openuu_core::service::{
    ServiceSettings, private_host_id, revoke_trusted_device, trusted_devices,
};
use rand::Rng as _;
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
#[cfg(unix)]
use tokio::net::UnixListener;

use crate::network::{NetworkError, NetworkService, NetworkStatus};
use crate::{HostDaemon, HostDaemonConfig, read_permissions};

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ControlSocketRequest {
    Status,
    ReloadService,
    ServiceStatus,
    NewServiceCode,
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
    NetworkStatus,
    NetworkSetAuto {
        enabled: bool,
    },
    NetworkAllow {
        peer_id: String,
        /// All ports if missing.
        #[serde(default)]
        ports: Option<Vec<u16>>,
    },
    NetworkRevoke {
        peer_id: String,
    },
    NetworkAddForward {
        peer_id: String,
        remote_port: u16,
        #[serde(default)]
        local_port: Option<u16>,
    },
    NetworkRemoveForward {
        local_port: u16,
    },
    /// Whether every paired Mac may reach the SSH server here.
    NetworkSetSsh {
        enabled: bool,
    },
    /// A port here that leads to the SSH server of a paired device.
    NetworkSshForward {
        peer_id: String,
    },
    /// Reach the SSH server of a device although it was removed here.
    NetworkApproveSsh {
        peer_id: String,
    },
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
    Service {
        online: bool,
        code: Option<String>,
        expires_at: Option<i64>,
        screen_recording: bool,
        accessibility: bool,
        screen_locked: bool,
        publishing: bool,
        controlling: bool,
    },
    Pairing(PairingToken),
    Devices(Vec<TrustedDeviceRecord>),
    Network {
        network: NetworkStatus,
    },
    NetworkForward {
        local_port: u16,
    },
    Ack {
        ok: bool,
    },
    Error {
        error: String,
    },
}

/// The identity with which this device controls others. The app creates it in
/// the same place and format if it needs it first.
pub fn load_or_create_controller_identity(data_dir: &Path) -> anyhow::Result<MasterIdentity> {
    let seed = load_or_create_seed(&data_dir.join(CONTROLLER_SEED_FILE))?;
    Ok(MasterIdentity::from_seed(seed))
}

pub fn load_or_create_host_identity(data_dir: &Path) -> anyhow::Result<HostIdentity> {
    std::fs::create_dir_all(data_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(data_dir, std::fs::Permissions::from_mode(0o700));
    }
    let seed_path = data_dir.join("host_ed25519.seed");
    let seed = load_or_create_seed(&seed_path)?;
    Ok(HostIdentity::from_seed(seed))
}

/// Read an identity seed, creating it when the file does not exist yet.
///
/// The store keeps the file under a cross-process lock and writes it
/// atomically, so two processes starting at the same time end up with the
/// same identity instead of two different ones.
#[cfg(not(target_os = "windows"))]
fn load_or_create_seed(seed_path: &Path) -> anyhow::Result<[u8; 32]> {
    use openuu_core::secure_seed_file::{Protection, SeedFile};

    let store = SeedFile::new(seed_path);
    let seed = store
        .load_or_create(&Protection::plaintext(), &mut || {
            let mut seed = [0u8; 32];
            rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut seed);
            seed
        })
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(seed)
}

/// Read an identity seed, creating it when the file does not exist yet.
///
/// On Windows the seed is stored as a DPAPI-protected blob; a legacy raw seed
/// is migrated in place the first time it is read.
#[cfg(target_os = "windows")]
fn load_or_create_seed(seed_path: &Path) -> anyhow::Result<[u8; 32]> {
    use openuu_core::secure_seed_file::{Protection, SeedFile};

    let store = SeedFile::new(seed_path);
    let seed = store
        .load_or_create(&Protection::dpapi(), &mut || {
            let mut seed = [0u8; 32];
            rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut seed);
            seed
        })
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(seed)
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

// ---------------------------------------------------------------------------
// Windows control endpoint: the derivation lives in the shared crate
// (openuu_core::host_ipc::windows_control_pipe_name) so the daemon and the
// nsh-ext client cannot drift; both call the identical function.
// ---------------------------------------------------------------------------

/// (dwOpenMode, dwPipeMode) for the control pipe, expressed in the frozen
/// Win32 ABI values (CreateNamedPipeW) so the composition is host-testable:
/// - dwOpenMode: access direction + file flags only — PIPE_ACCESS_DUPLEX |
///   FILE_FLAG_OVERLAPPED, plus FILE_FLAG_FIRST_PIPE_INSTANCE for the first
///   instance.
/// - dwPipeMode: pipe type/readmode/wait (all zero bits) OR'd with
///   PIPE_REJECT_REMOTE_CLIENTS. The remote-client policy lives in the PIPE
///   MODE word: OR'ing it into dwOpenMode silently disables the rejection
///   and leaves the pipe open to SMB clients.
#[cfg(any(windows, test))]
fn control_pipe_modes(first: bool) -> (u32, u32) {
    const PIPE_ACCESS_DUPLEX: u32 = 0x3;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
    const PIPE_TYPE_BYTE: u32 = 0x0;
    const PIPE_READMODE_BYTE: u32 = 0x0;
    const PIPE_WAIT: u32 = 0x0;
    const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x8;
    let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if first {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let pipe_mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
    (open_mode, pipe_mode)
}

/// Zeroed byte-storage backed by u64 words: `Vec<u8>` guarantees only
/// 1-byte alignment, but these buffers are dereferenced as TOKEN_USER/ACL
/// (struct types containing pointers/u32s) or handed to FFI functions that
/// treat them as such — they must be aligned for the widest member.
#[cfg(any(windows, test))]
fn zeroed_aligned_bytes(len: usize) -> Vec<u64> {
    vec![0u64; len.div_ceil(std::mem::size_of::<u64>())]
}

pub async fn serve_control_socket(
    sock_path: &Path,
    daemon: Arc<Mutex<HostDaemon>>,
    config: HostDaemonConfig,
) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        serve_unix_control_socket(sock_path, daemon, config).await
    }
    #[cfg(windows)]
    {
        // main.rs passes `data_dir.join("hostd.sock")`; the Windows transport
        // carries the endpoint inside the pipe name instead of the file
        // system, so recover the data directory and derive the same pipe name
        // the client derives from its data dir.
        let data_dir = sock_path.parent().unwrap_or(Path::new("."));
        serve_windows_control_pipe(
            &openuu_core::host_ipc::windows_control_pipe_name(data_dir),
            daemon,
            config,
        )
        .await
    }
    #[cfg(not(any(unix, windows)))]
    {
        anyhow::bail!("control IPC transport is not supported on this platform")
    }
}

#[cfg(unix)]
async fn serve_unix_control_socket(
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
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata(sock_path)?.uid()
    };

    loop {
        let (stream, _) = listener.accept().await?;
        let Ok(cred) = stream.peer_cred() else {
            continue;
        };
        if cred.uid() != expected_uid {
            continue;
        }
        let daemon = Arc::clone(&daemon);
        let cfg = config.clone();
        tokio::spawn(async move {
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                // A request can wait a second for macOS. Keep that off the threads of a session.
                let (daemon, cfg) = (Arc::clone(&daemon), cfg.clone());
                let request = move || dispatch_control_line(&line, &daemon, &cfg);
                let Ok(resp) = tokio::task::spawn_blocking(request).await else {
                    break;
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

fn network(daemon: &Mutex<HostDaemon>) -> Option<Arc<NetworkService>> {
    daemon.lock().unwrap().network.clone()
}

/// Take over what a command has changed. When this returns, nothing that is no
/// longer permitted is possible.
fn refresh_network(daemon: &Mutex<HostDaemon>) {
    if let Some(network) = network(daemon) {
        network.refresh();
    }
}

fn dispatch_network(
    daemon: &Mutex<HostDaemon>,
    act: impl FnOnce(&NetworkService) -> Result<ControlSocketResponse, NetworkError>,
) -> ControlSocketResponse {
    let error = match network(daemon) {
        Some(network) => match act(&network) {
            Ok(response) => return response,
            Err(error) => error.to_string(),
        },
        None => "network_unavailable".into(),
    };
    ControlSocketResponse::Error { error }
}

/// Whether the person at this computer is turning on something other devices reach directly, or
/// that lets them reach each other.
fn turns_on_direct_access(request: &ControlSocketRequest, data_dir: &Path) -> bool {
    use ControlSocketRequest as Request;
    match request {
        // A private service switches sharing in its settings, which are then read again.
        Request::ReloadService => {
            matches!(ServiceSettings::load(data_dir), Ok(Some(service)) if service.sharing)
        }
        Request::SetSharingEnabled { enabled }
        | Request::NetworkSetAuto { enabled }
        | Request::NetworkSetSsh { enabled } => *enabled,
        Request::BindAccount {
            sharing_enabled, ..
        } => *sharing_enabled,
        Request::NetworkAllow { .. } => true,
        _ => false,
    }
}

fn dispatch_control_line(
    line: &str,
    daemon: &Arc<Mutex<HostDaemon>>,
    cfg: &HostDaemonConfig,
) -> ControlSocketResponse {
    let request = serde_json::from_str::<ControlSocketRequest>(line);
    if let Ok(request) = &request
        && turns_on_direct_access(request, &cfg.data_dir)
    {
        let ask = daemon.lock().unwrap().ask_local_network;
        ask();
    }
    match request {
        Ok(ControlSocketRequest::NetworkStatus) => dispatch_network(daemon, |network| {
            // The app may have written down a pairing a moment ago.
            network.refresh();
            Ok(ControlSocketResponse::Network {
                network: network.status(),
            })
        }),
        Ok(ControlSocketRequest::NetworkSetAuto { enabled }) => {
            dispatch_network(daemon, |network| {
                network.set_auto(enabled)?;
                Ok(ControlSocketResponse::Ack { ok: true })
            })
        }
        Ok(ControlSocketRequest::NetworkAllow { peer_id, ports }) => {
            dispatch_network(daemon, |network| {
                network.allow(&peer_id, ports)?;
                Ok(ControlSocketResponse::Ack { ok: true })
            })
        }
        Ok(ControlSocketRequest::NetworkRevoke { peer_id }) => {
            dispatch_network(daemon, |network| {
                network.revoke(&peer_id)?;
                Ok(ControlSocketResponse::Ack { ok: true })
            })
        }
        Ok(ControlSocketRequest::NetworkAddForward {
            peer_id,
            remote_port,
            local_port,
        }) => dispatch_network(daemon, |network| {
            let local_port = network.add_forward(&peer_id, remote_port, local_port)?;
            Ok(ControlSocketResponse::NetworkForward { local_port })
        }),
        Ok(ControlSocketRequest::NetworkSetSsh { enabled }) => {
            dispatch_network(daemon, |network| {
                network.set_ssh(enabled)?;
                Ok(ControlSocketResponse::Ack { ok: true })
            })
        }
        Ok(ControlSocketRequest::NetworkApproveSsh { peer_id }) => {
            dispatch_network(daemon, |network| {
                network.approve_ssh(&peer_id)?;
                Ok(ControlSocketResponse::Ack { ok: true })
            })
        }
        Ok(ControlSocketRequest::NetworkSshForward { peer_id }) => {
            dispatch_network(daemon, |network| {
                let local_port = network.add_ssh_forward(&peer_id)?;
                Ok(ControlSocketResponse::NetworkForward { local_port })
            })
        }
        Ok(ControlSocketRequest::NetworkRemoveForward { local_port }) => {
            dispatch_network(daemon, |network| {
                let ok = network.remove_forward(local_port)?;
                Ok(ControlSocketResponse::Ack { ok })
            })
        }
        Ok(ControlSocketRequest::Status) => {
            let permissions = read_permissions(daemon);
            let d = daemon.lock().unwrap();
            let (binding, legacy_count) = {
                let ledger = d.ledger.lock().unwrap();
                let b = ledger.get_host_account_binding().ok().flatten();
                let c = ledger.list_trusted_devices().map(|v| v.len()).unwrap_or(0);
                (b, c)
            };
            match permissions {
                Ok(perms) => {
                    let pinned = d.identity.pinned();
                    let (account_bound, owner_id, sharing_enabled, device_id, host_name) =
                        match binding {
                            Some(b) => (
                                true,
                                Some(b.owner_id),
                                b.sharing_enabled,
                                b.device_id,
                                b.display_name,
                            ),
                            None => {
                                let (enabled, id) = match ServiceSettings::load(&cfg.data_dir) {
                                    Ok(Some(service)) => {
                                        (service.sharing, private_host_id(&pinned.pubkey))
                                    }
                                    Ok(None) => (true, cfg.host_id.clone()),
                                    Err(_) => (false, cfg.host_id.clone()),
                                };
                                (false, None, enabled, id, cfg.host_name.clone())
                            }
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
        Ok(ControlSocketRequest::ReloadService) => {
            let mut d = daemon.lock().unwrap();
            if !matches!(
                d.ledger.lock().unwrap().get_host_account_binding(),
                Ok(None)
            ) {
                return ControlSocketResponse::Error {
                    error: "account_mode_active".into(),
                };
            }
            d.current_pairing = None;
            d.pairing_published = false;
            d.service_online = false;
            d.account_reload_notify.notify_waiters();
            drop(d);
            refresh_network(daemon);
            ControlSocketResponse::Ack { ok: true }
        }
        Ok(ControlSocketRequest::ServiceStatus) => {
            let Ok(perms) = read_permissions(daemon) else {
                return ControlSocketResponse::Error {
                    error: "无法检查系统权限".into(),
                };
            };
            let mut d = daemon.lock().unwrap();
            if d.current_pairing
                .as_ref()
                .is_some_and(|t| t.expires_at_unix <= unix_now())
            {
                d.current_pairing = None;
                d.pairing_published = false;
            }
            let token = d
                .current_pairing
                .as_ref()
                .filter(|_| d.service_online && d.pairing_published);
            ControlSocketResponse::Service {
                online: d.service_online,
                code: token.map(|t| t.code_6digit.clone()),
                expires_at: token.map(|t| t.expires_at_unix),
                screen_recording: perms.screen_recording,
                accessibility: perms.accessibility,
                screen_locked: perms.screen_locked,
                publishing: d.current_pairing.is_some() && !d.pairing_published,
                controlling: d.active_controller_id.is_some() && d.accepts_input(),
            }
        }
        Ok(ControlSocketRequest::NewServiceCode) => {
            let permissions = read_permissions(daemon);
            let mut d = daemon.lock().unwrap();
            let Ok(Some(service)) = ServiceSettings::load(&cfg.data_dir) else {
                return ControlSocketResponse::Error {
                    error: "请先设置服务器".into(),
                };
            };
            if !service.sharing
                || !matches!(
                    d.ledger.lock().unwrap().get_host_account_binding(),
                    Ok(None)
                )
            {
                return ControlSocketResponse::Error {
                    error: "请先开启本机共享".into(),
                };
            }
            if permissions.and_then(|p| p.require_control()).is_err() {
                return ControlSocketResponse::Error {
                    error: "请解锁本机并允许屏幕录制和辅助功能".into(),
                };
            }
            let pk = d.identity.public_key_bytes();
            d.current_pairing = Some(PairingToken {
                host_id: private_host_id(&pk),
                host_name: cfg.host_name.clone(),
                signal_url: service.signal_url,
                host_pubkey: pk,
                code_6digit: format!("{:08}", rand::rngs::OsRng.gen_range(0..100_000_000u32)),
                // Leave room for a small clock difference with the relay's 300s cap.
                expires_at_unix: unix_now() + 295,
            });
            d.pairing_published = false;
            ControlSocketResponse::Ack { ok: true }
        }
        Ok(ControlSocketRequest::StartPairing) => {
            if !matches!(ServiceSettings::load(&cfg.data_dir), Ok(None)) {
                return ControlSocketResponse::Error {
                    error: "请从私有服务首页生成授权码".into(),
                };
            }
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
            match trusted_devices(&cfg.data_dir, &ledger) {
                Ok(list) => ControlSocketResponse::Devices(list),
                Err(error) => ControlSocketResponse::Error { error },
            }
        }
        Ok(ControlSocketRequest::RevokeDevice { device_id }) => {
            let outcome = {
                let d = daemon.lock().unwrap();
                let res =
                    revoke_trusted_device(&cfg.data_dir, &mut d.ledger.lock().unwrap(), &device_id);
                if matches!(res, Ok(true)) {
                    d.session_abort_notify.notify_waiters();
                }
                res
            };
            refresh_network(daemon);
            match outcome {
                Ok(ok) => ControlSocketResponse::Ack { ok },
                Err(error) => ControlSocketResponse::Error { error },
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
            let bound = (|| -> anyhow::Result<()> {
                let owner_pk_vec = STANDARD.decode(&owner_pubkey_b64)?;
                let owner_pk: [u8; 32] = owner_pk_vec
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("owner_pubkey_b64 must be 32 bytes"))?;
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
                let cert_host_pk_b64 = cert
                    .host_pubkey_b64
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("device_cert missing host_pubkey_b64"))?;
                let cert_host_pk = STANDARD.decode(cert_host_pk_b64)?;
                if cert_host_pk.as_slice() != d.identity.public_key_bytes() {
                    bail!("device_cert host_pubkey_b64 does not match local HostIdentity");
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
            })();
            drop(d);
            refresh_network(daemon);
            match bound {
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
                    drop(d);
                    refresh_network(daemon);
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
    }
}

/// Ends a running session and puts windows and displays back, because this process may never start
/// again. The signaling loop closes the connection first, so the controlling device learns about it
/// at once instead of after a network timeout.
pub async fn settle_before_exit(daemon: &Mutex<HostDaemon>) {
    if let Ok(d) = daemon.lock() {
        d.account_reload_notify.notify_waiters();
    }
    for _ in 0..50 {
        if !daemon
            .lock()
            .is_ok_and(|d| d.active_controller_id.is_some())
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    if let Ok(mut d) = daemon.lock() {
        let _ = d.end_session_and_restore();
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

// ---------------------------------------------------------------------------
// Windows named-pipe transport.
//
// Security boundary, mirroring the Unix transport's guarantees (0600 socket in
// a 0700 directory + same-peer-uid gate):
//   1. The pipe is created with an explicit DACL that admits ONLY the daemon
//      process's own user SID with GENERIC_READ|GENERIC_WRITE (no SYSTEM, no
//      Administrators, no Everyone) — the ACL equivalent of the Unix 0600
//      socket file, and deliberately stricter than the default pipe security,
//      which would let other users open read handles.
//   2. PIPE_REJECT_REMOTE_CLIENTS refuses any client arriving over the network
//      (SMB) at connect time.
//   3. On every accepted connection the client process's token user SID is
//      queried (GetNamedPipeClientProcessId + OpenProcess + TokenUser) and
//      must equal the daemon's own user SID — the exact analogue of the Unix
//      peer_cred().uid() check. Any FFI failure in this check rejects the
//      client (fail closed).
//   4. FILE_FLAG_FIRST_PIPE_INSTANCE makes the daemon refuse to start when the
//      pipe name is already owned by anyone else (collision guard; see the
//      endpoint derivation notes). Unlike the Unix path, a second daemon never
//      silently hijacks an existing endpoint.
// If any of these boundaries cannot be established (SID lookup fails, SD/ACL
// setup fails, CreateNamedPipeW fails), serving aborts with an error instead
// of falling back to default (more permissive) pipe security.
// ---------------------------------------------------------------------------

#[cfg(windows)]
use windows_sys::Win32::Security::{PSID, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR};

#[cfg(windows)]
async fn serve_windows_control_pipe(
    pipe_name: &str,
    daemon: Arc<Mutex<HostDaemon>>,
    config: HostDaemonConfig,
) -> anyhow::Result<()> {
    use std::os::windows::io::AsRawHandle as _;

    use tokio::net::windows::named_pipe::NamedPipeServer;

    let security = PipeSecurity::for_current_user()?;
    let mut server: NamedPipeServer = create_pipe_instance(pipe_name, true, &security)?;
    loop {
        server.connect().await?;
        if !client_is_same_user(server.as_raw_handle(), security.user_sid()) {
            // Same-user gate failed: drop the connection exactly like the
            // Unix transport skips a foreign-peer-uid client.
            let rejected = server;
            server = create_pipe_instance(pipe_name, false, &security)?;
            drop(rejected);
            continue;
        }
        let client = server;
        // Replenish the listener slot before handling the accepted client so
        // concurrent clients never see a fully-busy pipe for long.
        server = create_pipe_instance(pipe_name, false, &security)?;
        let daemon = Arc::clone(&daemon);
        let cfg = config.clone();
        tokio::spawn(serve_pipe_connection(client, daemon, cfg));
    }
}

#[cfg(windows)]
async fn serve_pipe_connection(
    stream: tokio::net::windows::named_pipe::NamedPipeServer,
    daemon: Arc<Mutex<HostDaemon>>,
    cfg: HostDaemonConfig,
) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let mut stream = stream;
    let mut acc: Vec<u8> = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match stream.read(&mut buf).await {
            Ok(0) | Err(_) => {
                // EOF: a trailing line without '\n' is still dispatched, the
                // same way tokio's lines() hands an unterminated tail to the
                // Unix transport before reporting end-of-stream.
                if acc.is_empty() {
                    return;
                }
                let Ok(line) = std::str::from_utf8(&acc) else {
                    return;
                };
                let resp = dispatch_control_line(line, &daemon, &cfg);
                if let Ok(mut out) = serde_json::to_string(&resp) {
                    out.push('\n');
                    let _ = stream.write_all(out.as_bytes()).await;
                }
                return;
            }
            Ok(n) => acc.extend_from_slice(&buf[..n]),
        }
        while let Some(nl) = acc.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = acc.drain(..=nl).collect();
            // Invalid UTF-8 ends the connection, matching the Unix
            // transport's lines() error behavior.
            let Ok(line) = std::str::from_utf8(&line[..nl]) else {
                return;
            };
            let resp = dispatch_control_line(line, &daemon, &cfg);
            if let Ok(mut out) = serde_json::to_string(&resp) {
                out.push('\n');
                if stream.write_all(out.as_bytes()).await.is_err() {
                    return;
                }
            }
        }
    }
}

#[cfg(windows)]
fn create_pipe_instance(
    pipe_name: &str,
    first: bool,
    security: &PipeSecurity,
) -> anyhow::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    use std::os::windows::ffi::OsStrExt as _;

    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, GetLastError, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Pipes::{CreateNamedPipeW, PIPE_UNLIMITED_INSTANCES};

    // Cross-check the frozen ABI literals in control_pipe_modes against the
    // windows-sys bindings actually passed to the OS.
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Pipes::{
        PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
    };
    debug_assert_eq!(0x3, PIPE_ACCESS_DUPLEX);
    debug_assert_eq!(0x4000_0000, FILE_FLAG_OVERLAPPED);
    debug_assert_eq!(0x0008_0000, FILE_FLAG_FIRST_PIPE_INSTANCE);
    debug_assert_eq!(0x0, PIPE_TYPE_BYTE);
    debug_assert_eq!(0x0, PIPE_READMODE_BYTE);
    debug_assert_eq!(0x0, PIPE_WAIT);
    debug_assert_eq!(0x8, PIPE_REJECT_REMOTE_CLIENTS);

    let wide: Vec<u16> = std::ffi::OsStr::new(pipe_name)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let (open_mode, pipe_mode) = control_pipe_modes(first);
    let handle = unsafe {
        CreateNamedPipeW(
            wide.as_ptr(),
            open_mode,
            pipe_mode,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            security.as_ptr(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        let err = unsafe { GetLastError() };
        if first && err == ERROR_ACCESS_DENIED {
            // FILE_FLAG_FIRST_PIPE_INSTANCE collision: the name is owned by
            // someone else. Fail loudly — never attach to a foreign pipe.
            anyhow::bail!(
                "cannot create control pipe {pipe_name}: the name is already \
                 owned by another process (win32 error {err}); either another \
                 openuu-hostd instance is running for this data directory, or \
                 another process has taken the name; refusing to serve"
            );
        }
        anyhow::bail!("CreateNamedPipeW failed for {pipe_name} (win32 error {err})");
    }
    // tokio's inherent from_raw_handle registers the overlapped handle with
    // the current runtime's IO driver and reports io::Result.
    unsafe { tokio::net::windows::named_pipe::NamedPipeServer::from_raw_handle(handle) }.map_err(
        |e| {
            anyhow::anyhow!(
                "registering control pipe {pipe_name} with the tokio runtime failed: {e}"
            )
        },
    )
}

/// Per-connection check that the connected client process runs as the same
/// user as the daemon — the Windows analogue of the Unix `peer_cred().uid()`
/// gate. Returns false (reject) on any failure, including the client process
/// having already exited before the check.
#[cfg(windows)]
fn client_is_same_user(pipe: std::os::windows::io::RawHandle, my_sid: PSID) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Security::{
        EqualSid, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    unsafe {
        let mut pid = 0u32;
        if GetNamedPipeClientProcessId(pipe, &mut pid) == 0 {
            return false;
        }
        let hproc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if hproc.is_null() {
            return false;
        }
        let mut htoken = std::ptr::null_mut();
        let mut ok = OpenProcessToken(hproc, TOKEN_QUERY, &mut htoken) != 0;
        if ok {
            let mut len = 0u32;
            // First call is a size query and fails by design.
            let _ = GetTokenInformation(htoken, TokenUser, std::ptr::null_mut(), 0, &mut len);
            if len > 0 {
                // u64-backed storage: dereferenced as TOKEN_USER, which
                // needs alignment for its pointer member.
                let mut buf = zeroed_aligned_bytes(len as usize);
                ok = GetTokenInformation(
                    htoken,
                    TokenUser,
                    buf.as_mut_ptr() as *mut std::ffi::c_void,
                    len,
                    &mut len,
                ) != 0
                    && {
                        let sid = (*(buf.as_ptr() as *const TOKEN_USER)).User.Sid;
                        !sid.is_null() && EqualSid(sid, my_sid) != 0
                    };
            } else {
                ok = false;
            }
            CloseHandle(htoken);
        }
        CloseHandle(hproc);
        ok
    }
}

/// Holds the SECURITY_ATTRIBUTES (plus the security descriptor, ACL and
/// token buffers they point into) alive for the lifetime of the serving loop.
/// Every buffer is heap-allocated (Box/Vec) so the pointers recorded inside
/// `sa` and `sd` stay valid no matter where the struct itself is moved.
#[cfg(windows)]
struct PipeSecurity {
    /// TOKEN_USER query buffer (u64-backed for struct alignment);
    /// `sid` points into it.
    _sid_buf: Vec<u64>,
    sid: PSID,
    /// Security descriptor; `sa.lpSecurityDescriptor` points into it and
    /// keeps it alive, so the field itself is never read directly.
    _sd: Box<SECURITY_DESCRIPTOR>,
    _acl_buf: Vec<u64>,
    sa: SECURITY_ATTRIBUTES,
}

// The raw pointers (self.sid, sa.lpSecurityDescriptor, and the owner/DACL
// pointers inside *sd) all target this struct's OWN heap allocations, which
// stay put when the struct itself moves across threads — as tokio does with
// the serve future between awaits on the multi-thread runtime. Access is
// sequential and immutable during the serving loop, so moving is sound.
#[cfg(windows)]
unsafe impl Send for PipeSecurity {}

// Compile-time enforcement in every windows-gnu cargo check: the serving
// state must stay Send, or holding it across await points makes the whole
// serve future non-Send and breaks spawning on the multi-thread runtime.
#[cfg(windows)]
#[allow(dead_code)]
fn _assert_pipe_security_send() {
    fn is_send<T: Send>() {}
    is_send::<PipeSecurity>();
}

#[cfg(windows)]
impl PipeSecurity {
    /// Builds a security descriptor whose DACL grants only the current
    /// process's user GENERIC_READ|GENERIC_WRITE on the pipe.
    fn for_current_user() -> anyhow::Result<PipeSecurity> {
        use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE};
        use windows_sys::Win32::Security::{
            ACCESS_ALLOWED_ACE, ACL, ACL_REVISION, AddAccessAllowedAceEx, GetLengthSid,
            GetTokenInformation, InitializeAcl, InitializeSecurityDescriptor, PSECURITY_DESCRIPTOR,
            SetSecurityDescriptorDacl, SetSecurityDescriptorOwner, TOKEN_QUERY, TOKEN_USER,
            TokenUser,
        };
        use windows_sys::Win32::System::SystemServices::SECURITY_DESCRIPTOR_REVISION;
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        unsafe {
            let mut htoken: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut htoken) == 0 {
                anyhow::bail!(
                    "OpenProcessToken failed (win32 error {}); \
                     cannot restrict the control pipe to the current user",
                    windows_sys::Win32::Foundation::GetLastError()
                );
            }
            let mut len = 0u32;
            // Size query; fails with ERROR_INSUFFICIENT_BUFFER by design.
            let _ = GetTokenInformation(htoken, TokenUser, std::ptr::null_mut(), 0, &mut len);
            if len == 0 {
                CloseHandle(htoken);
                anyhow::bail!("GetTokenInformation size query failed; cannot build pipe DACL");
            }
            let mut sid_buf = zeroed_aligned_bytes(len as usize);
            let ok = GetTokenInformation(
                htoken,
                TokenUser,
                sid_buf.as_mut_ptr() as *mut std::ffi::c_void,
                len,
                &mut len,
            ) != 0;
            CloseHandle(htoken);
            if !ok {
                anyhow::bail!(
                    "GetTokenInformation failed (win32 error {}); cannot build pipe DACL",
                    windows_sys::Win32::Foundation::GetLastError()
                );
            }
            // The buffer is u64-backed, so dereferencing it as TOKEN_USER is
            // aligned for the struct's pointer member.
            let sid = (*(sid_buf.as_ptr() as *const TOKEN_USER)).User.Sid;
            if sid.is_null() {
                anyhow::bail!("process token has no user SID; cannot build pipe DACL");
            }

            // Standard single-ACE ACL size formula.
            let acl_len = std::mem::size_of::<ACL>() as u32
                + std::mem::size_of::<ACCESS_ALLOWED_ACE>() as u32
                + GetLengthSid(sid)
                - std::mem::size_of::<u32>() as u32;
            let mut acl_buf = zeroed_aligned_bytes(acl_len as usize);
            let acl = acl_buf.as_mut_ptr() as *mut ACL;
            if InitializeAcl(acl, acl_len, ACL_REVISION) == 0 {
                anyhow::bail!(
                    "InitializeAcl failed (win32 error {}); cannot build pipe DACL",
                    windows_sys::Win32::Foundation::GetLastError()
                );
            }
            if AddAccessAllowedAceEx(acl, ACL_REVISION, 0, GENERIC_READ | GENERIC_WRITE, sid) == 0 {
                anyhow::bail!(
                    "AddAccessAllowedAceEx failed (win32 error {}); cannot build pipe DACL",
                    windows_sys::Win32::Foundation::GetLastError()
                );
            }

            let mut _sd = Box::new(std::mem::zeroed::<SECURITY_DESCRIPTOR>());
            if InitializeSecurityDescriptor(
                _sd.as_mut() as *mut SECURITY_DESCRIPTOR as PSECURITY_DESCRIPTOR,
                SECURITY_DESCRIPTOR_REVISION,
            ) == 0
            {
                anyhow::bail!(
                    "InitializeSecurityDescriptor failed (win32 error {}); cannot build pipe DACL",
                    windows_sys::Win32::Foundation::GetLastError()
                );
            }
            if SetSecurityDescriptorOwner(
                _sd.as_mut() as *mut SECURITY_DESCRIPTOR as PSECURITY_DESCRIPTOR,
                sid,
                0,
            ) == 0
            {
                anyhow::bail!(
                    "SetSecurityDescriptorOwner failed (win32 error {}); cannot build pipe DACL",
                    windows_sys::Win32::Foundation::GetLastError()
                );
            }
            if SetSecurityDescriptorDacl(
                _sd.as_mut() as *mut SECURITY_DESCRIPTOR as PSECURITY_DESCRIPTOR,
                1,
                acl,
                0,
            ) == 0
            {
                anyhow::bail!(
                    "SetSecurityDescriptorDacl failed (win32 error {}); cannot build pipe DACL",
                    windows_sys::Win32::Foundation::GetLastError()
                );
            }

            let sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                // Points into the heap-stable Box; stays valid when
                // PipeSecurity is moved.
                lpSecurityDescriptor: (&*_sd as *const SECURITY_DESCRIPTOR)
                    as *mut std::ffi::c_void,
                bInheritHandle: 0,
            };
            Ok(PipeSecurity {
                _sid_buf: sid_buf,
                sid,
                _sd,
                _acl_buf: acl_buf,
                sa,
            })
        }
    }

    fn as_ptr(&self) -> *const SECURITY_ATTRIBUTES {
        &self.sa as *const _
    }

    fn user_sid(&self) -> PSID {
        self.sid
    }
}

#[cfg(test)]
mod endpoint_tests {
    use super::*;

    #[test]
    fn control_pipe_modes_put_reject_remote_in_pipe_mode_not_open_mode() {
        // dwPipeMode is where CreateNamedPipeW expects the remote-client
        // policy: dwOpenMode=0x8 (the same bit value) is silently ignored
        // and would leave the pipe reachable over SMB.
        let (open_mode, pipe_mode) = control_pipe_modes(true);
        assert_eq!(
            open_mode & 0x8,
            0,
            "reject-remote bit must not be in dwOpenMode"
        );
        assert_eq!(
            pipe_mode & 0x8,
            0x8,
            "reject-remote bit must be in dwPipeMode"
        );
        assert_eq!(
            pipe_mode, 0x8,
            "pipe mode: byte type/readmode (0x0) + reject-remote only"
        );
        assert_eq!(open_mode & 0x3, 0x3, "duplex access");
        assert_eq!(
            open_mode & 0x4000_0000,
            0x4000_0000,
            "overlapped io required by tokio"
        );
        assert_eq!(
            open_mode & 0x0008_0000,
            0x0008_0000,
            "first instance carries the collision guard"
        );
        let (open_mode2, _) = control_pipe_modes(false);
        assert_eq!(
            open_mode2 & 0x0008_0000,
            0,
            "replacement instances must not claim first-instance"
        );
    }

    #[test]
    fn ffi_buffers_are_aligned_for_struct_dereference() {
        // TOKEN_USER embeds a pointer and ACL embeds u32s: both need
        // alignment Vec<u8> never guarantees. The backing store must also
        // always round up to full buffer capacity.
        for len in [1usize, 7, 8, 9, 40, 512] {
            let buf = zeroed_aligned_bytes(len);
            assert_eq!(buf.as_ptr() as usize % 8, 0);
            assert!(buf.len() * 8 >= len);
        }
    }
}
