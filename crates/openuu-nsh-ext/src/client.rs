use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::{FutureExt as _, SinkExt as _, Stream, StreamExt as _, future::Shared};
use openuu_core::auth::{MasterIdentity, PinnedHost, device_auth_transcript};
use openuu_core::protocol::{
    ControlMessage, EndReason, KeyAction, MouseButtonKind, PairAction, PointerMessage,
    SignalMessage, ViewportSpec,
};
use openuu_core::service::ServiceSettings;
use rand::RngCore as _;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::runtime::Runtime;
use tokio::sync::{Notify, futures::Notified, mpsc, oneshot, watch};
use tokio::time::{interval, timeout};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use webrtc::api::interceptor_registry::{configure_rtcp_reports, configure_twcc_receiver_only};
use webrtc::api::media_engine::MediaEngine;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::{API, APIBuilder};
use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::ice_transport::ice_connection_state::RTCIceConnectionState;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::policy::ice_transport_policy::RTCIceTransportPolicy;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp::codecs::opus::OpusPacket;
use webrtc::rtp::packetizer::Depacketizer as _;
use webrtc::rtp_transceiver::RTCPFeedback;
use webrtc::rtp_transceiver::RTCRtpTransceiverInit;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;
use webrtc::stats::StatsReportType;

use crate::input_writer::InputWriter;

fn runtime() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()
            .expect("openuu-nsh-ext tokio runtime")
    })
}

pub fn spawn_background<F>(fut: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    runtime().spawn(fut);
}

pub fn load_or_create_controller_identity(data_dir: &Path) -> Result<MasterIdentity, String> {
    std::fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(data_dir, std::fs::Permissions::from_mode(0o700));
    }
    let seed_path = data_dir.join("controller_ed25519.seed");
    let seed = load_or_create_controller_seed(&seed_path)?;
    Ok(MasterIdentity::from_seed(seed))
}

/// Read the controller seed, creating it when the file does not exist yet.
///
/// The store keeps the file under a cross-process lock and writes it
/// atomically, so two processes starting at the same time end up with the
/// same controller identity instead of two different ones.
#[cfg(not(target_os = "windows"))]
fn load_or_create_controller_seed(seed_path: &Path) -> Result<[u8; 32], String> {
    use openuu_core::secure_seed_file::{Protection, SeedFile};

    let store = SeedFile::new(seed_path);
    store
        .load_or_create(&Protection::plaintext(), &mut || {
            let mut seed = [0u8; 32];
            rand::rngs::OsRng.fill_bytes(&mut seed);
            seed
        })
        .map_err(|e| e.to_string())
}

/// Read the controller seed, creating it when the file does not exist yet.
///
/// On Windows the seed is stored as a DPAPI-protected blob; a legacy raw seed
/// is migrated in place the first time it is read.
#[cfg(target_os = "windows")]
fn load_or_create_controller_seed(seed_path: &Path) -> Result<[u8; 32], String> {
    use openuu_core::secure_seed_file::{Protection, SeedFile};

    let store = SeedFile::new(seed_path);
    store
        .load_or_create(&Protection::dpapi(), &mut || {
            let mut seed = [0u8; 32];
            rand::rngs::OsRng.fill_bytes(&mut seed);
            seed
        })
        .map_err(|e| e.to_string())
}

fn ws_to_http_url(
    signal_url: &str,
    path: &str,
    query: &[(&str, &str)],
) -> Result<url::Url, String> {
    let mut u = url::Url::parse(signal_url).map_err(|e| e.to_string())?;
    let scheme = match u.scheme() {
        "ws" => "http",
        "wss" => "https",
        "http" => "http",
        "https" => "https",
        other => return Err(format!("unsupported signal URL scheme: {other}")),
    };
    u.set_scheme(scheme)
        .map_err(|_| "failed to convert signal URL scheme".to_string())?;
    u.set_path(path);
    {
        let mut qp = u.query_pairs_mut();
        qp.clear();
        for (k, v) in query {
            qp.append_pair(k, v);
        }
    }
    Ok(u)
}

pub async fn list_online_hosts(signal_url: &str) -> Result<String, String> {
    let url = ws_to_http_url(signal_url, "/v1/hosts", &[])?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?;
    resp.text().await.map_err(|e| e.to_string())
}

pub async fn pair_host(
    signal_url: &str,
    host_id: &str,
    device_id: &str,
    device_name: &str,
    device_pubkey_b64: &str,
    code_6digit: &str,
) -> Result<String, String> {
    let request =
        crate::account_client::windows_capable_ws_request(signal_url).map_err(|e| e.to_string())?;
    send_pair_request(
        request,
        host_id,
        device_id,
        device_name,
        device_pubkey_b64,
        code_6digit,
    )
    .await
}

pub(crate) async fn send_pair_request(
    request: tokio_tungstenite::tungstenite::http::Request<()>,
    host_id: &str,
    device_id: &str,
    device_name: &str,
    device_pubkey_b64: &str,
    code_6digit: &str,
) -> Result<String, String> {
    let (ws, _) = timeout(
        Duration::from_secs(10),
        tokio_tungstenite::connect_async(request),
    )
    .await
    .map_err(|_| "连接服务超时")?
    .map_err(|_| "无法连接配对服务，请检查地址和服务密钥")?;
    let (mut sink, mut stream) = ws.split();

    let req = SignalMessage::PairRequest {
        host_id: host_id.to_string(),
        device_id: device_id.to_string(),
        device_name: device_name.to_string(),
        platform: crate::account_client::current_platform(),
        device_pubkey_b64: device_pubkey_b64.to_string(),
        code_6digit: code_6digit.to_string(),
    };
    sink.send(Message::Text(
        serde_json::to_string(&req)
            .map_err(|e| e.to_string())?
            .into(),
    ))
    .await
    .map_err(|e| e.to_string())?;

    let reply = timeout(Duration::from_secs(15), async {
        while let Some(Ok(msg)) = stream.next().await {
            if let Message::Text(txt) = msg
                && let Ok(sig) = serde_json::from_str::<SignalMessage>(&txt)
            {
                match sig {
                    SignalMessage::PairApprove {
                        approved,
                        host_pubkey_b64,
                        host_id: approved_hid,
                        device_id: approved_device,
                        ..
                    } => {
                        if approved_hid != host_id || approved_device != device_id {
                            return Err("配对返回的设备不匹配".to_string());
                        }
                        if !approved {
                            return Err("配对被拒绝，请检查授权码和目标电脑状态".into());
                        }
                        let pk_bytes = STANDARD
                            .decode(&host_pubkey_b64)
                            .map_err(|e| e.to_string())?;
                        let arr: [u8; 32] = pk_bytes
                            .try_into()
                            .map_err(|_| "invalid host public key length".to_string())?;
                        let pinned = PinnedHost::from_pubkey(arr);
                        return Ok(json!({
                            "host_id": approved_hid,
                            "host_pubkey_b64": host_pubkey_b64,
                            "fingerprint": pinned.fingerprint,
                        })
                        .to_string());
                    }
                    SignalMessage::Error { code, .. } => {
                        return Err(signal_error(&code).into());
                    }
                    _ => {}
                }
            }
        }
        Err("pairing connection closed before approval".into())
    })
    .await
    .map_err(|_| "配对超时".to_string())??;

    Ok(reply)
}

#[derive(Debug, Deserialize)]
pub(crate) struct IceConfigPayload {
    stun: Vec<String>,
    turn: Vec<TurnServerPayload>,
}

#[derive(Debug, Deserialize)]
struct TurnServerPayload {
    urls: Vec<String>,
    username: String,
    credential: String,
}

#[derive(Debug, Clone)]
struct IceBundle {
    all_servers: Vec<RTCIceServer>,
    relay_servers: Vec<RTCIceServer>,
}

