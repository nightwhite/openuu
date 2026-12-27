pub mod account_api;
mod network;
mod private;
pub use private::build_private_router;
pub mod storage;
#[doc(hidden)]
pub mod testsupport;
pub mod webauthn;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, Mac as _};
use openuu_core::account::{OwnerId, RevocationEvent};
use openuu_core::protocol::{
    DeviceActor, DevicePlatform, DirectoryDeviceSummary, SignalMessage,
    WINDOWS_PLATFORM_CAPABILITY_HEADER,
};
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use tokio::sync::{Notify, RwLock, mpsc, watch};
use tokio::time::{Instant, interval_at, sleep, sleep_until, timeout};

use crate::account_api::{
    authenticate_bearer, device_record_to_summary, extract_bearer_token, now_unix,
};
use crate::storage::{DeviceRecord, SignalStorage};
use crate::webauthn::{WebAuthnConfig, WebAuthnVerifier};

#[derive(Debug, Clone)]
pub struct SignalConfig {
    pub bind_addr: SocketAddr,
    pub stun_urls: Vec<String>,
    pub turn_urls: Vec<String>,
    pub turn_shared_secret: Option<String>,
    pub turn_ttl_secs: u64,
    pub database_url: String,
    pub webauthn: WebAuthnConfig,
    pub allow_legacy_mode: bool,
    pub trust_proxy_headers: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnCredentials {
    pub username: String,
    pub credential: String,
    pub ttl_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IceConfigResponse {
    pub stun: Vec<String>,
    pub turn: Vec<TurnServerEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnServerEntry {
    pub urls: Vec<String>,
    pub username: String,
    pub credential: String,
    pub ttl_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostPresence {
    pub host_id: String,
    pub host_name: String,
    pub host_pubkey_b64: String,
}

#[derive(Clone)]
pub struct HostEntry {
    pub presence: HostPresence,
    pub tx: mpsc::Sender<WsOut>,
}

#[derive(Debug, Clone)]
pub enum WsOut {
    Text(String),
    CloseWithText(String),
    /// Close this socket unless it sends something in time, else notify.
    Probe(Duration, Arc<Notify>),
}

/// How long `/ws` waits before it gives up on a socket.
#[derive(Debug, Clone, Copy)]
pub struct Liveness {
    pub ping_every: Duration,
    /// A socket that sends nothing for this long is closed.
    pub silent: Duration,
    /// Time to answer a ping before a new socket takes a controller's place.
    pub controller_probe: Duration,
    /// Longer: a Mac reads nothing for 8 s or more while it answers an offer.
    pub host_probe: Duration,
}

impl Default for Liveness {
    fn default() -> Self {
        Self {
            ping_every: network::PING_INTERVAL,
            silent: network::SILENT,
            controller_probe: Duration::from_secs(3),
            host_probe: Duration::from_secs(12),
        }
    }
}

const MAX_CONTROLLER_CONNS_PER_DEVICE: usize = 4;

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub owner_id: OwnerId,
    pub device_id: Option<String>,
    pub actor: Option<DeviceActor>,
    pub master_verified: bool,
    pub expires_at: i64,
    pub client_ip: Option<IpAddr>,
    pub issued_seq: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChallengeFlow {
    Recovery,
    Device,
    PasskeyRegister,
    PasskeyLogin,
}

#[derive(Debug, Clone)]
pub enum PendingChallenge {
    Recovery {
        owner_pubkey: [u8; 32],
        challenge: [u8; 32],
        expires_at: i64,
    },
    Device {
        device_id: String,
        actor: DeviceActor,
        nonce: [u8; 32],
        expires_at: i64,
    },
    PasskeyRegister {
        owner_pubkey: Option<[u8; 32]>,
        challenge_b64url: String,
        authed_owner_id: Option<OwnerId>,
        expires_at: i64,
    },
    PasskeyLogin {
        challenge_b64url: String,
        expires_at: i64,
    },
}

impl PendingChallenge {
    pub fn expires_at(&self) -> i64 {
        match self {
            Self::Recovery { expires_at, .. }
            | Self::Device { expires_at, .. }
            | Self::PasskeyRegister { expires_at, .. }
            | Self::PasskeyLogin { expires_at, .. } => *expires_at,
        }
    }

    pub fn flow(&self) -> ChallengeFlow {
        match self {
            Self::Recovery { .. } => ChallengeFlow::Recovery,
            Self::Device { .. } => ChallengeFlow::Device,
            Self::PasskeyRegister { .. } => ChallengeFlow::PasskeyRegister,
            Self::PasskeyLogin { .. } => ChallengeFlow::PasskeyLogin,
        }
    }
}

#[derive(Debug, Clone)]
pub struct StoredChallenge {
    pub challenge: PendingChallenge,
    pub scope_key: Option<String>,
    pub client_ip: Option<IpAddr>,
    pub issued_seq: u64,
}

#[derive(Debug, Clone)]
pub struct QrSlotEntry {
    pub owner_id: OwnerId,
    pub envelope: serde_json::Value,
    pub expires_at: i64,
    pub client_ip: Option<IpAddr>,
    pub issued_seq: u64,
}

type ForceCloseTx = watch::Sender<Option<Vec<String>>>;

#[derive(Clone)]
pub struct AccountPeerEntry {
    pub conn_id: u64,
    pub device_id: String,
    pub actor: DeviceActor,
    pub supports_windows: bool,
    pub revocation_acked_seq: u64,
    pub required_revocation_seq: u64,
    pub control_target_host: Option<String>,
    pub tx: mpsc::Sender<WsOut>,
    pub force_close_tx: ForceCloseTx,
}

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<SignalConfig>,
    pub liveness: Liveness,
    pub storage: SignalStorage,
    pub webauthn: Arc<WebAuthnVerifier>,
    pub sessions: Arc<RwLock<HashMap<String, SessionInfo>>>,
    pub auth_challenges: Arc<RwLock<HashMap<String, StoredChallenge>>>,
    pub qr_slots: Arc<RwLock<HashMap<String, QrSlotEntry>>>,
    pub account_peers: Arc<RwLock<HashMap<String, Vec<AccountPeerEntry>>>>,
    pub hosts: Arc<RwLock<HashMap<String, HostEntry>>>,
    pub controllers: Arc<RwLock<HashMap<String, mpsc::Sender<WsOut>>>>,
    private: Option<Arc<tokio::sync::Mutex<private::Registry>>>,
    next_conn_id: Arc<AtomicU64>,
    next_item_seq: Arc<AtomicU64>,
}

pub(crate) fn supports_windows_platform(headers: &HeaderMap) -> bool {
    headers
        .get(WINDOWS_PLATFORM_CAPABILITY_HEADER)
        .is_some_and(|value| value == "1")
}

pub(crate) fn filter_supported_devices(
    devices: &mut Vec<DirectoryDeviceSummary>,
    supports_windows: bool,
) {
    if !supports_windows {
        devices.retain(|device| device.platform != DevicePlatform::Windows);
    }
}

impl AppState {
    pub async fn new(config: SignalConfig) -> Result<Self> {
        let storage = SignalStorage::connect(&config.database_url).await?;
        let webauthn = Arc::new(WebAuthnVerifier::new(config.webauthn.clone()));
        Ok(Self {
            config: Arc::new(config),
            liveness: Liveness::default(),
            storage,
            webauthn,
            sessions: Arc::new(RwLock::new(HashMap::new())),
            auth_challenges: Arc::new(RwLock::new(HashMap::new())),
            qr_slots: Arc::new(RwLock::new(HashMap::new())),
            account_peers: Arc::new(RwLock::new(HashMap::new())),
            hosts: Arc::new(RwLock::new(HashMap::new())),
            controllers: Arc::new(RwLock::new(HashMap::new())),
            private: None,
            next_conn_id: Arc::new(AtomicU64::new(1)),
            next_item_seq: Arc::new(AtomicU64::new(1)),
        })
    }

    fn alloc_conn_id(&self) -> u64 {
        self.next_conn_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn alloc_item_seq(&self) -> u64 {
        self.next_item_seq.fetch_add(1, Ordering::Relaxed)
    }

    pub async fn is_device_online_for_owner(&self, owner_id: &OwnerId, rec: &DeviceRecord) -> bool {
        let peers = self.account_peers.read().await;
        peers
            .get(owner_id.as_str())
            .is_some_and(|list| device_online_in_peers(list, rec))
    }

    pub async fn build_directory_summaries(
        &self,
        owner_id: &OwnerId,
    ) -> Result<Vec<DirectoryDeviceSummary>> {
        let records = self.storage.list_devices(owner_id, false).await?;
        let peers = self.account_peers.read().await;
        let owner_peers = peers
            .get(owner_id.as_str())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        Ok(records
            .iter()
            .map(|r| device_record_to_summary(r, device_online_in_peers(owner_peers, r)))
            .collect())
    }

    pub async fn broadcast_directory_snapshot(&self, owner_id: &OwnerId) {
        let Ok(devices) = self.build_directory_summaries(owner_id).await else {
            return;
        };
        let targets: Vec<(u64, bool, mpsc::Sender<WsOut>, ForceCloseTx)> = {
            let peers = self.account_peers.read().await;
            peers
                .get(owner_id.as_str())
                .map(|list| {
                    list.iter()
                        .map(|p| {
                            (
                                p.revocation_acked_seq,
                                p.supports_windows,
                                p.tx.clone(),
                                p.force_close_tx.clone(),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        for (acked_seq, supports_windows, tx, force_close_tx) in targets {
            let Ok(snapshot) = self.storage.start_revocation(owner_id, acked_seq).await else {
                continue;
            };
            let mut visible_devices = devices.clone();
            filter_supported_devices(&mut visible_devices, supports_windows);
            let msg = SignalMessage::DeviceDirectorySnapshot {
                devices: visible_devices,
                revocations: snapshot.missing_events,
                max_revocation_seq: snapshot.next_seq - 1,
            };
            if let Ok(payload) = serde_json::to_string(&msg) {
                deliver_or_evict_slow_peer(&tx, &force_close_tx, WsOut::Text(payload)).await;
            }
        }
    }

    pub async fn broadcast_owner_message(
        &self,
        owner_id: &OwnerId,
        exclude_conn_id: Option<u64>,
        msg: &SignalMessage,
    ) {
        let Ok(payload) = serde_json::to_string(msg) else {
            return;
        };
        let targets: Vec<(mpsc::Sender<WsOut>, ForceCloseTx)> = {
            let peers = self.account_peers.read().await;
            peers
                .get(owner_id.as_str())
                .map(|list| {
                    list.iter()
                        .filter(|p| exclude_conn_id != Some(p.conn_id))
                        .map(|p| (p.tx.clone(), p.force_close_tx.clone()))
                        .collect()
                })
                .unwrap_or_default()
        };
        for (tx, force_close_tx) in targets {
            deliver_or_evict_slow_peer(&tx, &force_close_tx, WsOut::Text(payload.clone())).await;
        }
    }

    pub async fn kick_and_broadcast_revocation(&self, owner_id: &OwnerId, event: &RevocationEvent) {
        let kick_payload = serde_json::to_string(&SignalMessage::Error {
            code: "device_revoked".into(),
            message: "device has been revoked".into(),
            host_id: None,
            device_id: Some(event.revoked_device_id.clone()),
        })
        .unwrap_or_default();
        let sync_payload = serde_json::to_string(&SignalMessage::RevocationSync {
            events: vec![event.clone()],
        })
        .unwrap_or_default();

        let (kicked, others): (Vec<ForceCloseTx>, Vec<(mpsc::Sender<WsOut>, ForceCloseTx)>) = {
            let mut peers = self.account_peers.write().await;
            let mut k = Vec::new();
            let mut o = Vec::new();
            if let Some(list) = peers.get_mut(owner_id.as_str()) {
                let mut kept = Vec::with_capacity(list.len());
                for mut peer in list.drain(..) {
                    if peer.device_id == event.revoked_device_id {
                        k.push(peer.force_close_tx);
                    } else {
                        peer.required_revocation_seq = peer.required_revocation_seq.max(event.seq);
                        o.push((peer.tx.clone(), peer.force_close_tx.clone()));
                        kept.push(peer);
                    }
                }
                *list = kept;
            }
            (k, o)
        };

        let kick_frames = vec![sync_payload.clone(), kick_payload];
        for close_tx in kicked {
            let _ = close_tx.send(Some(kick_frames.clone()));
        }
        for (tx, force_close_tx) in others {
            deliver_or_evict_slow_peer(&tx, &force_close_tx, WsOut::Text(sync_payload.clone()))
                .await;
        }
    }
}

async fn deliver_or_evict_slow_peer(
    tx: &mpsc::Sender<WsOut>,
    force_close_tx: &ForceCloseTx,
    msg: WsOut,
) {
    match tx.try_send(msg) {
        Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
        Err(mpsc::error::TrySendError::Full(pending)) => {
            match tokio::time::timeout(Duration::from_secs(2), tx.send(pending)).await {
                Ok(Ok(())) | Ok(Err(_)) => {}
                Err(_) => {
                    let frame = serde_json::to_string(&SignalMessage::Error {
                        code: "slow_consumer".into(),
                        message: "peer outbound queue saturated; reconnect to resync".into(),
                        host_id: None,
                        device_id: None,
                    })
                    .unwrap_or_default();
                    let _ = force_close_tx.send(Some(vec![frame]));
                }
            }
        }
    }
}

fn device_online_in_peers(peers: &[AccountPeerEntry], rec: &DeviceRecord) -> bool {
    if rec.can_be_controlled {
        peers
            .iter()
            .any(|p| p.device_id == rec.device_id && p.actor == DeviceActor::Host)
    } else {
        peers.iter().any(|p| p.device_id == rec.device_id)
    }
}

/// webrtc-rs, which every Mac uses, relays only over `turn:` URLs with UDP and
/// skips all others.
pub fn relays_over_udp(url: &str) -> bool {
    url.strip_prefix("turn:").is_some_and(|rest| {
        rest.split_once('?')
            .is_none_or(|(_, query)| query == "transport=udp")
    })
}

pub fn mint_turn_credentials(
    secret: &str,
    user_id: &str,
    now_unix: u64,
    ttl_secs: u64,
) -> TurnCredentials {
    let expiry = now_unix.saturating_add(ttl_secs);
    let username = format!("{expiry}:{user_id}");
    let mut mac = Hmac::<Sha1>::new_from_slice(secret.as_bytes())
        .expect("HMAC-SHA1 accepts arbitrary key lengths");
    mac.update(username.as_bytes());
    let credential = STANDARD.encode(mac.finalize().into_bytes());
    TurnCredentials {
        username,
        credential,
        ttl_secs,
    }
}

#[derive(Debug, Deserialize)]
struct IceQuery {
    user: Option<String>,
    host_id: Option<String>,
}

async fn healthz() -> &'static str {
    "ok"
}

async fn list_hosts(State(state): State<AppState>) -> Result<Json<Vec<HostPresence>>, StatusCode> {
    if !state.config.allow_legacy_mode {
        return Err(StatusCode::NOT_FOUND);
    }
    let hosts = state.hosts.read().await;
    let list = hosts.values().map(|e| e.presence.clone()).collect();
    Ok(Json(list))
}

async fn ice_config(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<IceQuery>,
) -> Result<Json<IceConfigResponse>, StatusCode> {
    let user = if extract_bearer_token(&headers).is_some() {
        let session = authenticate_bearer(&state, &headers)
            .await
            .map_err(|_| StatusCode::UNAUTHORIZED)?;
        query
            .user
            .filter(|u| !u.trim().is_empty())
            .or(session.device_id)
            .unwrap_or_else(|| session.owner_id.as_str().to_string())
    } else if state.config.allow_legacy_mode {
        let host_id = query
            .host_id
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .ok_or(StatusCode::FORBIDDEN)?;
        let online = match &state.private {
            Some(registry) => registry.lock().await.online(host_id),
            None => state.hosts.read().await.contains_key(host_id),
        };
        if !online {
            return Err(StatusCode::FORBIDDEN);
        }
        query
            .user
            .filter(|u| !u.trim().is_empty())
            .unwrap_or_else(|| "openuu-peer".to_string())
    } else {
        return Err(StatusCode::UNAUTHORIZED);
    };

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let turn = match (
        &state.config.turn_shared_secret,
        state.config.turn_urls.is_empty(),
    ) {
        (Some(secret), false) => {
            let creds = mint_turn_credentials(secret, &user, now, state.config.turn_ttl_secs);
            vec![TurnServerEntry {
                urls: state.config.turn_urls.clone(),
                username: creds.username,
                credential: creds.credential,
                ttl_secs: creds.ttl_secs,
            }]
        }
        _ => Vec::new(),
    };

    Ok(Json(IceConfigResponse {
        stun: state.config.stun_urls.clone(),
        turn,
    }))
}

async fn ws_handler(
    State(state): State<AppState>,
    account_api::MaybeClientIp(client_ip): account_api::MaybeClientIp,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    let supports_windows = supports_windows_platform(&headers);
    let ws = if state.private.is_some() {
        ws.max_message_size(128 * 1024)
    } else {
        ws
    };
    ws.on_upgrade(move |socket| handle_ws_socket(state, socket, supports_windows, client_ip))
}

#[derive(Clone, PartialEq, Eq)]
enum PeerRole {
    Unbound,
    LegacyHost(String),
    LegacyController {
        host_id: String,
        device_id: String,
    },
    AccountPeer {
        conn_id: u64,
        owner_id: OwnerId,
        device_id: String,
        actor: DeviceActor,
    },
}

async fn send_error(tx: &mpsc::Sender<WsOut>, code: &str, message: &str) {
    let err = SignalMessage::Error {
        code: code.to_string(),
        message: message.to_string(),
        host_id: None,
        device_id: None,
    };
    if let Ok(json) = serde_json::to_string(&err) {
        let _ = tx.try_send(WsOut::Text(json));
    }
}

async fn close_socket_with_error(socket: &mut WebSocket, code: &str, message: &str) {
    let err = SignalMessage::Error {
        code: code.to_string(),
        message: message.to_string(),
        host_id: None,
        device_id: None,
    };
    if let Ok(json) = serde_json::to_string(&err) {
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            socket.send(Message::Text(json.into())),
        )
        .await;
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), socket.send(Message::Close(None))).await;
}

/// Writing to a dead socket can stall for minutes, so it has a limit too.
async fn send_within(socket: &mut WebSocket, message: Message, limit: Duration) -> bool {
    matches!(timeout(limit, socket.send(message)).await, Ok(Ok(())))
}

/// Ping the socket that holds a slot and close it if it does not answer. The
/// slot of a closed socket is free again when this returns.
async fn evict_if_silent(holder: &mpsc::Sender<WsOut>, within: Duration) {
    let answered = Arc::new(Notify::new());
    if holder
        .try_send(WsOut::Probe(within, Arc::clone(&answered)))
        .is_err()
    {
        return;
    }
    tokio::select! {
        () = answered.notified() => {}
        () = holder.closed() => {}
        // Its task is stuck elsewhere. The silence limit ends it later.
        () = sleep(within * 2) => {}
    }
}

async fn forward_to_legacy_host(
    state: &AppState,
    tx: &mpsc::Sender<WsOut>,
    host_id: &str,
    raw: &str,
) {
    let target = {
        let hosts = state.hosts.read().await;
        hosts.get(host_id).map(|h| h.tx.clone())
    };
    match target {
        Some(host_tx) => {
            if host_tx.send(WsOut::Text(raw.to_string())).await.is_err() {
                send_error(tx, "host_offline", "target host disconnected").await;
            }
        }
        None => {
            send_error(tx, "host_offline", "target host is not connected").await;
        }
    }
}

async fn forward_to_legacy_controller(
    state: &AppState,
    tx: &mpsc::Sender<WsOut>,
    device_id: &str,
    raw: &str,
) {
    let target = {
        let ctrls = state.controllers.read().await;
        ctrls.get(device_id).cloned()
    };
    match target {
        Some(ctrl_tx) => {
            if ctrl_tx.send(WsOut::Text(raw.to_string())).await.is_err() {
                send_error(tx, "controller_offline", "target controller disconnected").await;
            }
        }
        None => {
            send_error(
                tx,
                "controller_offline",
                "target controller is not connected",
            )
            .await;
        }
    }
}

async fn forward_to_account_host(
    state: &AppState,
    tx: &mpsc::Sender<WsOut>,
    owner_id: &OwnerId,
    host_id: &str,
    require_revocation_synced: bool,
    raw: &str,
) {
    let found = {
        let peers = state.account_peers.read().await;
        peers.get(owner_id.as_str()).and_then(|list| {
            list.iter()
                .find(|p| p.device_id == host_id && p.actor == DeviceActor::Host)
                .map(|p| {
                    (
                        p.tx.clone(),
                        p.revocation_acked_seq,
                        p.required_revocation_seq,
                    )
                })
        })
    };
    match found {
        Some((host_tx, acked, required)) => {
            if require_revocation_synced && acked < required {
                send_error(
                    tx,
                    "host_syncing",
                    "target host has not yet acknowledged latest revocations",
                )
                .await;
                return;
            }
            if host_tx.send(WsOut::Text(raw.to_string())).await.is_err() {
                send_error(tx, "host_offline", "target host disconnected").await;
            }
        }
        None => {
            send_error(tx, "host_offline", "target host is not connected").await;
        }
    }
}

async fn forward_to_account_controller(
    state: &AppState,
    tx: &mpsc::Sender<WsOut>,
    owner_id: &OwnerId,
    host_id: &str,
    device_id: &str,
    raw: &str,
) {
    let found = {
        let peers = state.account_peers.read().await;
        peers.get(owner_id.as_str()).and_then(|list| {
            // Prefer the Controller socket that initiated signaling for this
            // host_id so a concurrent directory WebSocket never hijacks
            // WebRTC handshake/ICE frames.
            list.iter()
                .filter(|p| {
                    p.device_id == device_id
                        && p.actor == DeviceActor::Controller
                        && p.control_target_host.as_deref() == Some(host_id)
                })
                .max_by_key(|p| p.conn_id)
                .or_else(|| {
                    list.iter()
                        .filter(|p| p.device_id == device_id && p.actor == DeviceActor::Controller)
                        .max_by_key(|p| p.conn_id)
                })
                .map(|p| p.tx.clone())
        })
    };
    match found {
        Some(ctrl_tx) => {
            if ctrl_tx.send(WsOut::Text(raw.to_string())).await.is_err() {
                send_error(tx, "controller_offline", "target controller disconnected").await;
            }
        }
        None => {
            send_error(
                tx,
                "controller_offline",
                "target controller is not connected",
            )
            .await;
        }
    }
}

/// Outcome of pinning a controller socket to a control session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlBindOutcome {
    /// The socket already targets this host.
    Unchanged,
    /// The socket now targets this host.
    Bound,
}

async fn bind_controller_control_session(
    state: &AppState,
    owner_id: &OwnerId,
    conn_id: u64,
    host_id: &str,
    active_control_host: &mut Option<String>,
) -> ControlBindOutcome {
    if active_control_host.as_deref() == Some(host_id) {
        return ControlBindOutcome::Unchanged;
    }
    {
        let mut peers = state.account_peers.write().await;
        if let Some(list) = peers.get_mut(owner_id.as_str())
            && let Some(entry) = list.iter_mut().find(|p| p.conn_id == conn_id)
        {
            entry.control_target_host = Some(host_id.to_string());
        }
    }
    *active_control_host = Some(host_id.to_string());
    ControlBindOutcome::Bound
}

async fn handle_ws_socket(
    state: AppState,
    mut socket: WebSocket,
    supports_windows: bool,
    client_ip: Option<IpAddr>,
) {
    let (tx, mut rx) = mpsc::channel::<WsOut>(128);
    let (force_close_tx, mut force_close_rx) = watch::channel::<Option<Vec<String>>>(None);
    let mut role = PeerRole::Unbound;
    let mut active_control_host: Option<String> = None;
    let liveness = state.liveness;
    let mut ping = interval_at(Instant::now() + liveness.ping_every, liveness.ping_every);
    let mut silent_at = Instant::now() + liveness.silent;
    let mut probes: Vec<Arc<Notify>> = Vec::new();

    loop {
        tokio::select! {
            biased;
            Ok(()) = force_close_rx.changed() => {
                let frames_opt = force_close_rx.borrow().clone();
                if let Some(frames) = frames_opt {
                    for text in frames {
                        let _ = tokio::time::timeout(
                            Duration::from_secs(2),
                            socket.send(Message::Text(text.into())),
                        )
                        .await;
                    }
                    let _ = tokio::time::timeout(
                        Duration::from_secs(2),
                        socket.send(Message::Close(None)),
                    )
                    .await;
                    break;
                }
            }
            Some(outbound) = rx.recv() => {
                match outbound {
                    WsOut::Text(t) => {
                        if !send_within(&mut socket, Message::Text(t.into()), liveness.silent).await {
                            break;
                        }
                    }
                    WsOut::CloseWithText(t) => {
                        let _ = socket.send(Message::Text(t.into())).await;
                        let _ = socket.send(Message::Close(None)).await;
                        break;
                    }
                    WsOut::Probe(within, answered) => {
                        probes.push(answered);
                        silent_at = silent_at.min(Instant::now() + within);
                        if !send_within(&mut socket, Message::Ping(Bytes::new()), within).await {
                            break;
                        }
                    }
                }
            }
            _ = ping.tick() => {
                if !send_within(&mut socket, Message::Ping(Bytes::new()), liveness.silent).await {
                    break;
                }
            }
            inbound = socket.recv() => {
                let Some(Ok(msg)) = inbound else { break };
                if matches!(msg, Message::Close(_)) {
                    break;
                }
                silent_at = Instant::now() + liveness.silent;
                for answered in probes.drain(..) {
                    answered.notify_one();
                }
                let text = match msg {
                    Message::Text(t) => t.to_string(),
                    Message::Ping(p) => {
                        let _ = socket.send(Message::Pong(p)).await;
                        continue;
                    }
                    _ => continue,
                };
                let Ok(signal) = serde_json::from_str::<SignalMessage>(&text) else {
                    send_error(&tx, "invalid_signal", "malformed signal message").await;
                    continue;
                };
                // A private socket may enter the account flow only before it binds to a peer.
                if let Some(registry) = &state.private
                    && !matches!(role, PeerRole::AccountPeer { .. })
                    && !(role == PeerRole::Unbound && matches!(signal, SignalMessage::AuthSession { .. }))
                {
                    // A new socket may ask for the place of one that died with its network.
                    if role == PeerRole::Unbound {
                        let holder = registry.lock().await.holder(&signal, &liveness);
                        if let Some((holder, within)) = holder {
                            evict_if_silent(&holder, within).await;
                        }
                    }
                    let result = registry.lock().await.route(&mut role, &tx, client_ip, &signal, text);
                    if let Err(code) = result {
                        send_error(&tx, code, code).await;
                    }
                    continue;
                }
                match &signal {
                    SignalMessage::PublishPairing { .. } => {
                        send_error(&tx, "unauthorized", "private host registration required").await;
                    }
                    SignalMessage::AuthSession {
                        session_token,
                        device_id,
                        actor,
                        last_revocation_seq,
                    } => {
                        let now = now_unix();
                        let session = {
                            let sessions = state.sessions.read().await;
                            sessions.get(session_token).cloned()
                        };
                        let Some(session) = session else {
                            close_socket_with_error(&mut socket, "unauthorized", "invalid session token").await;
                            break;
                        };
                        if session.expires_at < now {
                            close_socket_with_error(&mut socket, "session_expired", "session token expired").await;
                            break;
                        }
                        let (Some(bound_dev), Some(bound_actor)) =
                            (session.device_id.as_deref(), session.actor)
                        else {
                            close_socket_with_error(
                                &mut socket,
                                "device_token_required",
                                "WebSocket AuthSession requires a device-bound session token",
                            )
                            .await;
                            break;
                        };
                        if bound_dev != device_id {
                            close_socket_with_error(&mut socket, "unauthorized", "session device_id mismatch").await;
                            break;
                        }
                        if bound_actor != *actor {
                            close_socket_with_error(&mut socket, "unauthorized", "session actor mismatch").await;
                            break;
                        }
                        let device = match state.storage.get_device(device_id).await {
                            Ok(Some(d)) if d.owner_id == session.owner_id.as_str() => d,
                            _ => {
                                close_socket_with_error(&mut socket, "unauthorized", "device not found in account").await;
                                break;
                            }
                        };
                        if device.revoked {
                            close_socket_with_error(&mut socket, "device_revoked", "device has been revoked").await;
                            break;
                        }
                        if *actor == DeviceActor::Host && device.host_pubkey_b64.is_none() {
                            close_socket_with_error(&mut socket, "host_actor_not_enabled", "host actor not allowed on this device").await;
                            break;
                        }

                        // Remove any prior registration if the same WebSocket re-authenticates.
                        if let PeerRole::AccountPeer {
                            conn_id: prev_conn_id,
                            owner_id: ref prev_owner_id,
                            ..
                        } = role
                        {
                            let mut peers = state.account_peers.write().await;
                            if let Some(list) = peers.get_mut(prev_owner_id.as_str()) {
                                list.retain(|p| p.conn_id != prev_conn_id);
                                if list.is_empty() {
                                    peers.remove(prev_owner_id.as_str());
                                }
                            }
                        }

                        let _ = state.storage.touch_device_seen(device_id, now).await;
                        let owner_id = session.owner_id.clone();
                        let conn_id = state.alloc_conn_id();
                        let replaced_peers: Vec<ForceCloseTx> = {
                            let mut peers = state.account_peers.write().await;
                            let list = peers.entry(owner_id.as_str().to_string()).or_default();
                            let mut replaced = Vec::new();
                            if *actor == DeviceActor::Host {
                                let mut kept = Vec::with_capacity(list.len() + 1);
                                for peer in list.drain(..) {
                                    if peer.device_id == *device_id && peer.actor == DeviceActor::Host {
                                        replaced.push(peer.force_close_tx);
                                    } else {
                                        kept.push(peer);
                                    }
                                }
                                *list = kept;
                            } else {
                                // Allow concurrent Controller sockets (directory stream + control
                                // session) for the same device_id up to MAX_CONTROLLER_CONNS_PER_DEVICE.
                                while list
                                    .iter()
                                    .filter(|p| {
                                        p.device_id == *device_id
                                            && p.actor == DeviceActor::Controller
                                    })
                                    .count()
                                    >= MAX_CONTROLLER_CONNS_PER_DEVICE
                                {
                                    if let Some((idx, _)) = list
                                        .iter()
                                        .enumerate()
                                        .filter(|(_, p)| {
                                            p.device_id == *device_id
                                                && p.actor == DeviceActor::Controller
                                        })
                                        .min_by_key(|(_, p)| p.conn_id)
                                    {
                                        replaced.push(list.remove(idx).force_close_tx);
                                    } else {
                                        break;
                                    }
                                }
                            }
                            list.push(AccountPeerEntry {
                                conn_id,
                                device_id: device_id.clone(),
                                actor: *actor,
                                supports_windows,
                                revocation_acked_seq: *last_revocation_seq,
                                required_revocation_seq: 0,
                                control_target_host: None,
                                tx: tx.clone(),
                                force_close_tx: force_close_tx.clone(),
                            });
                            replaced
                        };
                        // Register before checking again: a revocation committed before
                        // registration is seen below; one committed afterwards finds this
                        // peer in kick_and_broadcast_revocation.
                        active_control_host = None;
                        role = PeerRole::AccountPeer {
                            conn_id,
                            owner_id: owner_id.clone(),
                            device_id: device_id.clone(),
                            actor: *actor,
                        };
                        if !replaced_peers.is_empty()
                            && let Ok(replaced_msg) = serde_json::to_string(&SignalMessage::Error {
                                code: "connection_replaced".into(),
                                message: "connection replaced by newer session".into(),
                                host_id: None,
                                device_id: Some(device_id.clone()),
                            })
                        {
                            for old_tx in replaced_peers {
                                let _ = old_tx.send(Some(vec![replaced_msg.clone()]));
                            }
                        }
                        match state.storage.get_device(device_id).await {
                            Ok(Some(current)) if current.owner_id == owner_id.as_str() && !current.revoked => {}
                            Ok(Some(current)) if current.revoked => {
                                close_socket_with_error(&mut socket, "device_revoked", "device has been revoked").await;
                                break;
                            }
                            _ => {
                                close_socket_with_error(&mut socket, "unauthorized", "device could not be verified").await;
                                break;
                            }
                        }

                        // Query revocations AFTER registering in account_peers so no concurrent
                        // revocation can slip between the snapshot read and peer registration.
                        let snapshot = match state
                            .storage
                            .start_revocation(&owner_id, *last_revocation_seq)
                            .await
                        {
                            Ok(snapshot) => snapshot,
                            Err(_) => {
                                close_socket_with_error(&mut socket, "storage_error", "revocation status is unavailable").await;
                                break;
                            }
                        };
                        let max_revocation_seq = snapshot.next_seq - 1;
                        let revocations = snapshot.missing_events;
                        {
                            let mut peers = state.account_peers.write().await;
                            if let Some(list) = peers.get_mut(owner_id.as_str())
                                && let Some(entry) = list.iter_mut().find(|p| p.conn_id == conn_id)
                            {
                                entry.required_revocation_seq =
                                    entry.required_revocation_seq.max(max_revocation_seq);
                            }
                        }

                        let mut devices = state
                            .build_directory_summaries(&owner_id)
                            .await
                            .unwrap_or_default();
                        filter_supported_devices(&mut devices, supports_windows);
                        let snap = SignalMessage::DeviceDirectorySnapshot {
                            devices,
                            revocations,
                            max_revocation_seq,
                        };
                        if let Ok(snap_json) = serde_json::to_string(&snap)
                            && !matches!(
                                tokio::time::timeout(
                                    Duration::from_secs(2),
                                    socket.send(Message::Text(snap_json.into())),
                                )
                                .await,
                                Ok(Ok(()))
                            )
                        {
                            break;
                        }

                        let online = state.is_device_online_for_owner(&owner_id, &device).await;
                        state
                            .broadcast_owner_message(
                                &owner_id,
                                Some(conn_id),
                                &SignalMessage::DevicePresenceChanged {
                                    device_id: device.device_id.clone(),
                                    online,
                                    last_seen_at: now,
                                    sharing_enabled: device.sharing_enabled,
                                },
                            )
                            .await;
                    }
                    SignalMessage::RevocationAck { applied_seq } => {
                        if let PeerRole::AccountPeer {
                            conn_id,
                            ref owner_id,
                            ..
                        } = role
                        {
                            let mut peers = state.account_peers.write().await;
                            if let Some(list) = peers.get_mut(owner_id.as_str())
                                && let Some(entry) = list.iter_mut().find(|p| p.conn_id == conn_id)
                            {
                                entry.revocation_acked_seq =
                                    entry.revocation_acked_seq.max(*applied_seq);
                            }
                        } else {
                            send_error(&tx, "unauthorized", "AuthSession required for RevocationAck").await;
                        }
                    }
                    SignalMessage::RegisterHost { host_id, host_name, host_pubkey_b64 } => {
                        if !state.config.allow_legacy_mode {
                            send_error(&tx, "auth_required", "legacy RegisterHost is disabled; use AuthSession").await;
                            continue;
                        }
                        if matches!(&role, PeerRole::LegacyController { .. } | PeerRole::AccountPeer { .. }) {
                            send_error(&tx, "unauthorized", "cannot register legacy host on this socket").await;
                            continue;
                        }
                        let holder = state.hosts.read().await.get(host_id).map(|h| h.tx.clone());
                        if let Some(holder) = holder
                            && !holder.same_channel(&tx)
                        {
                            evict_if_silent(&holder, liveness.host_probe).await;
                        }
                        let host_conflict = {
                            let mut hosts = state.hosts.write().await;
                            if let Some(existing) = hosts.get(host_id)
                                && !existing.tx.same_channel(&tx)
                                && !existing.tx.is_closed()
                            {
                                true
                            } else {
                                hosts.insert(
                                    host_id.clone(),
                                    HostEntry {
                                        presence: HostPresence {
                                            host_id: host_id.clone(),
                                            host_name: host_name.clone(),
                                            host_pubkey_b64: host_pubkey_b64.clone(),
                                        },
                                        tx: tx.clone(),
                                    },
                                );
                                false
                            }
                        };
                        if host_conflict {
                            send_error(&tx, "host_conflict", "host_id already registered").await;
                            continue;
                        }
                        role = PeerRole::LegacyHost(host_id.clone());
                        let _ = tx.try_send(WsOut::Text(text));
                    }
                    SignalMessage::PairRequest { host_id, device_id, .. } => {
                        if !state.config.allow_legacy_mode {
                            send_error(&tx, "auth_required", "legacy PairRequest is disabled").await;
                            continue;
                        }
                        match &role {
                            PeerRole::LegacyHost(_) | PeerRole::AccountPeer { .. } => {
                                send_error(&tx, "unauthorized", "cannot send legacy PairRequest on this socket").await;
                                continue;
                            }
                            PeerRole::LegacyController { device_id: bound, .. } if bound != device_id => {
                                send_error(&tx, "unauthorized", "device_id mismatch on socket").await;
                                continue;
                            }
                            _ => {}
                        }
                        role = PeerRole::LegacyController { host_id: host_id.clone(), device_id: device_id.clone() };
                        state.controllers.write().await.insert(device_id.clone(), tx.clone());
                        forward_to_legacy_host(&state, &tx, host_id, &text).await;
                    }
                    SignalMessage::ConnectHello { host_id, device_id, .. }
                    | SignalMessage::ConnectResponse { host_id, device_id, .. }
                    | SignalMessage::Offer { host_id, device_id, .. } => {
                        let is_connect_hello = matches!(signal, SignalMessage::ConnectHello { .. });
                        match &role {
                            PeerRole::AccountPeer {
                                conn_id,
                                owner_id,
                                device_id: bound_dev,
                                actor: DeviceActor::Controller,
                            } => {
                                if bound_dev != device_id {
                                    send_error(&tx, "unauthorized", "device_id mismatch on socket").await;
                                    continue;
                                }
                                match bind_controller_control_session(
                                    &state,
                                    owner_id,
                                    *conn_id,
                                    host_id,
                                    &mut active_control_host,
                                )
                                .await
                                {
                                    ControlBindOutcome::Bound
                                    | ControlBindOutcome::Unchanged => {}
                                }
                                forward_to_account_host(
                                    &state,
                                    &tx,
                                    owner_id,
                                    host_id,
                                    is_connect_hello,
                                    &text,
                                )
                                .await;
                            }
                            PeerRole::AccountPeer { .. } => {
                                send_error(&tx, "unauthorized", "host actor cannot send controller messages").await;
                            }
                            PeerRole::LegacyHost(_) => {
                                send_error(&tx, "unauthorized", "host cannot impersonate controller").await;
                            }
                            PeerRole::LegacyController { device_id: bound, .. } if bound != device_id => {
                                send_error(&tx, "unauthorized", "device_id mismatch on socket").await;
                            }
                            PeerRole::LegacyController { .. } | PeerRole::Unbound => {
                                if !state.config.allow_legacy_mode {
                                    send_error(&tx, "auth_required", "account AuthSession required").await;
                                    continue;
                                }
                                role = PeerRole::LegacyController { host_id: host_id.clone(), device_id: device_id.clone() };
                                state.controllers.write().await.insert(device_id.clone(), tx.clone());
                                forward_to_legacy_host(&state, &tx, host_id, &text).await;
                            }
                        }
                    }
                    SignalMessage::PairApprove { host_id, device_id, .. }
                    | SignalMessage::ConnectChallenge { host_id, device_id, .. }
                    | SignalMessage::Answer { host_id, device_id, .. } => {
                        match &role {
                            PeerRole::AccountPeer {
                                owner_id,
                                device_id: bound_dev,
                                actor: DeviceActor::Host,
                                ..
                            } if bound_dev == host_id => {
                                forward_to_account_controller(&state, &tx, owner_id, host_id, device_id, &text).await;
                            }
                            PeerRole::LegacyHost(bound) if bound == host_id => {
                                forward_to_legacy_controller(&state, &tx, device_id, &text).await;
                            }
                            _ => {
                                send_error(&tx, "unauthorized", "only the registered host may emit host messages").await;
                            }
                        }
                    }
                    SignalMessage::TakeoverNotice { host_id, new_device_id, target_device_id } => {
                        let target = target_device_id.as_deref().unwrap_or(new_device_id.as_str());
                        match &role {
                            PeerRole::AccountPeer {
                                owner_id,
                                device_id: bound_dev,
                                actor: DeviceActor::Host,
                                ..
                            } if bound_dev == host_id => {
                                forward_to_account_controller(&state, &tx, owner_id, host_id, target, &text).await;
                            }
                            PeerRole::LegacyHost(bound) if bound == host_id => {
                                forward_to_legacy_controller(&state, &tx, target, &text).await;
                            }
                            _ => {
                                send_error(&tx, "unauthorized", "only the registered host may emit takeover notices").await;
                            }
                        }
                    }
                    SignalMessage::IceCandidate { host_id, device_id, .. } => {
                        match &role {
                            PeerRole::AccountPeer {
                                owner_id,
                                device_id: bound_dev,
                                actor: DeviceActor::Host,
                                ..
                            } if bound_dev == host_id => {
                                forward_to_account_controller(&state, &tx, owner_id, host_id, device_id, &text).await;
                            }
                            PeerRole::AccountPeer {
                                conn_id,
                                owner_id,
                                device_id: bound_dev,
                                actor: DeviceActor::Controller,
                            } if bound_dev == device_id => {
                                match bind_controller_control_session(
                                    &state,
                                    owner_id,
                                    *conn_id,
                                    host_id,
                                    &mut active_control_host,
                                )
                                .await
                                {
                                    ControlBindOutcome::Bound
                                    | ControlBindOutcome::Unchanged => {}
                                }
                                forward_to_account_host(&state, &tx, owner_id, host_id, false, &text).await;
                            }
                            PeerRole::AccountPeer { .. } => {
                                send_error(&tx, "unauthorized", "account peer id mismatch").await;
                            }
                            PeerRole::LegacyHost(bound) if bound == host_id => {
                                forward_to_legacy_controller(&state, &tx, device_id, &text).await;
                            }
                            PeerRole::LegacyHost(_) => {
                                send_error(&tx, "unauthorized", "host_id mismatch").await;
                            }
                            PeerRole::LegacyController { device_id: bound, .. } if bound == device_id => {
                                forward_to_legacy_host(&state, &tx, host_id, &text).await;
                            }
                            PeerRole::LegacyController { .. } => {
                                send_error(&tx, "unauthorized", "device_id mismatch").await;
                            }
                            PeerRole::Unbound => {
                                if !state.config.allow_legacy_mode {
                                    send_error(&tx, "auth_required", "account AuthSession required").await;
                                    continue;
                                }
                                role = PeerRole::LegacyController { host_id: host_id.clone(), device_id: device_id.clone() };
                                state.controllers.write().await.insert(device_id.clone(), tx.clone());
                                forward_to_legacy_host(&state, &tx, host_id, &text).await;
                            }
                        }
                    }
                    SignalMessage::Error { host_id: Some(host_id), device_id: Some(device_id), .. } => {
                        match &role {
                            PeerRole::AccountPeer {
                                owner_id,
                                device_id: bound_dev,
                                actor: DeviceActor::Host,
                                ..
                            } if bound_dev == host_id => {
                                forward_to_account_controller(&state, &tx, owner_id, host_id, device_id, &text).await;
                            }
                            PeerRole::LegacyHost(bound) if bound == host_id => {
                                forward_to_legacy_controller(&state, &tx, device_id, &text).await;
                            }
                            _ => {
                                send_error(&tx, "unauthorized", "only the registered host may route controller errors").await;
                            }
                        }
                    }
                    SignalMessage::Error { .. }
                    | SignalMessage::DeviceDirectorySnapshot { .. }
                    | SignalMessage::DevicePresenceChanged { .. }
                    | SignalMessage::DeviceRenamed { .. }
                    | SignalMessage::RevocationSync { .. } => {}
                }
            }
            // Last, so that frames already waiting are read before the verdict.
            () = sleep_until(silent_at) => break,
        }
    }

    if let Some(registry) = &state.private
        && !matches!(role, PeerRole::AccountPeer { .. })
    {
        registry.lock().await.disconnect(&role, &tx);
        return;
    }
    match role {
        PeerRole::AccountPeer {
            conn_id,
            owner_id,
            device_id,
            ..
        } => {
            let now = now_unix();
            {
                let mut peers = state.account_peers.write().await;
                if let Some(list) = peers.get_mut(owner_id.as_str()) {
                    list.retain(|p| p.conn_id != conn_id);
                    if list.is_empty() {
                        peers.remove(owner_id.as_str());
                    }
                }
            }
            let _ = state.storage.touch_device_seen(&device_id, now).await;
            if let Ok(Some(rec)) = state.storage.get_device(&device_id).await
                && !rec.revoked
            {
                let online = state.is_device_online_for_owner(&owner_id, &rec).await;
                state
                    .broadcast_owner_message(
                        &owner_id,
                        None,
                        &SignalMessage::DevicePresenceChanged {
                            device_id,
                            online,
                            last_seen_at: now,
                            sharing_enabled: rec.sharing_enabled,
                        },
                    )
                    .await;
            }
        }
        PeerRole::LegacyHost(host_id) => {
            let mut hosts = state.hosts.write().await;
            if hosts.get(&host_id).is_some_and(|e| e.tx.same_channel(&tx)) {
                hosts.remove(&host_id);
            }
        }
        PeerRole::LegacyController { device_id, .. } => {
            let mut ctrls = state.controllers.write().await;
            if ctrls.get(&device_id).is_some_and(|c| c.same_channel(&tx)) {
                ctrls.remove(&device_id);
            }
        }
        PeerRole::Unbound => {}
    }
}

pub fn build_router(state: AppState) -> Router {
    common_routes()
        .route("/v1/hosts", get(list_hosts))
        .with_state(state)
}

fn common_routes() -> Router<AppState> {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/v1/ice-config", get(ice_config))
        .route("/ws", get(ws_handler))
        .route(
            "/.well-known/apple-app-site-association",
            get(account_api::well_known_aasa),
        )
        .route(
            "/.well-known/assetlinks.json",
            get(account_api::well_known_assetlinks),
        )
        .route("/v2/server-info", get(account_api::server_info))
        .route(
            "/v2/auth/recovery/challenge",
            post(account_api::recovery_challenge),
        )
        .route(
            "/v2/auth/recovery/verify",
            post(account_api::recovery_verify),
        )
        .route(
            "/v2/auth/passkey/register/start",
            post(account_api::passkey_register_start),
        )
        .route(
            "/v2/auth/passkey/register/finish",
            post(account_api::passkey_register_finish),
        )
        .route(
            "/v2/auth/passkey/vault",
            post(account_api::passkey_vault_upsert),
        )
        .route(
            "/v2/auth/passkey/login/start",
            post(account_api::passkey_login_start),
        )
        .route(
            "/v2/auth/passkey/login/finish",
            post(account_api::passkey_login_finish),
        )
        .route(
            "/v2/auth/device/challenge",
            post(account_api::device_challenge),
        )
        .route("/v2/auth/device/verify", post(account_api::device_verify))
        .route("/v2/account/passkeys", get(account_api::list_passkeys))
        .route(
            "/v2/account/passkeys/{cred_id}",
            delete(account_api::delete_passkey),
        )
        .route("/v2/devices", get(account_api::list_devices))
        .route("/v2/revocations", get(account_api::list_revocations))
        .route("/v2/devices/enroll", post(account_api::enroll_device))
        .route("/v2/devices/{device_id}", patch(account_api::patch_device))
        .route(
            "/v2/devices/{device_id}/revoke/start",
            post(account_api::revoke_start),
        )
        .route(
            "/v2/devices/{device_id}/revoke/finish",
            post(account_api::revoke_finish),
        )
        .route("/v2/enroll-qr/slot", post(account_api::qr_slot_put))
        .route(
            "/v2/enroll-qr/slot/{slot_id}",
            get(account_api::qr_slot_take),
        )
        .layer(DefaultBodyLimit::max(128 * 1024))
}
