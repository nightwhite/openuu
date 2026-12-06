use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, Mac as _};
use rsdesk_core::protocol::SignalMessage;
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use tokio::sync::{RwLock, mpsc};

#[derive(Debug, Clone)]
pub struct SignalConfig {
    pub bind_addr: SocketAddr,
    pub stun_urls: Vec<String>,
    pub turn_urls: Vec<String>,
    pub turn_shared_secret: Option<String>,
    pub turn_ttl_secs: u64,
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
    pub tx: mpsc::Sender<String>,
}

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<SignalConfig>,
    pub hosts: Arc<RwLock<HashMap<String, HostEntry>>>,
    pub controllers: Arc<RwLock<HashMap<String, mpsc::Sender<String>>>>,
}

impl AppState {
    pub fn new(config: SignalConfig) -> Self {
        Self {
            config: Arc::new(config),
            hosts: Arc::new(RwLock::new(HashMap::new())),
            controllers: Arc::new(RwLock::new(HashMap::new())),
        }
    }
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

async fn list_hosts(State(state): State<AppState>) -> Json<Vec<HostPresence>> {
    let hosts = state.hosts.read().await;
    let list = hosts.values().map(|e| e.presence.clone()).collect();
    Json(list)
}

async fn ice_config(
    State(state): State<AppState>,
    Query(query): Query<IceQuery>,
) -> Result<Json<IceConfigResponse>, StatusCode> {
    let host_id = query
        .host_id
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .ok_or(StatusCode::FORBIDDEN)?;
    if !state.hosts.read().await.contains_key(host_id) {
        return Err(StatusCode::FORBIDDEN);
    }

    let user = query
        .user
        .filter(|u| !u.trim().is_empty())
        .unwrap_or_else(|| "rsdesk-peer".to_string());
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

async fn ws_handler(State(state): State<AppState>, ws: WebSocketUpgrade) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws_socket(state, socket))
}

#[derive(Clone, PartialEq, Eq)]
enum PeerRole {
    Unbound,
    Host(String),
    Controller(String),
}

async fn send_error(tx: &mpsc::Sender<String>, code: &str, message: &str) {
    let err = SignalMessage::Error {
        code: code.to_string(),
        message: message.to_string(),
        host_id: None,
        device_id: None,
    };
    if let Ok(json) = serde_json::to_string(&err) {
        let _ = tx.send(json).await;
    }
}

async fn forward_to_host(state: &AppState, tx: &mpsc::Sender<String>, host_id: &str, raw: &str) {
    let target = {
        let hosts = state.hosts.read().await;
        hosts.get(host_id).map(|h| h.tx.clone())
    };
    match target {
        Some(host_tx) => {
            if host_tx.send(raw.to_string()).await.is_err() {
                send_error(tx, "host_offline", "target host disconnected").await;
            }
        }
        None => {
            send_error(tx, "host_offline", "target host is not connected").await;
        }
    }
}