async fn fetch_ice_bundle(
    signal_url: &str,
    host_id: &str,
    device_id: &str,
    bearer_token: Option<&str>,
    service: Option<&ServiceSettings>,
) -> anyhow::Result<IceBundle> {
    let query: Vec<(&str, &str)> = if bearer_token.is_some() {
        vec![("user", device_id)]
    } else {
        vec![("user", device_id), ("host_id", host_id)]
    };
    let url =
        ws_to_http_url(signal_url, "/v1/ice-config", &query).map_err(|e| anyhow::anyhow!(e))?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let mut req = client.get(url);
    if let Some(profile) = service {
        req = req.header(
            openuu_core::service::SERVICE_KEY_HEADER,
            crate::service::admission_header(profile)?,
        );
    }
    if let Some(tok) = bearer_token {
        req = req.bearer_auth(tok);
    }
    let payload: IceConfigPayload = req.send().await?.error_for_status()?.json().await?;

    let mut all_servers = Vec::new();
    let mut relay_servers = Vec::new();
    if !payload.stun.is_empty() {
        all_servers.push(RTCIceServer {
            urls: payload.stun,
            ..Default::default()
        });
    }
    for t in payload.turn {
        let entry = RTCIceServer {
            urls: t.urls,
            username: t.username,
            credential: t.credential,
        };
        all_servers.push(entry.clone());
        relay_servers.push(entry);
    }
    Ok(IceBundle {
        all_servers,
        relay_servers,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientConnectConfig {
    pub signal_url: String,
    pub host_pubkey_b64: String,
    pub device_id: String,
    pub data_dir: Option<String>,
    #[serde(default)]
    pub target_platform: Option<openuu_core::protocol::DevicePlatform>,
    #[serde(default)]
    pub device_cert_json: Option<String>,
    #[serde(default)]
    pub known_revocation_seq: Option<u64>,
    /// The app is reconnecting on its own, without the user asking.
    #[serde(default)]
    pub resume: bool,
}

#[derive(Debug)]
pub enum OutboundPacket {
    Control(ControlMessage),
    Pointer(PointerMessage),
}

// What the session lets through to the other computer.
const NOTHING: u8 = 0;
/// No picture yet or not any more: only what lifts a key or a button, so that nothing stays held.
const RELEASES: u8 = 1;
const EVERYTHING: u8 = 2;

fn passes(gate: u8, packet: &OutboundPacket) -> bool {
    let release = matches!(
        packet,
        OutboundPacket::Control(
            ControlMessage::KeyEvent {
                action: KeyAction::Up,
                ..
            } | ControlMessage::MouseButton {
                action: KeyAction::Up,
                ..
            }
        )
    );
    gate == EVERYTHING || gate == RELEASES && release
}

// Gate all producers before enqueueing. A click made during authentication
// must never arrive on the desktop when the control channel opens later.
#[derive(Clone)]
pub struct ControllerSender {
    tx: mpsc::UnboundedSender<OutboundPacket>,
    gate: Arc<AtomicU8>,
}

impl ControllerSender {
    pub fn send(&self, packet: OutboundPacket) -> Result<(), &'static str> {
        if !passes(self.gate.load(Ordering::Relaxed), &packet) {
            return Err("session is not ready for input");
        }
        self.tx
            .send(packet)
            .map_err(|_| "session control channel closed")
    }
}

pub struct LiveSessionHandle {
    pub stop_notify: Arc<Notify>,
    pub outbound_tx: ControllerSender,
}

pub fn spawn_controller_session(
    host_id: String,
    stream_id: String,
    config: ClientConnectConfig,
    viewport: ViewportSpec,
    event_tx: mpsc::UnboundedSender<String>,
    state_slot: Arc<Mutex<String>>,
    clipboard_switch: watch::Receiver<bool>,
) -> LiveSessionHandle {
    let stop_notify = Arc::new(Notify::new());
    let (tx, outbound_rx) = mpsc::unbounded_channel();
    let outbound_tx = ControllerSender {
        tx,
        gate: Arc::default(),
    };
    let gate = Arc::clone(&outbound_tx.gate);
    let stop_clone = Arc::clone(&stop_notify);

    runtime().spawn(async move {
        let mut session = ControllerSession::new(&stop_clone, event_tx, state_slot, gate);
        session.clipboard_switch = clipboard_switch;
        if let Err(reason) = run_controller_task(
            &host_id,
            &stream_id,
            config,
            viewport,
            outbound_rx,
            &mut session,
        )
        .await
        {
            session.state("failed", Some(reason));
        }
    });

    LiveSessionHandle {
        stop_notify,
        outbound_tx,
    }
}

const AUTH_TIMEOUT: Duration = Duration::from_secs(15);
const DIRECT_TIMEOUT: Duration = Duration::from_secs(9);
const RELAY_TIMEOUT: Duration = Duration::from_secs(15);
/// How long an open session waits for its network to come back.
const ICE_GRACE: Duration = Duration::from_secs(25);
const PICTURE_TIMEOUT: Duration = Duration::from_secs(15);
/// An open session's Mac reports on the control channel twice a second.
const QUIET_AFTER: Duration = Duration::from_secs(1);
const NETWORK_LOST: &str = "连接已断开，请检查网络后重试";
const RELAY_FAILED: &str = "中继连接失败，请检查网络和中继服务后重试";
const AUTH_FAILED: &str = "设备认证失败，请检查设备授权";
const HOST_IDENTITY_FAILED: &str = "目标电脑身份验证失败，请重新确认设备授权";
const TAKEN_OVER: &str = "另一个已配对设备已接管控制权";
const REVOKED: &str = "设备授权已撤销，请重新授权";
const AUTH_TIMED_OUT: &str = "连接认证超时，请检查网络和目标电脑状态";
const SERVICE_UNREACHABLE: &str = "无法连接信令服务，请检查网络后重试";
const HOST_ABSENT: &str = "远端 Mac 已离线，请确认已开启共享";
const NO_RELAY: &str = "未配置中继服务器，且当前网络无法直连";
const CAPTURE_STOPPED: &str = "对方停止了屏幕共享";
/// An older host takes a reconnect for a new connection, whatever ended the session.
const HOST_TOO_OLD: &str = "被控端版本较旧，请手动重新连接";

type SignalSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

// Only the current attempt's event loop publishes state. A single shared wait
// keeps notify_one latched across authentication, relay fallback and teardown.
struct ControllerSession<'a> {
    stop: Shared<Notified<'a>>,
    event_tx: mpsc::UnboundedSender<String>,
    state_slot: Arc<Mutex<String>>,
    gate: Arc<AtomicU8>,
    /// Mouse buttons that went over and were not lifted yet.
    held_buttons: Vec<MouseButtonKind>,
    /// The same for keys, and the keys whose press was dropped as made blind.
    held_keys: Vec<u16>,
    blind_keys: Vec<u16>,
    opened: bool,
    locked: bool,
    /// The Mac's lock screen takes input, so being locked does not hold input back.
    controllable: bool,
    waiting_video_since: Option<Instant>,
    relayed: bool,
    rtt_ms: u32,
    fps: u32,
    bitrate_kbps: u32,
    /// The network is gone for now; the session waits for it.
    reconnecting: bool,
    /// When the Mac was last heard on the control channel.
    heard: Instant,
    /// The control channel has had no answer for a while, and has brought nothing from the Mac.
    stalled: bool,
    /// A press was dropped since the link last answered.
    press_dropped: bool,
    /// Whether what is copied is to be synced, as the window last said.
    clipboard_switch: watch::Receiver<bool>,
}

impl<'a> ControllerSession<'a> {
    fn new(
        stop: &'a Notify,
        event_tx: mpsc::UnboundedSender<String>,
        state_slot: Arc<Mutex<String>>,
        gate: Arc<AtomicU8>,
    ) -> Self {
        Self {
            stop: stop.notified().shared(),
            event_tx,
            state_slot,
            gate,
            held_buttons: Vec::new(),
            held_keys: Vec::new(),
            blind_keys: Vec::new(),
            opened: false,
            locked: false,
            controllable: false,
            waiting_video_since: None,
            relayed: false,
            rtt_ms: 0,
            fps: 0,
            bitrate_kbps: 0,
            reconnecting: false,
            heard: Instant::now(),
            stalled: false,
            press_dropped: false,
            clipboard_switch: watch::channel(true).1,
        }
    }

    fn emit(&self, event: &str, data: impl Into<serde_json::Value>) {
        let data = data.into();
        // Serialize the last cancellation check with connect/disconnect's state write.
        let mut slot = self.state_slot.lock().unwrap();
        if self.stop.clone().now_or_never().is_some() {
            return;
        }
        if let ("state", serde_json::Value::String(raw)) = (event, &data) {
            slot.clone_from(raw);
        }
        let _ = self
            .event_tx
            .send(json!({ "event": event, "data": data }).to_string());
    }

    /// How the sync of what is copied stands.
    fn clipboard(&self, event: openuu_core::clipboard::Event) {
        self.emit("clipboard_sync", crate::clipboard::told(event));
    }

    fn state(&self, phase: &str, reason: Option<&'static str>) {
        // A locked Mac that takes no input lets go of everything itself and takes nothing.
        let gate = match phase {
            "connected" if self.opened => EVERYTHING,
            "waiting_video" if self.opened => RELEASES,
            _ => NOTHING,
        };
        self.gate.store(gate, Ordering::Relaxed);
        let mut payload = json!({
            "phase": phase,
            "path": if self.relayed { "relay" } else { "direct" },
            "rttMs": self.rtt_ms,
            "fps": self.fps,
            "bitrateKbps": self.bitrate_kbps,
        });
        // Its lock screen is in the picture and takes typing, so the session stays useful.
        if self.locked && self.controllable && matches!(phase, "connected" | "waiting_video") {
            payload["lockScreen"] = true.into();
        }
        if let Some(reason) = reason {
            payload["reason"] = reason.into();
            payload["network"] = trying_again_may_help(reason).into();
        } else if self.reconnecting {
            // Only what is shown: what input may go is still decided by the phase underneath.
            payload["phase"] = "reconnecting".into();
        }
        self.emit("state", payload.to_string());
    }

    /// The last look before `packet` goes over: a lock or a decoder reset may have arrived while
    /// it was queued. Only a button that did go over is lifted there, as a lone mouse-up would move
    /// that computer's pointer. Nor is a key lifted whose press was dropped as made blind: the
    /// release would sit in the ordered channel and delay what follows it.
    fn lets_out(&mut self, packet: &OutboundPacket) -> bool {
        let gate = self.gate.load(Ordering::Relaxed);
        if !passes(gate, packet) {
            return false;
        }
        if self.holds_back(packet) {
            match packet {
                OutboundPacket::Control(ControlMessage::KeyEvent { key_code, .. })
                    if !self.held_keys.contains(key_code) =>
                {
                    self.blind_keys.push(*key_code);
                }
                OutboundPacket::Control(
                    ControlMessage::MouseButton { .. }
                    | ControlMessage::PairInput {
                        action: PairAction::Tap { .. },
                        ..
                    },
                ) => self.press_dropped = true,
                _ => {}
            }
            return false;
        }
        match packet {
            OutboundPacket::Control(ControlMessage::MouseButton { button, action, .. }) => {
                let held = self.held_buttons.contains(button);
                self.held_buttons.retain(|other| other != button);
                if *action == KeyAction::Down {
                    self.held_buttons.push(*button);
                } else {
                    return held;
                }
            }
            OutboundPacket::Control(ControlMessage::KeyEvent {
                key_code, action, ..
            }) => {
                let blind = self.blind_keys.contains(key_code);
                self.blind_keys.retain(|other| other != key_code);
                self.held_keys.retain(|other| other != key_code);
                if *action == KeyAction::Down {
                    self.held_keys.push(*key_code);
                } else {
                    return !blind;
                }
            }
            _ => {}
        }
        true
    }

    fn report(&self) {
        let phase = if self.locked && !self.controllable {
            "locked"
        } else if self.waiting_video_since.is_some() {
            "waiting_video"
        } else {
            "connected"
        };
        self.state(phase, None);
    }

    fn video_ready(&mut self, ready: bool, now: Instant) {
        if ready {
            self.waiting_video_since = None;
        } else {
            self.waiting_video_since.get_or_insert(now);
        }
        if self.opened {
            self.report();
        }
    }

    /// An ICE state change of this attempt: what ends it, else whether the network is gone.
    fn ice(
        &mut self,
        state: RTCIceConnectionState,
        recover_by: &mut Option<Instant>,
        now: Instant,
    ) -> Option<AttemptOutcome> {
        let outcome = ice_changed(state, self.opened, recover_by, now);
        if outcome.is_none() && self.reconnecting != recover_by.is_some() {
            self.reconnecting = recover_by.is_some();
            self.report();
        }
        outcome
    }

    /// Input made blind is dropped, not replayed when the link is back: all of it while the network
    /// is gone. While the link only does not answer, what goes where the pointer is goes too, but
    /// typing is kept, as the ordered channel delivers it once the link answers. Not after a dropped
    /// press: it may have been meant for what that press would have picked. Releases still wait, so
    /// that nothing stays held, as do requests and settings.
    fn holds_back(&self, packet: &OutboundPacket) -> bool {
        use openuu_core::protocol::KeyAction::Down;
        let pointed = matches!(
            packet,
            OutboundPacket::Pointer(_)
                | OutboundPacket::Control(
                    ControlMessage::MouseButton { action: Down, .. }
                        | ControlMessage::PairInput {
                            action: PairAction::Tap { .. } | PairAction::Scroll { .. },
                            ..
                        }
                )
        );
        let typed = matches!(
            packet,
            OutboundPacket::Control(
                ControlMessage::KeyEvent { action: Down, .. }
                    | ControlMessage::TextCommit { .. }
                    | ControlMessage::PairInput {
                        action: PairAction::Key { .. } | PairAction::Text { .. },
                        ..
                    }
            )
        );
        (self.reconnecting && (pointed || typed))
            || (self.stalled && (pointed || (typed && self.press_dropped)))
    }

    /// An acknowledgement comes back behind the Mac's pictures, so a full uplink there delays it
    /// although input still gets through. While the Mac's reports keep coming, the link is not blind.
    fn note_stall(&mut self, unanswered: bool, now: Instant) {
        self.stalled = unanswered && now.saturating_duration_since(self.heard) >= QUIET_AFTER;
        self.press_dropped &= self.stalled || self.reconnecting;
    }

    /// Whether the picture has been missing for too long. Time cut off, or locked without a lock
    /// screen to show, is not counted.
    fn picture_overdue(&mut self, now: Instant) -> bool {
        let Some(since) = self.waiting_video_since.as_mut() else {
            return false;
        };
        if (self.locked && !self.controllable) || self.reconnecting {
            *since = now;
        }
        now.saturating_duration_since(*since) >= PICTURE_TIMEOUT
    }

    fn update_path(&mut self, relayed: bool, rtt_ms: u32) {
        self.relayed = relayed;
        self.rtt_ms = rtt_ms;
        self.report();
    }

    /// What the Mac says on the control channel: the end of the attempt, if that is what it says.
    fn control(&mut self, ctrl: ControlMessage) -> Option<AttemptOutcome> {
        match ctrl {
            ControlMessage::SessionEnded { reason } => {
                return Some(AttemptOutcome::Failed(ended(reason)));
            }
            ControlMessage::WindowList { windows, error } => {
                // The list clears the UI error, so it must be delivered first.
                if let Ok(data) = serde_json::to_string(&windows) {
                    self.emit("windows", data);
                }
                if error.is_some() {
                    self.emit("windows_error", "无法获取窗口列表");
                }
            }
            mut ctrl @ (ControlMessage::AppList { .. }
            | ControlMessage::AppLaunchResult { .. }
            | ControlMessage::PrivacyScreen { .. }) => {
                match &mut ctrl {
                    ControlMessage::AppList { error: Some(e), .. } => {
                        *e = "无法获取应用列表".into()
                    }
                    ControlMessage::AppLaunchResult { error: Some(e), .. } => {
                        *e = "无法启动应用".into()
                    }
                    _ => {}
                }
                if let Ok(data) = serde_json::to_string(&ctrl) {
                    self.emit("app_control", data);
                }
            }
            ControlMessage::SessionLocked {
                locked,
                controllable,
            } => {
                self.locked = locked;
                self.controllable = locked && controllable;
                if locked {
                    self.held_buttons.clear();
                    self.held_keys.clear();
                }
                self.emit("locked", locked);
                self.report();
            }
            ControlMessage::PathReport {
                relayed,
                rtt_ms,
                fps,
                bitrate_kbps,
            } => {
                self.fps = fps.round() as u32;
                self.bitrate_kbps = bitrate_kbps;
                self.update_path(relayed, rtt_ms);
            }
            ControlMessage::ClipboardText { text } => self.emit("clipboard", text),
            _ => {}
        }
        None
    }
}

fn ended(reason: EndReason) -> &'static str {
    match reason {
        EndReason::TakenOver => TAKEN_OVER,
        EndReason::CaptureStopped => CAPTURE_STOPPED,
    }
}

fn signal_error(code: &str) -> &'static str {
    match code {
        "connection_replaced" | "session_taken_over" => TAKEN_OVER,
        "sharing_stopped" => CAPTURE_STOPPED,
        "host_offline" => "目标电脑已离线，请检查网络后重试",
        "host_syncing" => "目标电脑正在同步授权，请稍后重试",
        "host_locked" => "请先在远端 Mac 上解锁，再重新连接",
        "host_permissions" => "请在远端 Mac 开启屏幕录制和辅助功能",
        "sharing_disabled" => "目标电脑已暂停远程共享",
        "device_revoked" => REVOKED,
        "unauthorized"
        | "auth_failed"
        | "auth_required"
        | "session_expired"
        | "device_token_required"
        | "account_cert_required"
        | "invalid_device_cert" => AUTH_FAILED,
        "ice_config_failed" => "无法获取连接配置，请检查网络和中继服务",
        _ => "信令服务连接失败，请稍后重试",
    }
}

/// Trouble on the way to the Mac, which another try may get past: nothing was decided against this
/// controller.
fn trying_again_may_help(reason: &str) -> bool {
    [
        NETWORK_LOST,
        RELAY_FAILED,
        AUTH_TIMED_OUT,
        SERVICE_UNREACHABLE,
        HOST_ABSENT,
        NO_RELAY,
    ]
    .contains(&reason)
        || [
            "host_offline",
            "host_syncing",
            "ice_config_failed",
            "controller_conflict",
        ]
        .iter()
        .any(|code| signal_error(code) == reason)
}

fn controller_signal(
    frame: Option<Result<Message, WsError>>,
) -> Result<Option<SignalMessage>, &'static str> {
    let text = match frame {
        Some(Ok(Message::Text(text))) => text,
        None | Some(Err(_) | Ok(Message::Close(_))) => return Err(NETWORK_LOST),
        // Tungstenite queues Pong automatically and flushes it on the next read/write.
        Some(Ok(Message::Ping(_) | Message::Pong(_))) => return Ok(None),
        Some(Ok(_)) => return Ok(None),
    };
    match serde_json::from_str(&text).ok() {
        Some(SignalMessage::TakeoverNotice { .. }) => Err(TAKEN_OVER),
        Some(SignalMessage::Error { code, .. }) => Err(signal_error(&code)),
        signal => Ok(signal),
    }
}

/// Whether trouble on the signaling socket ends the attempt. Picture and input of an open session
/// do not run through the service, so then only a decision about this controller does.
fn signal_ends_session(reason: &str, opened: bool) -> bool {
    !opened || [TAKEN_OVER, CAPTURE_STOPPED, REVOKED].contains(&reason)
}

/// How long to wait to hear why the peer closed. A host without `session_ended` writes its
/// takeover notice only after answering the new viewer, so the close arrives first. It answers
/// that one about as fast as it answered this controller, after at most 3 s of gathering.
fn close_wait(answered_after: Duration) -> Duration {
    answered_after
        .saturating_add(Duration::from_secs(1))
        .clamp(Duration::from_secs(2), Duration::from_secs(4))
}

/// Why the peer closed an open session: a lost network, unless the Mac or the service says within
/// `wait` that it was meant.
async fn close_reason(
    mut signals: impl Stream<Item = Result<Message, WsError>> + Unpin,
    events: &mut mpsc::UnboundedReceiver<PeerEvent>,
    wait: Duration,
) -> &'static str {
    let told = async {
        loop {
            tokio::select! {
                // What the Mac itself said may be queued behind the close.
                biased;
                Some(event) = events.recv() => {
                    if let PeerEvent::Control(ControlMessage::SessionEnded { reason }) = event {
                        break ended(reason);
                    }
                }
                frame = signals.next() => match controller_signal(frame) {
                    Err(reason) if signal_ends_session(reason, true) => break reason,
                    // The socket is gone, and with it anything it could still say.
                    Err(NETWORK_LOST) => break NETWORK_LOST,
                    _ => {}
                }
            }
        }
    };
    timeout(wait, told).await.unwrap_or(NETWORK_LOST)
}

async fn send_signal(ws: &mut SignalSocket, signal: SignalMessage) -> Result<(), &'static str> {
    let text = serde_json::to_string(&signal).map_err(|_| "无法发送连接请求")?;
    ws.send(Message::Text(text.into()))
        .await
        .map_err(|_| NETWORK_LOST)
}

async fn authenticate(
    host_id: &str,
    config: &ClientConnectConfig,
) -> Result<(IceBundle, SignalSocket), &'static str> {
    let pk_raw = STANDARD
        .decode(&config.host_pubkey_b64)
        .map_err(|_| HOST_IDENTITY_FAILED)?;
    let pk_arr: [u8; 32] = pk_raw.try_into().map_err(|_| HOST_IDENTITY_FAILED)?;
    let pinned_host = PinnedHost::from_pubkey(pk_arr);

    let data_dir = config
        .data_dir
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(crate::host_ipc::default_data_dir);
    let identity =
        load_or_create_controller_identity(&data_dir).map_err(|_| "无法读取本机设备身份")?;

    let bearer_token = if config.device_cert_json.is_some() {
        let acct = crate::account_client::AccountClient::new(data_dir.clone());
        let tok = acct
            .device_session_token(&config.signal_url, &config.device_id)
            .await
            .map_err(|e| {
                if e == "device_revoked" {
                    signal_error(&e)
                } else {
                    "设备认证失败，请检查网络和设备授权"
                }
            })?;
        Some(tok)
    } else {
        None
    };

    let service = if bearer_token.is_none() {
        ServiceSettings::load(&data_dir).map_err(|_| "无法读取服务授权配置")?
    } else {
        None
    };
    if let Some(profile) = &service
        && (config.signal_url != profile.signal_url
            || !profile.hosts.iter().any(|h| {
                h.host_id == host_id
                    && h.host_pubkey_b64 == config.host_pubkey_b64
                    && h.device_id == config.device_id
            }))
    {
        return Err("该设备未获当前服务授权，请重新输入授权码");
    }
    let ice_bundle = fetch_ice_bundle(
        &config.signal_url,
        host_id,
        &config.device_id,
        bearer_token.as_deref(),
        service.as_ref(),
    )
    .await
    .map_err(|err| {
        match err
            .downcast_ref::<reqwest::Error>()
            .and_then(reqwest::Error::status)
        {
            Some(reqwest::StatusCode::FORBIDDEN) if service.is_some() => HOST_ABSENT,
            Some(reqwest::StatusCode::UNAUTHORIZED) if service.is_some() => {
                "服务密钥无效，请返回设备页检查服务器设置"
            }
            Some(reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN) => AUTH_FAILED,
            _ => signal_error("ice_config_failed"),
        }
    })?;

    let mut request = crate::account_client::windows_capable_ws_request(&config.signal_url)
        .map_err(|_| "服务地址无效")?;
    if let Some(profile) = &service {
        request.headers_mut().insert(
            openuu_core::service::SERVICE_KEY_HEADER,
            crate::service::admission_header(profile).map_err(|_| AUTH_FAILED)?,
        );
    }
    let (mut ws, _) = tokio_tungstenite::connect_async(request)
        .await
        .map_err(|err| match err {
            WsError::Http(response) if matches!(response.status().as_u16(), 401 | 403) => {
                AUTH_FAILED
            }
            _ => SERVICE_UNREACHABLE,
        })?;

    if let Some(ref tok) = bearer_token {
        let auth = SignalMessage::AuthSession {
            session_token: tok.clone(),
            device_id: config.device_id.clone(),
            actor: openuu_core::protocol::DeviceActor::Controller,
            last_revocation_seq: config.known_revocation_seq.unwrap_or(0),
        };
        send_signal(&mut ws, auth).await?;
    }

    let hello = SignalMessage::ConnectHello {
        host_id: host_id.to_owned(),
        device_id: config.device_id.clone(),
        device_cert_json: config.device_cert_json.clone(),
        known_revocation_seq: config.known_revocation_seq,
        resume: config.resume,
    };
    send_signal(&mut ws, hello).await?;

    loop {
        let Some(SignalMessage::ConnectChallenge {
            nonce_b64,
            host_pubkey_b64,
            host_sig_b64,
            resume: accepted,
            ..
        }) = controller_signal(ws.next().await)?
        else {
            continue;
        };
        if config.resume && !accepted {
            return Err(HOST_TOO_OLD);
        }
        let nonce: [u8; 32] = STANDARD
            .decode(&nonce_b64)
            .map_err(|_| HOST_IDENTITY_FAILED)?
            .try_into()
            .map_err(|_| HOST_IDENTITY_FAILED)?;
        let presented_pk: [u8; 32] = STANDARD
            .decode(&host_pubkey_b64)
            .map_err(|_| HOST_IDENTITY_FAILED)?
            .try_into()
            .map_err(|_| HOST_IDENTITY_FAILED)?;
        let host_sig = STANDARD
            .decode(&host_sig_b64)
            .map_err(|_| HOST_IDENTITY_FAILED)?;
        pinned_host
            .verify_host_handshake(&presented_pk, &nonce, &config.device_id, &host_sig)
            .map_err(|_| HOST_IDENTITY_FAILED)?;

        let transcript = device_auth_transcript(&config.device_id, &nonce);
        let dev_sig = identity.sign(&transcript);
        let resp = SignalMessage::ConnectResponse {
            host_id: host_id.to_owned(),
            device_id: config.device_id.clone(),
            nonce_b64,
            device_sig_b64: STANDARD.encode(dev_sig),
        };
        send_signal(&mut ws, resp).await?;
        return Ok((ice_bundle, ws));
    }
}