async fn forward_to_controller(
    state: &AppState,
    tx: &mpsc::Sender<String>,
    device_id: &str,
    raw: &str,
) {
    let target = {
        let ctrls = state.controllers.read().await;
        ctrls.get(device_id).cloned()
    };
    match target {
        Some(ctrl_tx) => {
            if ctrl_tx.send(raw.to_string()).await.is_err() {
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

async fn handle_ws_socket(state: AppState, mut socket: WebSocket) {
    let (tx, mut rx) = mpsc::channel::<String>(128);
    let mut role = PeerRole::Unbound;

    loop {
        tokio::select! {
            Some(outbound) = rx.recv() => {
                if socket.send(Message::Text(outbound.into())).await.is_err() {
                    break;
                }
            }
            inbound = socket.recv() => {
                let Some(Ok(msg)) = inbound else { break };
                let text = match msg {
                    Message::Text(t) => t.to_string(),
                    Message::Close(_) => break,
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
                match &signal {
                    SignalMessage::RegisterHost { host_id, host_name, host_pubkey_b64 } => {
                        if matches!(&role, PeerRole::Controller(_)) {
                            send_error(&tx, "unauthorized", "controller cannot register as host").await;
                            continue;
                        }
                        let mut hosts = state.hosts.write().await;
                        if let Some(existing) = hosts.get(host_id)
                            && !existing.tx.same_channel(&tx)
                            && !existing.tx.is_closed()
                        {
                            send_error(&tx, "host_conflict", "host_id already registered").await;
                            continue;
                        }
                        role = PeerRole::Host(host_id.clone());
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
                        drop(hosts);
                        let _ = tx.send(text).await;
                    }
                    SignalMessage::PairRequest { host_id, device_id, .. }
                    | SignalMessage::ConnectHello { host_id, device_id }
                    | SignalMessage::ConnectResponse { host_id, device_id, .. }
                    | SignalMessage::Offer { host_id, device_id, .. } => {
                        match &role {
                            PeerRole::Host(_) => {
                                send_error(&tx, "unauthorized", "host cannot impersonate controller").await;
                                continue;
                            }
                            PeerRole::Controller(bound) if bound != device_id => {
                                send_error(&tx, "unauthorized", "device_id mismatch on socket").await;
                                continue;
                            }
                            _ => {}
                        }
                        role = PeerRole::Controller(device_id.clone());
                        state.controllers.write().await.insert(device_id.clone(), tx.clone());
                        forward_to_host(&state, &tx, host_id, &text).await;
                    }
                    SignalMessage::PairApprove { host_id, device_id, .. }
                    | SignalMessage::ConnectChallenge { host_id, device_id, .. }
                    | SignalMessage::Answer { host_id, device_id, .. } => {
                        if !matches!(&role, PeerRole::Host(bound) if bound == host_id) {
                            send_error(&tx, "unauthorized", "only the registered host may emit host messages").await;
                            continue;
                        }
                        forward_to_controller(&state, &tx, device_id, &text).await;
                    }
                    SignalMessage::TakeoverNotice { host_id, new_device_id, target_device_id } => {
                        if !matches!(&role, PeerRole::Host(bound) if bound == host_id) {
                            send_error(&tx, "unauthorized", "only the registered host may emit takeover notices").await;
                            continue;
                        }
                        let target = target_device_id.as_deref().unwrap_or(new_device_id.as_str());
                        forward_to_controller(&state, &tx, target, &text).await;
                    }
                    SignalMessage::IceCandidate { host_id, device_id, .. } => {
                        match &role {
                            PeerRole::Host(bound) if bound == host_id => {
                                forward_to_controller(&state, &tx, device_id, &text).await;
                            }
                            PeerRole::Host(_) => {
                                send_error(&tx, "unauthorized", "host_id mismatch").await;
                            }
                            PeerRole::Controller(bound) if bound == device_id => {
                                forward_to_host(&state, &tx, host_id, &text).await;
                            }
                            PeerRole::Controller(_) => {
                                send_error(&tx, "unauthorized", "device_id mismatch").await;
                            }
                            PeerRole::Unbound => {
                                role = PeerRole::Controller(device_id.clone());
                                state.controllers.write().await.insert(device_id.clone(), tx.clone());
                                forward_to_host(&state, &tx, host_id, &text).await;
                            }
                        }
                    }
                    SignalMessage::Error { host_id: Some(host_id), device_id: Some(device_id), .. } => {
                        if !matches!(&role, PeerRole::Host(bound) if bound == host_id) {
                            send_error(&tx, "unauthorized", "only the registered host may route controller errors").await;
                            continue;
                        }
                        forward_to_controller(&state, &tx, device_id, &text).await;
                    }
                    SignalMessage::Error { .. } => {}
                }
            }
        }
    }

    match role {
        PeerRole::Host(host_id) => {
            let mut hosts = state.hosts.write().await;
            if hosts.get(&host_id).is_some_and(|e| e.tx.same_channel(&tx)) {
                hosts.remove(&host_id);
            }
        }
        PeerRole::Controller(device_id) => {
            let mut ctrls = state.controllers.write().await;
            if ctrls.get(&device_id).is_some_and(|c| c.same_channel(&tx)) {
                ctrls.remove(&device_id);
            }
        }
        PeerRole::Unbound => {}
    }
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/v1/hosts", get(list_hosts))
        .route("/v1/ice-config", get(ice_config))
        .route("/ws", get(ws_handler))
        .with_state(state)
}