async fn run_controller_task(
    host_id: &str,
    stream_id: &str,
    config: ClientConnectConfig,
    viewport: ViewportSpec,
    mut outbound_rx: mpsc::UnboundedReceiver<OutboundPacket>,
    session: &mut ControllerSession<'_>,
) -> Result<(), &'static str> {
    let (ice_bundle, mut ws) = tokio::select! {
        biased;
        _ = session.stop.clone() => return Ok(()),
        result = timeout(AUTH_TIMEOUT, authenticate(host_id, &config)) =>
            result.map_err(|_| AUTH_TIMED_OUT)??,
    };

    // Keep the authenticated socket for the single TURN retry.
    for (policy, servers, open_timeout) in [
        (
            RTCIceTransportPolicy::All,
            ice_bundle.all_servers,
            DIRECT_TIMEOUT,
        ),
        (
            RTCIceTransportPolicy::Relay,
            ice_bundle.relay_servers,
            RELAY_TIMEOUT,
        ),
    ] {
        let relay = policy == RTCIceTransportPolicy::Relay;
        if relay && servers.is_empty() {
            return Err(NO_RELAY);
        }
        session.relayed = relay;
        session.state(
            if relay {
                "switching_relay"
            } else {
                "probing_direct"
            },
            None,
        );

        let mut peer = None;
        let (ready_tx, ready_rx) = oneshot::channel();
        let outcome = supervise_attempt(
            session.stop.clone(),
            open_timeout,
            ready_rx,
            run_peer_attempt(
                host_id,
                stream_id,
                &config,
                &viewport,
                servers,
                policy,
                &mut ws,
                &mut outbound_rx,
                session,
                &mut peer,
                ready_tx,
            ),
        )
        .await;
        // Bound the wait without cancelling a slow WebRTC shutdown.
        if let Some(pc) = peer {
            let close = tokio::spawn(async move { pc.close().await });
            let _ = timeout(Duration::from_secs(2), close).await;
        }
        match outcome {
            AttemptOutcome::Stopped => return Ok(()),
            AttemptOutcome::Failed(reason) => return Err(reason),
            AttemptOutcome::NegotiationFailed if session.opened => return Err(NETWORK_LOST),
            AttemptOutcome::NegotiationFailed => continue,
        }
    }
    Err(RELAY_FAILED)
}

#[derive(Debug, PartialEq, Eq)]
enum AttemptOutcome {
    Stopped,
    NegotiationFailed,
    Failed(&'static str),
}

async fn supervise_attempt(
    stop: Shared<Notified<'_>>,
    open_timeout: Duration,
    ready: oneshot::Receiver<()>,
    attempt: impl std::future::Future<Output = anyhow::Result<AttemptOutcome>>,
) -> AttemptOutcome {
    tokio::select! {
        biased;
        _ = stop => AttemptOutcome::Stopped,
        // A successful handshake disables this arm for the rest of the attempt.
        Err(_) = timeout(open_timeout, ready) => AttemptOutcome::NegotiationFailed,
        result = attempt => result.unwrap_or(AttemptOutcome::NegotiationFailed),
    }
}

#[cfg(target_os = "macos")]
use crate::video_view::push_annex_b_frame as push_video_frame;

#[cfg(not(target_os = "macos"))]
fn push_video_frame(_stream_id: &str, _annex_b: &[u8], _pts_us: i64) -> bool {
    true
}

#[derive(PartialEq, Eq)]
enum Playback {
    Missing,
    #[cfg(target_os = "macos")]
    Decoding,
    Ready,
}

#[cfg(target_os = "macos")]
async fn playback(stream_id: &str) -> Playback {
    let Some(handle) = crate::video_view::bound_handle(stream_id) else {
        return Playback::Missing;
    };
    // Checking AppKit may wait for its main queue. Never hold the view map
    // or occupy a WebRTC worker while doing so. Handles are never recycled.
    let state = tokio::task::spawn_blocking(move || unsafe {
        crate::mac_ffi::openuu_mac_video_view_state(handle as *mut _)
    })
    .await;
    if crate::video_view::bound_handle(stream_id) != Some(handle) {
        return Playback::Missing;
    }
    match state {
        Ok(2) => Playback::Ready,
        Ok(1) => Playback::Decoding,
        _ => Playback::Missing,
    }
}

#[cfg(not(target_os = "macos"))]
async fn playback(_stream_id: &str) -> Playback {
    Playback::Ready
}

async fn read_or_deadline<F: std::future::Future>(
    read: std::pin::Pin<&mut F>,
    deadline: Option<Instant>,
) -> Option<F::Output> {
    tokio::select! {
        result = read => Some(result),
        _ = async {
            if let Some(deadline) = deadline {
                tokio::time::sleep_until(deadline.into()).await;
            } else {
                std::future::pending::<()>().await;
            }
        } => None,
    }
}

/// Consume RTP in sequence order and request an IDR after loss. Loss is
/// detected from RTP sequence gaps, independent of WebRTC statistics.
async fn run_video_pipeline(
    track: Arc<webrtc::track::track_remote::TrackRemote>,
    stream_id: String,
    pc: std::sync::Weak<webrtc::peer_connection::RTCPeerConnection>,
    peer_tx: &mpsc::UnboundedSender<PeerEvent>,
) {
    use crate::jbuf::{JitterConfig, RtpIn};
    use crate::video_receiver::{RtpClock, VideoEvent, VideoReceiver, send_nack, send_pli};

    let mut config = JitterConfig::default();
    // This is local receiver configuration, not part of the IPC schema.
    if let Ok(ms) = std::env::var("OPENUU_JITTER_BUFFER_MS")
        && let Ok(ms) = ms.parse::<u64>()
    {
        config.frame_timeout = Duration::from_millis(ms.clamp(1, 5_000));
    }
    let mut receiver = VideoReceiver::new(config);
    let media_ssrc = track.ssrc();
    let sender_ssrc = rand::random::<u32>();
    let mut clock = RtpClock::default();
    // TrackRemote::read_rtp is not cancellation safe. Keep the same read
    // future alive when a jitter or PLI deadline wins the race.
    let read = track.read_rtp();
    tokio::pin!(read);
    let render = cfg!(target_os = "macos");
    let mut visible = false;
    let mut check_at = None;
    let mut decoding_since = None;
    if render {
        receiver.await_parameters();
    }
    loop {
        let deadline = receiver
            .next_deadline(Instant::now())
            .into_iter()
            .chain(check_at)
            .min();
        let events = match read_or_deadline(read.as_mut(), deadline).await {
            Some(Ok((packet, _))) => {
                read.set(track.read_rtp());
                receiver.push(
                    RtpIn {
                        sequence_number: packet.header.sequence_number,
                        timestamp: packet.header.timestamp,
                        marker: packet.header.marker,
                        payload: packet.payload,
                    },
                    Instant::now(),
                )
            }
            Some(Err(_)) => break,
            None => receiver.poll(Instant::now()),
        };

        let now = Instant::now();
        let mut request = false;
        let mut missed = false;
        for event in events {
            match event {
                VideoEvent::Frame { timestamp, annex_b } => {
                    // The jitter buffer may release a batch. After a missed
                    // delivery, none of its remaining frames are safe to feed.
                    if render && !missed {
                        missed = !push_video_frame(&stream_id, &annex_b, clock.pts_us(timestamp));
                        check_at.get_or_insert(now + Duration::from_millis(80));
                    }
                    receiver.recycle_frame(annex_b);
                }
                VideoEvent::RequestKeyframe => request = true,
                VideoEvent::Nack(sequence_numbers) => {
                    let Some(pc) = pc.upgrade() else { return };
                    let _ = send_nack(&pc, sender_ssrc, media_ssrc, &sequence_numbers).await;
                }
            }
        }
        if !missed && check_at.is_some_and(|t| now >= t) {
            let state = playback(&stream_id).await;
            if state == Playback::Ready {
                if !visible {
                    let _ = peer_tx.send(PeerEvent::VideoReady(true));
                }
                visible = true;
                decoding_since = None;
                check_at = Some(now + Duration::from_secs(1));
            } else {
                // A submitted sample is not proof of decoder output. Allow
                // asynchronous rendering to finish before requesting a retry.
                let since = *decoding_since.get_or_insert(now);
                missed = state == Playback::Missing
                    || visible
                    || now.duration_since(since) >= Duration::from_secs(1);
                check_at = Some(now + Duration::from_millis(80));
            }
        }
        if missed {
            if visible {
                let _ = peer_tx.send(PeerEvent::VideoReady(false));
            }
            visible = false;
            decoding_since = None;
            check_at = None;
            request |= receiver.decoder_lost(now);
        }
        if request {
            let Some(pc) = pc.upgrade() else { return };
            let _ = send_pli(&pc, sender_ssrc, media_ssrc).await;
        }
    }
}

#[cfg(target_os = "macos")]
struct AudioPlayerGuard(usize);

#[cfg(target_os = "macos")]
impl AudioPlayerGuard {
    fn create() -> Self {
        Self(unsafe { crate::mac_ffi::openuu_mac_audio_player_create() as usize })
    }

    #[cfg(test)]
    fn null() -> Self {
        Self(0)
    }

    fn feed_opus(&self, raw_opus: &[u8]) {
        if self.0 != 0 && !raw_opus.is_empty() {
            unsafe {
                crate::mac_ffi::openuu_mac_audio_player_feed_opus(
                    self.0 as *mut std::ffi::c_void,
                    raw_opus.as_ptr(),
                    raw_opus.len(),
                );
            }
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for AudioPlayerGuard {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe {
                crate::mac_ffi::openuu_mac_audio_player_destroy(self.0 as *mut std::ffi::c_void);
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
struct AudioPlayerGuard;

#[cfg(not(target_os = "macos"))]
impl AudioPlayerGuard {
    fn create() -> Self {
        Self
    }

    #[cfg(test)]
    fn null() -> Self {
        Self
    }

    fn feed_opus(&self, _raw_opus: &[u8]) {}
}

enum PeerEvent {
    Ice(RTCIceConnectionState),
    Open,
    VideoReady(bool),
    Closed,
    Control(ControlMessage),
    Clipboard(openuu_core::clipboard::Event),
}

fn ice_changed(
    state: RTCIceConnectionState,
    opened: bool,
    recover_by: &mut Option<Instant>,
    now: Instant,
) -> Option<AttemptOutcome> {
    match state {
        RTCIceConnectionState::Connected | RTCIceConnectionState::Completed => *recover_by = None,
        RTCIceConnectionState::Disconnected if opened => {
            recover_by.get_or_insert(now + ICE_GRACE);
        }
        RTCIceConnectionState::Disconnected
        | RTCIceConnectionState::Failed
        | RTCIceConnectionState::Closed => {
            return Some(if opened {
                AttemptOutcome::Failed(NETWORK_LOST)
            } else {
                AttemptOutcome::NegotiationFailed
            });
        }
        _ => {}
    }
    None
}

/// The media stack of one connection attempt: what the controller can receive.
fn controller_api() -> webrtc::error::Result<API> {
    let mut engine = MediaEngine::default();
    let h264_codec = RTCRtpCodecCapability {
        mime_type: "video/H264".into(),
        clock_rate: 90_000,
        sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
            .into(),
        rtcp_feedback: vec![
            RTCPFeedback {
                typ: "nack".into(),
                parameter: String::new(),
            },
            RTCPFeedback {
                typ: "nack".into(),
                parameter: "pli".into(),
            },
        ],
        ..Default::default()
    };
    engine.register_codec(
        RTCRtpCodecParameters {
            capability: h264_codec,
            payload_type: 102,
            ..Default::default()
        },
        RTPCodecType::Video,
    )?;
    let opus_codec = RTCRtpCodecCapability {
        mime_type: "audio/opus".into(),
        clock_rate: 48_000,
        channels: 2,
        sdp_fmtp_line: "minptime=10;useinbandfec=1".into(),
        ..Default::default()
    };
    engine.register_codec(
        RTCRtpCodecParameters {
            capability: opus_codec,
            payload_type: 111,
            ..Default::default()
        },
        RTPCodecType::Audio,
    )?;

    // Without webrtc-rs's NACK generator, which also asks for frames that were given up on: the
    // video pipeline asks from what its jitter buffer is still waiting for.
    let registry = configure_rtcp_reports(Registry::new());
    let registry = configure_twcc_receiver_only(registry, &mut engine)?;
    // The default, 64 packets, throws away a repair that arrives behind 150 ms of video.
    let mut settings = SettingEngine::default();
    settings.set_srtp_replay_protection_window(1024);
    Ok(APIBuilder::new()
        .with_setting_engine(settings)
        .with_media_engine(engine)
        .with_interceptor_registry(registry)
        .build())
}

#[allow(clippy::too_many_arguments)]
async fn run_peer_attempt(
    host_id: &str,
    stream_id: &str,
    config: &ClientConnectConfig,
    viewport: &ViewportSpec,
    ice_servers: Vec<RTCIceServer>,
    ice_policy: RTCIceTransportPolicy,
    ws: &mut SignalSocket,
    outbound_rx: &mut mpsc::UnboundedReceiver<OutboundPacket>,
    session: &mut ControllerSession<'_>,
    peer: &mut Option<Arc<RTCPeerConnection>>,
    ready_tx: oneshot::Sender<()>,
) -> anyhow::Result<AttemptOutcome> {
    let api = controller_api()?;
    let pc = Arc::new(
        api.new_peer_connection(RTCConfiguration {
            ice_servers,
            ice_transport_policy: ice_policy,
            ..Default::default()
        })
        .await?,
    );
    *peer = Some(Arc::clone(&pc));

    pc.add_transceiver_from_kind(
        RTPCodecType::Video,
        Some(RTCRtpTransceiverInit {
            direction: RTCRtpTransceiverDirection::Recvonly,
            send_encodings: Vec::new(),
        }),
    )
    .await?;
    pc.add_transceiver_from_kind(
        RTPCodecType::Audio,
        Some(RTCRtpTransceiverInit {
            direction: RTCRtpTransceiverDirection::Recvonly,
            send_encodings: Vec::new(),
        }),
    )
    .await?;

    let ctrl_dc = pc.create_data_channel("control", None).await?;
    let ptr_dc = pc
        .create_data_channel(
            "pointer",
            Some(RTCDataChannelInit {
                ordered: Some(false),
                max_retransmits: Some(0),
                ..Default::default()
            }),
        )
        .await?;

    let (sig_out_tx, mut sig_out_rx) = mpsc::unbounded_channel::<String>();
    let ice_host = host_id.to_string();
    let device_id = config.device_id.as_str();
    let ice_dev = device_id.to_string();
    pc.on_ice_candidate(Box::new(move |cand| {
        let tx = sig_out_tx.clone();
        let h = ice_host.clone();
        let d = ice_dev.clone();
        Box::pin(async move {
            if let Some(c) = cand
                && let Ok(jc) = c.to_json()
                && let Ok(s) = serde_json::to_string(&SignalMessage::IceCandidate {
                    host_id: h,
                    device_id: d,
                    candidate: jc.candidate,
                    sdp_mid: jc.sdp_mid,
                    sdp_mline_index: jc.sdp_mline_index,
                })
            {
                let _ = tx.send(s);
            }
        })
    }));

    // Each attempt owns its receiver. Late callbacks cannot publish into a retry.
    let (peer_tx, mut peer_rx) = mpsc::unbounded_channel();
    let tx = peer_tx.clone();
    pc.on_ice_connection_state_change(Box::new(move |state| {
        let _ = tx.send(PeerEvent::Ice(state));
        Box::pin(async {})
    }));
    let tx = peer_tx.clone();
    pc.on_peer_connection_state_change(Box::new(move |state| {
        if matches!(
            state,
            RTCPeerConnectionState::Closed | RTCPeerConnectionState::Failed
        ) {
            let _ = tx.send(PeerEvent::Closed);
        }
        Box::pin(async {})
    }));

    let stream_video = stream_id.to_string();
    let pc_for_tracks = Arc::downgrade(&pc);
    let tx = peer_tx.clone();
    pc.on_track(Box::new(move |track, receiver, _| {
        let sid = stream_video.clone();
        let pc = pc_for_tracks.clone();
        let tx = tx.clone();
        // WebRTC announces the next track only after this callback finishes, so reading here would
        // let sound and picture block each other.
        tokio::spawn(async move {
            if track.kind() == RTPCodecType::Video {
                crate::video_receiver::read_sender_reports(receiver);
                run_video_pipeline(track, sid, pc, &tx).await;
                let _ = tx.send(PeerEvent::Closed);
            } else if track.kind() == RTPCodecType::Audio {
                let mut opus = OpusPacket;
                let player = AudioPlayerGuard::create();
                while let Ok((pkt, _)) = track.read_rtp().await {
                    if let Ok(raw_opus) = opus.depacketize(&pkt.payload) {
                        player.feed_opus(&raw_opus);
                    }
                }
            }
        });
        Box::pin(async {})
    }));

    let tx = peer_tx.clone();
    ctrl_dc.on_open(Box::new(move || {
        let _ = tx.send(PeerEvent::Open);
        Box::pin(async {})
    }));
    let tx = peer_tx.clone();
    ctrl_dc.on_close(Box::new(move || {
        let _ = tx.send(PeerEvent::Closed);
        Box::pin(async {})
    }));
    let tx = peer_tx.clone();
    ctrl_dc.on_error(Box::new(move |_| {
        let _ = tx.send(PeerEvent::Closed);
        Box::pin(async {})
    }));
    let tx = peer_tx.clone();
    let input = InputWriter::spawn(Arc::clone(&ctrl_dc), Arc::clone(&ptr_dc), move || {
        let _ = tx.send(PeerEvent::Closed);
    });
    let tx = peer_tx.clone();
    ctrl_dc.on_message(Box::new(move |msg| {
        if let Ok(ctrl) = ControlMessage::decode_checked(&msg.data) {
            let _ = tx.send(PeerEvent::Control(ctrl));
        }
        Box::pin(async {})
    }));

    // What is copied travels on a channel of its own, between Macs, and stops with the attempt.
    let _clipboard = match crate::clipboard::system_pasteboard() {
        Some(pasteboard)
            if config.target_platform == Some(openuu_core::protocol::DevicePlatform::MacOs) =>
        {
            let label = openuu_core::clipboard::CHANNEL;
            // Queued apart from input, which goes first.
            let init = RTCDataChannelInit {
                protocol: Some(openuu_core::clipboard::PROTOCOL.to_owned()),
                ..Default::default()
            };
            let channel = pc.create_data_channel(label, Some(init)).await?;
            let tx = peer_tx.clone();
            Some(crate::clipboard::serve(
                &channel,
                pasteboard,
                openuu_core::clipboard::cache_dir(),
                session.clipboard_switch.clone(),
                move |event| {
                    let _ = tx.send(PeerEvent::Clipboard(event));
                },
            ))
        }
        _ => None,
    };

    let offer = pc.create_offer(None).await?;
    let offer_sdp = offer.sdp.clone();
    pc.set_local_description(offer).await?;
    let offer = SignalMessage::Offer {
        host_id: host_id.to_string(),
        device_id: device_id.to_string(),
        sdp: offer_sdp,
    };
    if let Err(reason) = send_signal(ws, offer).await {
        return Ok(AttemptOutcome::Failed(reason));
    }
    let offered = Instant::now();
    let mut answered_after = Duration::MAX;

    let mut ready_tx = Some(ready_tx);
    // Window-only hosts need an app selection before they can send video.
    let wait_for_desktop = cfg!(target_os = "macos")
        && config.target_platform == Some(openuu_core::protocol::DevicePlatform::MacOs);
    let mut picture_ready = !wait_for_desktop;
    let mut recover_by: Option<Instant> = None;
    let mut signaling = true;
    let mut stats_tick = interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            _ = async { tokio::time::sleep_until(recover_by.unwrap().into()).await }, if recover_by.is_some() => {
                return Ok(AttemptOutcome::Failed(NETWORK_LOST));
            }
            Some(event) = peer_rx.recv() => match event {
                PeerEvent::Ice(state) => {
                    if let Some(outcome) = session.ice(state, &mut recover_by, Instant::now()) {
                        return Ok(outcome);
                    }
                }
                PeerEvent::Closed if !session.opened => return Ok(AttemptOutcome::NegotiationFailed),
                PeerEvent::Closed => {
                    let wait = close_wait(answered_after);
                    let reason = close_reason(&mut *ws, &mut peer_rx, wait).await;
                    return Ok(AttemptOutcome::Failed(reason));
                }
                PeerEvent::Open => {
                    let Some(ready) = ready_tx.take() else { continue };
                    let hs = ControlMessage::Handshake {
                        device_id: device_id.to_string(),
                        platform: crate::account_client::current_platform(),
                        viewport: viewport.clone(),
                    };
                    ctrl_dc.send(&serde_json::to_vec(&hs)?.into()).await?;
                    session.opened = true;
                    // Transport negotiation succeeded. Display readiness has a
                    // separate deadline and must never trigger a relay switch.
                    let _ = ready.send(());
                    session.video_ready(picture_ready, Instant::now());
                }
                PeerEvent::VideoReady(ready) => {
                    if wait_for_desktop {
                        picture_ready = ready;
                        if session.opened { session.video_ready(ready, Instant::now()); }
                    }
                }
                PeerEvent::Control(ctrl) if session.opened => {
                    session.heard = Instant::now();
                    if let Some(outcome) = session.control(ctrl) {
                        return Ok(outcome);
                    }
                }
                PeerEvent::Control(_) => {}
                PeerEvent::Clipboard(event) => session.clipboard(event),
            },
            Some(pkt) = outbound_rx.recv(), if session.opened => {
                session.note_stall(input.stalled(), Instant::now());
                if !session.lets_out(&pkt) { continue; }
                match pkt {
                    OutboundPacket::Control(c) => input.control(c),
                    OutboundPacket::Pointer(p) => input.pointer(p),
                }
            }
            Some(out_sig) = sig_out_rx.recv(), if signaling => {
                if ws.send(Message::Text(out_sig.into())).await.is_err() {
                    if signal_ends_session(NETWORK_LOST, session.opened) {
                        return Ok(AttemptOutcome::Failed(NETWORK_LOST));
                    }
                    signaling = false;
                }
            }
            _ = stats_tick.tick(), if session.opened => {
                if session.picture_overdue(Instant::now()) {
                    return Ok(AttemptOutcome::Failed("未能显示远程画面，请重新连接"));
                }
                let stats = pc.get_stats().await;
                for report in stats.reports.values() {
                    if let StatsReportType::CandidatePair(cp) = report
                        && cp.nominated
                    {
                        let rtt_ms = (cp.current_round_trip_time * 1000.0).round() as u32;
                        let mut relayed = ice_policy == RTCIceTransportPolicy::Relay;
                        if let Some(StatsReportType::LocalCandidate(lc)) =
                            stats.reports.get(&cp.local_candidate_id)
                            && format!("{:?}", lc.candidate_type)
                                .to_lowercase()
                                .contains("relay")
                        {
                            relayed = true;
                        }
                        if let Some(StatsReportType::RemoteCandidate(rc)) = stats.reports.get(&cp.remote_candidate_id)
                            && format!("{:?}", rc.candidate_type).to_lowercase().contains("relay")
                        {
                            relayed = true;
                        }
                        session.update_path(relayed, rtt_ms);
                        break;
                    }
                }
            }
            inbound = ws.next(), if signaling => match controller_signal(inbound) {
                Err(reason) if signal_ends_session(reason, session.opened) => {
                    return Ok(AttemptOutcome::Failed(reason));
                }
                // Stop reading a socket that is gone; other complaints are passing.
                Err(reason) => signaling = reason != NETWORK_LOST,
                Ok(Some(SignalMessage::Answer { sdp, .. })) => {
                    answered_after = offered.elapsed();
                    pc.set_remote_description(RTCSessionDescription::answer(sdp)?).await?;
                }
                Ok(Some(SignalMessage::IceCandidate { candidate, sdp_mid, sdp_mline_index, .. })) => {
                    let _ = pc.add_ice_candidate(RTCIceCandidateInit {
                        candidate,
                        sdp_mid,
                        sdp_mline_index,
                        username_fragment: None,
                    }).await;
                }
                _ => {}
            }
        }
    }
}

pub fn block_on_future<F: std::future::Future>(fut: F) -> F::Output {
    runtime().block_on(fut)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controller_ignores_heartbeats_but_fails_on_disconnect_or_takeover() {
        for frame in [
            Message::Ping(Default::default()),
            Message::Pong(Default::default()),
        ] {
            assert_eq!(controller_signal(Some(Ok(frame))), Ok(None));
        }
        for frame in [
            None,
            Some(Ok(Message::Close(None))),
            Some(Err(WsError::ConnectionClosed)),
        ] {
            assert_eq!(controller_signal(frame), Err(NETWORK_LOST));
        }
        let frame = r#"{"type":"takeover_notice","host_id":"h","new_device_id":"d"}"#;
        assert_eq!(
            controller_signal(Some(Ok(Message::Text(frame.into())))),
            Err(TAKEN_OVER)
        );
    }

    #[test]
    fn controller_uses_only_local_signal_error_messages() {
        for (code, expected) in [
            ("host_locked", "请先在远端 Mac 上解锁，再重新连接"),
            ("host_permissions", "请在远端 Mac 开启屏幕录制和辅助功能"),
            ("unauthorized", AUTH_FAILED),
            ("connection_replaced", TAKEN_OVER),
            ("session_taken_over", TAKEN_OVER),
            ("sharing_stopped", CAPTURE_STOPPED),
            ("untrusted-code", "信令服务连接失败，请稍后重试"),
        ] {
            let text = json!({"type":"error", "code":code, "message":"untrusted-diagnostic"});
            assert_eq!(
                controller_signal(Some(Ok(Message::Text(text.to_string().into())))),
                Err(expected)
            );
        }
    }

    #[tokio::test]
    async fn controller_cancel_interrupts_setup_and_prevents_a_retry() {
        let (stop, early) = (Notify::new(), Notify::new());
        let cancelled = stop.notified().shared();
        let (_tx, rx) = oneshot::channel();
        let outcome = supervise_attempt(cancelled.clone(), DIRECT_TIMEOUT, rx, async {
            stop.notify_one();
            std::future::pending().await
        })
        .await;
        assert_eq!(outcome, AttemptOutcome::Stopped);

        early.notify_one();
        for signal in [cancelled, early.notified().shared()] {
            let (_tx, rx) = oneshot::channel();
            let outcome = supervise_attempt(signal, RELAY_TIMEOUT, rx, async {
                panic!("cancelled peer setup must not be polled")
            })
            .await;
            assert_eq!(outcome, AttemptOutcome::Stopped);
        }
    }

    #[tokio::test]
    async fn controller_deadline_requires_a_control_handshake() {
        let stop = Notify::new();
        let (_tx, rx) = oneshot::channel();
        let outcome = supervise_attempt(
            stop.notified().shared(),
            Duration::ZERO,
            rx,
            std::future::pending(),
        )
        .await;
        assert_eq!(outcome, AttemptOutcome::NegotiationFailed);

        let (tx, rx) = oneshot::channel();
        tx.send(()).unwrap();
        let outcome = supervise_attempt(stop.notified().shared(), Duration::ZERO, rx, async {
            tokio::task::yield_now().await;
            Ok(AttemptOutcome::Failed(TAKEN_OVER))
        })
        .await;
        assert_eq!(outcome, AttemptOutcome::Failed(TAKEN_OVER));
    }

    #[test]
    fn controller_ice_grace_is_bounded_and_recovery_cancels_it() {
        use RTCIceConnectionState::{Connected, Disconnected, Failed};
        let now = Instant::now();
        let mut deadline = None;
        assert_eq!(
            ice_changed(Disconnected, false, &mut deadline, now),
            Some(AttemptOutcome::NegotiationFailed)
        );
        for at in [now, now + Duration::from_secs(1)] {
            assert_eq!(ice_changed(Disconnected, true, &mut deadline, at), None);
            assert_eq!(deadline, Some(now + ICE_GRACE));
        }
        assert_eq!(ice_changed(Connected, true, &mut deadline, now), None);
        assert_eq!(deadline, None);
        assert_eq!(
            ice_changed(Failed, true, &mut deadline, now),
            Some(AttemptOutcome::Failed(NETWORK_LOST))
        );
    }

    #[test]
    fn controller_waits_for_the_network_and_says_so() {
        use RTCIceConnectionState::{Connected, Disconnected};
        let stop = Notify::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let slot = Arc::new(Mutex::new(String::new()));
        let mut session = ControllerSession::new(&stop, tx, slot.clone(), Arc::default());
        let phase = || {
            let state: serde_json::Value = serde_json::from_str(&slot.lock().unwrap()).unwrap();
            state["phase"].as_str().unwrap().to_owned()
        };
        let now = Instant::now();
        let after = |seconds| now + Duration::from_secs(seconds);
        let mut recover_by = None;
        session.opened = true;
        session.video_ready(false, now);

        assert_eq!(session.ice(Disconnected, &mut recover_by, now), None);
        assert_eq!(recover_by, Some(after(25)));
        assert_eq!(phase(), "reconnecting");
        let key = |action| {
            OutboundPacket::Control(ControlMessage::KeyEvent {
                key_code: 0,
                modifiers: 0,
                action,
                text: None,
            })
        };
        let down = openuu_core::protocol::KeyAction::Down;
        assert!(session.holds_back(&key(down)));
        assert!(!session.holds_back(&key(openuu_core::protocol::KeyAction::Up)));
        let pointer = PointerMessage::MouseMove { x: 0.5, y: 0.5 };
        assert!(session.holds_back(&OutboundPacket::Pointer(pointer)));
        let restore = ControlMessage::RestorePhysicalDisplay { display_id: None };
        assert!(!session.holds_back(&OutboundPacket::Control(restore)));
        // Neither telemetry nor the picture paints over it.
        session.video_ready(true, now);
        session.update_path(false, 40);
        session.video_ready(false, now);
        assert_eq!(phase(), "reconnecting");
        // The wait for a picture does not run while there is no network.
        assert!(!session.picture_overdue(after(20)));

        assert_eq!(session.ice(Connected, &mut recover_by, after(21)), None);
        assert_eq!(recover_by, None);
        assert_eq!(phase(), "waiting_video");
        assert!(!session.holds_back(&key(down)));
        assert!(!session.picture_overdue(after(34)));
        assert!(session.picture_overdue(after(35)));
    }

    #[test]
    fn only_trouble_on_the_way_is_worth_another_try() {
        for reason in [
            NETWORK_LOST,
            RELAY_FAILED,
            SERVICE_UNREACHABLE,
            signal_error("host_offline"),
            signal_error("controller_conflict"),
        ] {
            assert!(trying_again_may_help(reason), "{reason}");
        }
        // Decided against this controller, or for the person to fix.
        for reason in [
            TAKEN_OVER,
            REVOKED,
            AUTH_FAILED,
            HOST_IDENTITY_FAILED,
            signal_error("host_locked"),
            signal_error("sharing_disabled"),
            CAPTURE_STOPPED,
        ] {
            assert!(!trying_again_may_help(reason), "{reason}");
        }
    }

    #[test]
    fn controller_keeps_an_open_session_without_the_signaling_service() {
        for reason in [NETWORK_LOST, signal_error("host_offline"), AUTH_FAILED] {
            assert!(signal_ends_session(reason, false), "{reason}");
            assert!(!signal_ends_session(reason, true), "{reason}");
        }
        for code in [
            "connection_replaced",
            "session_taken_over",
            "sharing_stopped",
            "device_revoked",
        ] {
            assert!(signal_ends_session(signal_error(code), true), "{code}");
        }
    }

    /// The controller's media stack receiving from a sender set up like the host's.
    struct Loopback {
        host: RTCPeerConnection,
        viewer: RTCPeerConnection,
        track: Arc<webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP>,
        /// Sequence numbers asked for again, as the sender hears them.
        asked: mpsc::UnboundedReceiver<Vec<u16>>,
        /// Sequence numbers that reach the controller.
        received: mpsc::UnboundedReceiver<u16>,
        ssrc: u32,
    }

    impl Loopback {
        async fn open() -> Self {
            use webrtc::api::interceptor_registry::register_default_interceptors;
            use webrtc::rtcp::transport_feedbacks::transport_layer_nack::TransportLayerNack;
            use webrtc::track::track_local::TrackLocal;
            use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;

            let feedback = |parameter: &str| RTCPFeedback {
                typ: "nack".into(),
                parameter: parameter.into(),
            };
            let h264 = RTCRtpCodecCapability {
                mime_type: "video/H264".into(),
                clock_rate: 90_000,
                sdp_fmtp_line:
                    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f".into(),
                rtcp_feedback: vec![feedback(""), feedback("pli")],
                ..Default::default()
            };
            let mut engine = MediaEngine::default();
            let codec = RTCRtpCodecParameters {
                capability: h264.clone(),
                payload_type: 102,
                ..Default::default()
            };
            engine.register_codec(codec, RTPCodecType::Video).unwrap();
            let registry = register_default_interceptors(Registry::new(), &mut engine).unwrap();
            let host = APIBuilder::new()
                .with_media_engine(engine)
                .with_interceptor_registry(registry)
                .build()
                .new_peer_connection(RTCConfiguration::default())
                .await
                .unwrap();
            let viewer = controller_api()
                .unwrap()
                .new_peer_connection(RTCConfiguration::default())
                .await
                .unwrap();
            let receive_only = RTCRtpTransceiverInit {
                direction: RTCRtpTransceiverDirection::Recvonly,
                send_encodings: Vec::new(),
            };
            viewer
                .add_transceiver_from_kind(RTPCodecType::Video, Some(receive_only))
                .await
                .unwrap();
            let (track_tx, mut track_rx) = mpsc::unbounded_channel();
            viewer.on_track(Box::new(move |remote, _, _| {
                let _ = track_tx.send(remote);
                Box::pin(async {})
            }));
            let track = Arc::new(TrackLocalStaticRTP::new(
                h264,
                "video".into(),
                "test".into(),
            ));
            let sender = host
                .add_track(Arc::clone(&track) as Arc<dyn TrackLocal + Send + Sync>)
                .await
                .unwrap();

            let offer = viewer.create_offer(None).await.unwrap();
            let mut gathered = viewer.gathering_complete_promise().await;
            viewer.set_local_description(offer).await.unwrap();
            gathered.recv().await;
            host.set_remote_description(viewer.local_description().await.unwrap())
                .await
                .unwrap();
            let answer = host.create_answer(None).await.unwrap();
            let mut gathered = host.gathering_complete_promise().await;
            host.set_local_description(answer).await.unwrap();
            gathered.recv().await;
            viewer
                .set_remote_description(host.local_description().await.unwrap())
                .await
                .unwrap();

            // Reading is what lets the sender's NACK responder see the requests.
            let (asked_tx, asked) = mpsc::unbounded_channel();
            tokio::spawn(async move {
                while let Ok((packets, _)) = sender.read_rtcp().await {
                    for packet in packets {
                        if let Some(nack) = packet.as_any().downcast_ref::<TransportLayerNack>() {
                            let pairs = nack.nacks.iter();
                            let _ = asked_tx.send(pairs.flat_map(|p| p.packet_list()).collect());
                        }
                    }
                }
            });
            let mut sequence_number = 0;
            let remote = timeout(Duration::from_secs(15), async {
                loop {
                    write(&track, sequence_number).await;
                    sequence_number += 1;
                    tokio::select! {
                        Some(remote) = track_rx.recv() => break remote,
                        _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                    }
                }
            })
            .await;
            let Ok(remote) = remote else {
                let (near, far) = (viewer.connection_state(), host.connection_state());
                panic!("no video track: viewer {near}, host {far}");
            };
            let ssrc = remote.ssrc();
            let (received_tx, received) = mpsc::unbounded_channel();
            tokio::spawn(async move {
                while let Ok((packet, _)) = remote.read_rtp().await {
                    let _ = received_tx.send(packet.header.sequence_number);
                }
            });
            Self {
                host,
                viewer,
                track,
                asked,
                received,
                ssrc,
            }
        }

        async fn close(self) {
            self.viewer.close().await.unwrap();
            self.host.close().await.unwrap();
        }
    }

    async fn write(
        track: &webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP,
        sequence_number: u16,
    ) {
        use webrtc::track::track_local::TrackLocalWriter as _;
        let packet = webrtc::rtp::packet::Packet {
            header: webrtc::rtp::header::Header {
                version: 2,
                sequence_number,
                timestamp: 100,
                marker: true,
                ..Default::default()
            },
            payload: bytes::Bytes::from_static(&[0x65, 1, 2, 3]),
        };
        track.write_rtp(&packet).await.unwrap();
    }

    #[tokio::test]
    async fn controller_asks_for_lost_packets_only_when_the_pipeline_says_so() {
        let mut link = Loopback::open().await;
        // A gap alone asks for nothing: the video pipeline decides what is still worth it.
        write(&link.track, 100).await;
        write(&link.track, 102).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(link.asked.try_recv().is_err(), "the stack asked on its own");

        crate::video_receiver::send_nack(&link.viewer, 1, link.ssrc, &[101])
            .await
            .unwrap();
        let asked = timeout(Duration::from_secs(5), link.asked.recv()).await;
        assert_eq!(asked.unwrap(), Some(vec![101]));
        link.close().await;
    }

    #[tokio::test]
    async fn controller_takes_a_repair_that_arrives_behind_many_packets() {
        let mut link = Loopback::open().await;
        for sequence_number in (100..200).filter(|&n| n != 101) {
            write(&link.track, sequence_number).await;
            // Leave the receiver room to take them off its socket.
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        write(&link.track, 101).await;
        timeout(Duration::from_secs(5), async {
            while link.received.recv().await != Some(101) {}
        })
        .await
        .expect("the late packet was thrown away");
        link.close().await;
    }

    #[test]
    fn controller_telemetry_preserves_lock_and_remote_media_rates() {
        let stop = Notify::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let slot = Arc::new(Mutex::new(String::new()));
        let mut session = ControllerSession::new(&stop, tx, slot.clone(), Arc::default());
        let snapshot = || serde_json::from_str::<serde_json::Value>(&slot.lock().unwrap()).unwrap();
        session.opened = true;
        session.control(ControlMessage::SessionLocked {
            locked: true,
            controllable: false,
        });
        session.control(ControlMessage::PathReport {
            relayed: true,
            rtt_ms: 40,
            fps: 29.9,
            bitrate_kbps: 4500,
        });
        assert_eq!(snapshot()["phase"], "locked");
        session.update_path(true, 56);
        assert_eq!(
            snapshot(),
            json!({"phase":"locked", "path":"relay", "rttMs":56, "fps":30, "bitrateKbps":4500})
        );
        session.control(ControlMessage::SessionLocked {
            locked: false,
            controllable: false,
        });
        assert_eq!(snapshot()["phase"], "connected");
    }

    #[test]
    fn controller_types_on_a_locked_mac_that_takes_input() {
        let stop = Notify::new();
        let (events, _events_rx) = mpsc::unbounded_channel();
        let slot = Arc::new(Mutex::new(String::new()));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sender = ControllerSender {
            tx,
            gate: Arc::default(),
        };
        let mut session = ControllerSession::new(&stop, events, slot.clone(), sender.gate.clone());
        let snapshot = || serde_json::from_str::<serde_json::Value>(&slot.lock().unwrap()).unwrap();
        let pointer = || OutboundPacket::Pointer(PointerMessage::MouseMove { x: 0.5, y: 0.5 });
        let text = || OutboundPacket::Control(ControlMessage::TextCommit { text: "pw".into() });
        session.opened = true;
        session.video_ready(true, Instant::now());
        session.control(ControlMessage::SessionLocked {
            locked: true,
            controllable: true,
        });
        assert_eq!(snapshot()["phase"], "connected");
        assert_eq!(snapshot()["lockScreen"], true);
        sender.send(pointer()).unwrap();
        sender.send(text()).unwrap();
        assert!(matches!(rx.try_recv(), Ok(OutboundPacket::Pointer(_))));
        assert!(matches!(
            rx.try_recv(),
            Ok(OutboundPacket::Control(ControlMessage::TextCommit { text })) if text == "pw"
        ));

        // A host from before only lets its lock screen be watched.
        session.control(ControlMessage::SessionLocked {
            locked: true,
            controllable: false,
        });
        assert_eq!(snapshot()["phase"], "locked");
        assert!(snapshot().get("lockScreen").is_none());
        assert!(sender.send(pointer()).is_err());

        session.control(ControlMessage::SessionLocked {
            locked: false,
            controllable: false,
        });
        assert_eq!(snapshot()["phase"], "connected");
        assert!(snapshot().get("lockScreen").is_none());
        sender.send(pointer()).unwrap();
    }

    #[test]
    fn controller_gives_up_on_a_lock_screen_that_never_shows() {
        let stop = Notify::new();
        let (events, _events_rx) = mpsc::unbounded_channel();
        let mut session = ControllerSession::new(&stop, events, Arc::default(), Arc::default());
        let now = Instant::now();
        session.opened = true;
        session.video_ready(false, now);
        session.control(ControlMessage::SessionLocked {
            locked: true,
            controllable: true,
        });
        assert!(session.picture_overdue(now + PICTURE_TIMEOUT));
        // One that takes no input shows nothing until it is unlocked: the wait does not run.
        session.control(ControlMessage::SessionLocked {
            locked: true,
            controllable: false,
        });
        assert!(!session.picture_overdue(now + PICTURE_TIMEOUT));
    }

    #[test]
    fn controller_forwards_what_privacy_screen_holds() {
        let stop = Notify::new();
        let (events, mut events_rx) = mpsc::unbounded_channel();
        let mut session = ControllerSession::new(&stop, events, Arc::default(), Arc::default());
        session.opened = true;
        for enabled in [true, false] {
            assert_eq!(
                session.control(ControlMessage::PrivacyScreen {
                    enabled,
                    at_the_mac: false
                }),
                None
            );
            let event: serde_json::Value =
                serde_json::from_str(&events_rx.try_recv().unwrap()).unwrap();
            assert_eq!(event["event"], "app_control");
            let data: serde_json::Value =
                serde_json::from_str(event["data"].as_str().unwrap()).unwrap();
            assert_eq!(data, json!({"type": "privacy_screen", "enabled": enabled}));
        }
        // Who lit them decides whether they are asked for again, so the UI hears that too.
        session.control(ControlMessage::PrivacyScreen {
            enabled: false,
            at_the_mac: true,
        });
        let event: serde_json::Value =
            serde_json::from_str(&events_rx.try_recv().unwrap()).unwrap();
        let data: serde_json::Value =
            serde_json::from_str(event["data"].as_str().unwrap()).unwrap();
        assert_eq!(
            data,
            json!({"type": "privacy_screen", "enabled": false, "at_the_mac": true})
        );
    }

    #[test]
    fn controller_forwards_what_the_clipboard_sync_says() {
        use openuu_core::clipboard::Event;
        let stop = Notify::new();
        let (events, mut events_rx) = mpsc::unbounded_channel();
        let session = ControllerSession::new(&stop, events, Arc::default(), Arc::default());
        for (event, data) in [
            (Event::Available, json!({"state": "available"})),
            (
                Event::Receiving { done: 1, total: 4 },
                json!({"state": "receiving", "done": 1, "total": 4}),
            ),
            (Event::TooBig, json!({"state": "too_big"})),
        ] {
            session.clipboard(event);
            let sent: serde_json::Value =
                serde_json::from_str(&events_rx.try_recv().unwrap()).unwrap();
            assert_eq!(sent, json!({"event": "clipboard_sync", "data": data}));
        }
    }

    #[test]
    fn controller_does_not_queue_input_while_connecting_locked_or_failed() {
        let stop = Notify::new();
        let (events, _events_rx) = mpsc::unbounded_channel();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sender = ControllerSender {
            tx,
            gate: Arc::default(),
        };
        let mut session =
            ControllerSession::new(&stop, events, Arc::default(), sender.gate.clone());
        let pointer = || OutboundPacket::Pointer(PointerMessage::MouseMove { x: 0.5, y: 0.5 });
        let text = || {
            OutboundPacket::Control(ControlMessage::TextCommit {
                text: "你好".into(),
            })
        };
        assert!(sender.send(pointer()).is_err());
        assert!(sender.send(text()).is_err());
        session.opened = true;
        let now = Instant::now();
        session.video_ready(false, now);
        session.update_path(false, 17);
        assert!(session.state_slot.lock().unwrap().contains("waiting_video"));
        assert!(sender.send(pointer()).is_err());
        assert!(sender.send(text()).is_err());
        session.control(ControlMessage::SessionLocked {
            locked: true,
            controllable: false,
        });
        session.video_ready(true, now);
        assert!(sender.send(pointer()).is_err());
        session.control(ControlMessage::SessionLocked {
            locked: false,
            controllable: false,
        });
        assert!(rx.try_recv().is_err());
        sender.send(pointer()).unwrap();
        session.control(ControlMessage::SessionLocked {
            locked: true,
            controllable: false,
        });
        assert!(sender.send(text()).is_err());
        session.control(ControlMessage::SessionLocked {
            locked: false,
            controllable: false,
        });
        sender.send(text()).unwrap();
        session.state("failed", Some(NETWORK_LOST));
        assert!(sender.send(pointer()).is_err());
        assert!(matches!(rx.try_recv(), Ok(OutboundPacket::Pointer(_))));
        assert!(
            matches!(rx.try_recv(), Ok(OutboundPacket::Control(ControlMessage::TextCommit { text })) if text == "你好")
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn controller_lifts_keys_and_buttons_while_it_waits_for_the_picture() {
        let stop = Notify::new();
        let (events, _events_rx) = mpsc::unbounded_channel();
        let (tx, _rx) = mpsc::unbounded_channel();
        let sender = ControllerSender {
            tx,
            gate: Arc::default(),
        };
        let mut session =
            ControllerSession::new(&stop, events, Arc::default(), sender.gate.clone());
        let key = |action| {
            OutboundPacket::Control(ControlMessage::KeyEvent {
                key_code: 0,
                modifiers: 0,
                action,
                text: None,
            })
        };
        let button = |action| {
            OutboundPacket::Control(ControlMessage::MouseButton {
                x: 0.5,
                y: 0.5,
                button: MouseButtonKind::Left,
                action,
                clicks: None,
            })
        };
        let now = Instant::now();
        session.opened = true;
        session.video_ready(true, now);
        assert!(session.lets_out(&button(KeyAction::Down)));

        // The decoder starts over while the button and a key are still down.
        session.video_ready(false, now);
        assert!(sender.send(key(KeyAction::Down)).is_err());
        assert!(sender.send(button(KeyAction::Down)).is_err());
        for release in [key(KeyAction::Up), button(KeyAction::Up)] {
            assert!(session.lets_out(&release));
            sender.send(release).unwrap();
        }
        // Nothing is held over there any more, so another mouse-up would only move its pointer.
        assert!(!session.lets_out(&button(KeyAction::Up)));

        // A press that was still queued when the picture went away never got there.
        session.video_ready(true, now);
        sender.send(button(KeyAction::Down)).unwrap();
        session.video_ready(false, now);
        assert!(!session.lets_out(&button(KeyAction::Down)));
        assert!(!session.lets_out(&button(KeyAction::Up)));

        // A locked Mac lets go of everything itself and takes nothing.
        session.video_ready(true, now);
        assert!(session.lets_out(&button(KeyAction::Down)));
        session.control(ControlMessage::SessionLocked {
            locked: true,
            controllable: false,
        });
        assert!(sender.send(key(KeyAction::Up)).is_err());
        session.control(ControlMessage::SessionLocked {
            locked: false,
            controllable: false,
        });
        session.video_ready(false, now);
        assert!(!session.lets_out(&button(KeyAction::Up)));
    }

    #[test]
    fn controller_drops_blind_input_and_lifts_only_what_went_over() {
        use MouseButtonKind::{Left, Right};
        use RTCIceConnectionState::{Connected, Disconnected};
        let stop = Notify::new();
        let (events, _events_rx) = mpsc::unbounded_channel();
        let mut session = ControllerSession::new(&stop, events, Arc::default(), Arc::default());
        let button = |button, action| {
            OutboundPacket::Control(ControlMessage::MouseButton {
                x: 0.5,
                y: 0.5,
                button,
                action,
                clicks: None,
            })
        };
        let now = Instant::now();
        let mut recover_by = None;
        session.opened = true;
        session.video_ready(true, now);
        // A drag under way, then the network goes.
        assert!(session.lets_out(&button(Left, KeyAction::Down)));
        session.ice(Disconnected, &mut recover_by, now);
        // A click made blind: neither half of it may go, now or later.
        assert!(!session.lets_out(&button(Right, KeyAction::Down)));
        assert!(!session.lets_out(&button(Right, KeyAction::Up)));
        assert!(session.lets_out(&button(Left, KeyAction::Up)));
        session.ice(Connected, &mut recover_by, now);
        // Answering again.
        session.note_stall(false, now);
        assert!(!session.lets_out(&button(Right, KeyAction::Up)));

        // While the control channel only does not answer, typing still goes and what goes where
        // the pointer is does not, until a press has been dropped.
        let text = OutboundPacket::Control(ControlMessage::TextCommit { text: "a".into() });
        let pointer = OutboundPacket::Pointer(PointerMessage::MouseMove { x: 0.5, y: 0.5 });
        let request = OutboundPacket::Control(ControlMessage::RequestWindows);
        let pair = |action| {
            OutboundPacket::Control(ControlMessage::PairInput {
                request_id: 1,
                window_id: 2,
                action,
            })
        };
        session.stalled = true;
        assert!(session.lets_out(&text));
        assert!(session.lets_out(&pair(PairAction::Text { text: "a".into() })));
        assert!(!session.lets_out(&pointer));
        assert!(!session.lets_out(&pair(PairAction::Scroll { dx: 0.0, dy: 1.0 })));
        assert!(!session.lets_out(&button(Left, KeyAction::Down)));
        assert!(!session.lets_out(&button(Left, KeyAction::Up)));
        assert!(!session.lets_out(&text));
        assert!(!session.lets_out(&pair(PairAction::Text { text: "a".into() })));
        assert!(session.lets_out(&request));
        session.note_stall(false, now);
        assert!(session.lets_out(&text));

        // A key pressed blind is not lifted either, but one already held is, even after it repeated.
        let key = |key_code, action| {
            OutboundPacket::Control(ControlMessage::KeyEvent {
                key_code,
                modifiers: 0,
                action,
                text: None,
            })
        };
        assert!(session.lets_out(&key(1, KeyAction::Down)));
        session.reconnecting = true;
        assert!(!session.lets_out(&key(1, KeyAction::Down)));
        assert!(!session.lets_out(&key(2, KeyAction::Down)));
        assert!(session.lets_out(&key(1, KeyAction::Up)));
        assert!(!session.lets_out(&key(2, KeyAction::Up)));
        session.reconnecting = false;
        assert!(session.lets_out(&key(2, KeyAction::Down)));
        assert!(session.lets_out(&key(2, KeyAction::Up)));

        // An acknowledgement alone may only be late, while the Mac is still heard.
        session.heard = now;
        for (unanswered, at, held) in [(true, 500, false), (true, 1000, true), (false, 1000, false)]
        {
            session.note_stall(unanswered, now + Duration::from_millis(at));
            assert_eq!(
                !session.lets_out(&pointer),
                held,
                "{unanswered} after {at} ms"
            );
        }

        // A lock lifts everything on the Mac, so a press made blind after it is a new one.
        session.stalled = false;
        assert!(session.lets_out(&key(3, KeyAction::Down)));
        session.control(ControlMessage::SessionLocked {
            locked: true,
            controllable: false,
        });
        session.control(ControlMessage::SessionLocked {
            locked: false,
            controllable: false,
        });
        session.reconnecting = true;
        assert!(!session.lets_out(&key(3, KeyAction::Down)));
        assert!(!session.lets_out(&key(3, KeyAction::Up)));
    }

    #[test]
    fn controller_ends_for_good_when_the_mac_says_why() {
        let stop = Notify::new();
        let (events, _events_rx) = mpsc::unbounded_channel();
        let mut session = ControllerSession::new(&stop, events, Arc::default(), Arc::default());
        session.opened = true;
        for (said, reason) in [
            (EndReason::TakenOver, TAKEN_OVER),
            (EndReason::CaptureStopped, CAPTURE_STOPPED),
        ] {
            assert_eq!(
                session.control(ControlMessage::SessionEnded { reason: said }),
                Some(AttemptOutcome::Failed(reason))
            );
        }
        assert_eq!(
            session.control(ControlMessage::SessionLocked {
                locked: true,
                controllable: false
            }),
            None
        );
    }

    #[test]
    fn controller_waits_longer_for_the_reason_from_a_host_that_answers_slowly() {
        for (answered_after, wait) in [(100, 2000), (2000, 3000), (3200, 4000), (9000, 4000)] {
            let answered_after = Duration::from_millis(answered_after);
            assert_eq!(close_wait(answered_after), Duration::from_millis(wait));
        }
    }

    #[tokio::test]
    async fn controller_hears_why_the_peer_closed_before_it_calls_the_network_lost() {
        use futures_util::stream;
        let text = |value: serde_json::Value| Ok(Message::Text(value.to_string().into()));
        let (events_tx, mut events) = mpsc::unbounded_channel();
        let soon = Duration::from_millis(50);
        let never = Duration::from_secs(3600);
        // A host without `session_ended` writes its notice only after it has closed the peer.
        let takeover = json!({"type":"takeover_notice", "host_id":"h", "new_device_id":"d"});
        let revoked = json!({"type":"error", "code":"device_revoked", "message":""});
        let offline = json!({"type":"error", "code":"host_offline", "message":""});
        for (said, wait, reason) in [
            (
                vec![Ok(Message::Ping(Default::default())), text(takeover)],
                never,
                TAKEN_OVER,
            ),
            (vec![text(revoked)], never, REVOKED),
            (vec![Ok(Message::Close(None))], never, NETWORK_LOST),
            (vec![text(offline)], soon, NETWORK_LOST),
        ] {
            let signals = stream::iter(said).chain(stream::pending());
            assert_eq!(close_reason(signals, &mut events, wait).await, reason);
        }

        // The Mac's own word, read only after the close was noticed.
        let stopped = ControlMessage::SessionEnded {
            reason: EndReason::CaptureStopped,
        };
        events_tx.send(PeerEvent::Closed).unwrap();
        events_tx.send(PeerEvent::Control(stopped)).unwrap();
        assert_eq!(
            close_reason(stream::pending(), &mut events, never).await,
            CAPTURE_STOPPED
        );
    }

    #[test]
    fn controller_cancel_suppresses_late_events_and_failure_after_retry() {
        let (old_stop, stop) = (Notify::new(), Notify::new());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let slot = Arc::new(Mutex::new(String::new()));
        let mut old = ControllerSession::new(&old_stop, tx.clone(), slot.clone(), Arc::default());
        old_stop.notify_one();
        let mut current = ControllerSession::new(&stop, tx, slot.clone(), Arc::default());
        current.relayed = true;
        current.state("failed", Some(RELAY_FAILED));
        old.control(ControlMessage::SessionLocked {
            locked: true,
            controllable: false,
        });
        old.state("failed", Some(NETWORK_LOST));
        let event: serde_json::Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        let state: serde_json::Value = serde_json::from_str(&slot.lock().unwrap()).unwrap();
        assert_eq!(event, json!({"event":"state", "data":state.to_string()}));
        assert_eq!(state["path"], "relay");
        assert_eq!(state["reason"], RELAY_FAILED);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn deadlines_do_not_cancel_a_pending_video_read() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct DropProbe(Arc<AtomicBool>);
        impl Drop for DropProbe {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        let probe = DropProbe(Arc::clone(&dropped));
        let (tx, rx) = tokio::sync::oneshot::channel();
        let read = async move {
            let _probe = probe;
            rx.await.unwrap()
        };
        tokio::pin!(read);

        for _ in 0..3 {
            assert_eq!(
                read_or_deadline(read.as_mut(), Some(Instant::now())).await,
                None
            );
            assert!(!dropped.load(Ordering::SeqCst));
        }
        tx.send(42).unwrap();
        assert_eq!(read_or_deadline(read.as_mut(), None).await, Some(42));
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[test]
    fn media_sink_adapters_ignore_empty_or_null_targets() {
        push_video_frame("", &[], 0);
        push_video_frame(
            "unregistered-stream",
            &[0x00, 0x00, 0x00, 0x01, 0x67],
            1_000,
        );
        let guard = AudioPlayerGuard::null();
        guard.feed_opus(&[]);
        guard.feed_opus(&[0xf8, 0xff, 0xfe]);
    }
}
