use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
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
#[cfg(any(target_os = "macos", test))]
use openuu_core::protocol::{MAX_TEXT_COMMIT_BYTES, Password};
use openuu_core::service::ServiceSettings;
use openuu_screen::{ScreenSay, ScreenSide, ScreenTurn};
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
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::ice_transport::ice_candidate_type::RTCIceCandidateType;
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
use webrtc::stats::{StatsReport, StatsReportType};

use crate::awake;
use crate::ice_cache::{self, IceBundle};
use crate::input_writer::InputWriter;
use crate::offer::carrying_handshake;
use crate::timeline::{Step, Timeline};
use crate::warm_socket;
use webrtc::data_channel::RTCDataChannel;
use webrtc::ice::candidate::CandidatePairState;
use webrtc::ice_transport::ice_gatherer_state::RTCIceGathererState;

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

pub(crate) fn ws_to_http_url(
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
    #[cfg(any(target_os = "macos", test))]
    Unlock(Unlock),
}

/// The login password of the other Mac, for its lock screen and nothing else.
#[cfg(any(target_os = "macos", test))]
pub struct Unlock {
    secret: String,
    /// Hears whether the other Mac typed it.
    typed: oneshot::Sender<bool>,
}

/// Hears what the other Mac did with a password that went over. When the answer is lost with the
/// connection, the password may have been typed.
#[cfg(any(target_os = "macos", test))]
struct Unlocking(Option<oneshot::Sender<bool>>);

#[cfg(any(target_os = "macos", test))]
impl Unlocking {
    fn hear(&mut self, entered: bool) {
        if let Some(typed) = self.0.take() {
            let _ = typed.send(entered);
        }
    }
}

#[cfg(any(target_os = "macos", test))]
impl Drop for Unlocking {
    fn drop(&mut self) {
        self.hear(true);
    }
}

// Never the password.
#[cfg(any(target_os = "macos", test))]
impl std::fmt::Debug for Unlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Unlock")
    }
}

/// Return and the Enter of the number pad, as a Mac numbers its keys.
const RETURN_KEYS: [u16; 2] = [0x24, 0x4c];

/// How far the person is with a password of their own on the lock screen. An unlock after they sent it off says nothing
/// for the saved one. Return with nothing typed before it may only be meant to hurry the Mac.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ByHand {
    Nothing,
    Typed,
    SentOff,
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

    /// Types `secret` on the lock screen of the other Mac, and returns whether that Mac did, or may have:
    /// true also when the connection ends before it answers. A password one message cannot carry is not
    /// sent at all.
    #[cfg(any(target_os = "macos", test))]
    pub async fn unlock(&self, secret: String) -> bool {
        if secret.len() > MAX_TEXT_COMMIT_BYTES {
            return false;
        }
        let (typed, answer) = oneshot::channel();
        self.send(OutboundPacket::Unlock(Unlock { secret, typed }))
            .is_ok()
            && answer.await.unwrap_or(false)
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
/// The other Mac gives up a peer that is silent for this long.
const HOST_WAITS: Duration = Duration::from_secs(30);
/// This Mac slept this long during an attempt: the attempt is given up, so that the next one starts.
const SLEPT_AWAY: Duration = Duration::from_secs(30);
/// This Mac lost an address and got another, and the other one was not heard for this long: it is on
/// another network.
const CARRIED_AFTER: Duration = Duration::from_secs(2);
/// It lost an address and got none: that one may be back in a moment.
const CUT_OFF_AFTER: Duration = Duration::from_secs(5);
/// Nothing sent on the control channel got there for this long, although the Mac is heard.
const ONE_WAY_FOR: Duration = Duration::from_secs(10);
/// An open session's Mac reports on the control channel twice a second.
const QUIET_AFTER: Duration = Duration::from_secs(1);
/// How long a kept socket may stay silent before it counts as dead, shorter than the time a new one takes.
const WARM_ANSWER: Duration = Duration::from_secs(2);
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

pub(crate) type SignalSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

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
    /// The Mac signed the keys that this connection is encrypted with, so it ends there and nowhere before.
    answer_signed: bool,
    /// The Mac said on this connection that it knows the password message, and it is that Mac for certain.
    takes_unlock: bool,
    /// What the person did on the lock screen since the saved password went there.
    by_hand: ByHand,
    /// The password that went over. Every Mac that takes one answers.
    #[cfg(any(target_os = "macos", test))]
    unlocking: Option<Unlocking>,
    waiting_video_since: Option<Instant>,
    relayed: bool,
    rtt_ms: u32,
    fps: u32,
    bitrate_kbps: u32,
    /// The network is gone for now; the session waits for it.
    reconnecting: bool,
    /// When the Mac was last heard on the control channel, on this clock and on the one that goes on while
    /// this Mac sleeps.
    heard: Instant,
    heard_awake: Duration,
    /// The addresses of this Mac while the other one was heard.
    addresses: HashSet<IpAddr>,
    /// Since when nothing sent on the control channel gets there although the Mac is heard.
    one_way_since: Option<Instant>,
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
            answer_signed: false,
            takes_unlock: false,
            by_hand: ByHand::Nothing,
            #[cfg(any(target_os = "macos", test))]
            unlocking: None,
            waiting_video_since: None,
            relayed: false,
            rtt_ms: 0,
            fps: 0,
            bitrate_kbps: 0,
            reconnecting: false,
            heard: Instant::now(),
            heard_awake: awake::now(),
            addresses: HashSet::new(),
            one_way_since: None,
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
            "takesUnlock": self.takes_unlock,
        });
        // Its lock screen is in the picture and takes typing, so the session stays useful.
        if self.locked && self.controllable && matches!(phase, "connected" | "waiting_video") {
            payload["lockScreen"] = true.into();
        }
        if self.by_hand == ByHand::SentOff {
            payload["unlockByHand"] = true.into();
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
        #[cfg(any(target_os = "macos", test))]
        if let OutboundPacket::Unlock(unlock) = packet {
            // On the desktop it could be read, and what waits for the link may only be typed there. A Mac
            // that does not know the message takes nothing, and nothing goes for a caller that has gone.
            // One at a time: the answer does not say which it is for.
            return self.takes_unlock
                && self.unlocking.is_none()
                && self.locked
                && self.controllable
                && !self.stalled
                && !self.reconnecting
                && !unlock.typed.is_closed();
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
                    self.typed_by_hand(RETURN_KEYS.contains(key_code));
                } else {
                    return !blind;
                }
            }
            OutboundPacket::Control(ControlMessage::TextCommit { .. }) => self.typed_by_hand(false),
            _ => {}
        }
        true
    }

    /// Whether this Mac takes the password is said again on each connection, and an answer to one comes on its own.
    fn connection_opens(&mut self) {
        self.takes_unlock = false;
        #[cfg(any(target_os = "macos", test))]
        {
            self.unlocking = None;
        }
    }

    fn typed_by_hand(&mut self, sent_off: bool) {
        match (self.by_hand, sent_off) {
            (ByHand::Nothing, false) if self.locked => self.by_hand = ByHand::Typed,
            (ByHand::Typed, true) if self.locked => {
                self.by_hand = ByHand::SentOff;
                self.report();
            }
            _ => {}
        }
    }

    /// The one message that types the password on the lock screen.
    #[cfg(any(target_os = "macos", test))]
    fn unlock(&mut self, unlock: Unlock) -> ControlMessage {
        if std::mem::replace(&mut self.by_hand, ByHand::Nothing) == ByHand::SentOff {
            self.report();
        }
        self.unlocking = Some(Unlocking(Some(unlock.typed)));
        ControlMessage::Unlock {
            password: Password(unlock.secret),
        }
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

    /// The Mac was heard on the control channel, while this one had these `addresses`.
    fn hear(&mut self, addresses: HashSet<IpAddr>) {
        self.heard = Instant::now();
        self.heard_awake = awake::now();
        self.addresses = addresses;
    }

    /// Whether a new session is a quicker way back to the Mac than waiting for this one: this Mac slept for longer than
    /// the other one waits, was carried to another network, or nothing it sends gets there any more. `in_use` is
    /// the address the session leaves from, when it is known: only the going of that one is a network gone.
    fn way_gone(
        &mut self,
        in_use: Option<IpAddr>,
        addresses: &HashSet<IpAddr>,
        unanswered: bool,
        now: Instant,
        clock: Duration,
    ) -> bool {
        let quiet = now.saturating_duration_since(self.heard);
        let one_way = unanswered && quiet < CARRIED_AFTER;
        let since = one_way.then(|| self.one_way_since.unwrap_or(now));
        self.one_way_since = since;
        let stuck = since.is_some_and(|since| now.duration_since(since) >= ONE_WAY_FOR);

        let by_clock = clock.saturating_sub(self.heard_awake);
        let overslept = by_clock.saturating_sub(quiet) >= HOST_WAITS;

        // The address in use going is a network gone, and another one going is not, while that one is there.
        // One that this Mac was not heard with cannot be told apart from the others: any going counts then.
        let left = match in_use {
            Some(base) if self.addresses.contains(&base) => !addresses.contains(&base),
            _ => !self.addresses.is_subset(addresses),
        };
        let arrived = !addresses.is_subset(&self.addresses);
        let moved = left && (quiet >= CUT_OFF_AFTER || arrived && quiet >= CARRIED_AFTER);
        stuck || overslept || moved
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
            // Without that signature the service could be at the other end, and would be given the password.
            ControlMessage::TakesUnlock => {
                self.takes_unlock = self.answer_signed;
                self.report();
            }
            #[cfg(any(target_os = "macos", test))]
            ControlMessage::UnlockTried { entered } => {
                if let Some(mut unlocking) = self.unlocking.take() {
                    unlocking.hear(entered);
                }
            }
            // Of the path this Mac knows more itself: the other one does not measure the round trip.
            ControlMessage::PathReport {
                fps, bitrate_kbps, ..
            } => {
                self.fps = fps.round() as u32;
                self.bitrate_kbps = bitrate_kbps;
                self.report();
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

/// What a connect has before its peer connection: the service's ICE answer, and a signaling socket
/// that has said hello.
struct Greeted {
    ice: IceBundle,
    ws: SignalSocket,
    identity: MasterIdentity,
    pinned_host: PinnedHost,
    /// The key of the answer when it was kept from an earlier connect rather than asked for now.
    kept_key: Option<ice_cache::Key>,
    /// The socket was an idle one that a status poll kept, not one opened for this connect.
    warm: bool,
}

/// Why a signaling socket did not open.
#[derive(Debug)]
pub(crate) enum OpenError {
    /// The signal URL is not one a socket can be opened to.
    Address,
    /// The admission header of the service could not be built.
    Admission,
    /// The service refused the upgrade with 401 or 403.
    Refused(u16),
    /// The service gave no socket: it is unreachable, or it answered with something else.
    Unreachable,
}

/// Opens a signaling socket to `signal_url`, admitted by `service` when there is one.
pub(crate) async fn open_signal(
    signal_url: &str,
    service: Option<&ServiceSettings>,
) -> Result<SignalSocket, OpenError> {
    let mut request = crate::account_client::windows_capable_ws_request(signal_url)
        .map_err(|_| OpenError::Address)?;
    if let Some(profile) = service {
        request.headers_mut().insert(
            openuu_core::service::SERVICE_KEY_HEADER,
            crate::service::admission_header(profile).map_err(|_| OpenError::Admission)?,
        );
    }
    match tokio_tungstenite::connect_async(request).await {
        Ok((ws, _)) => Ok(ws),
        Err(WsError::Http(response)) if matches!(response.status().as_u16(), 401 | 403) => {
            Err(OpenError::Refused(response.status().as_u16()))
        }
        Err(_) => Err(OpenError::Unreachable),
    }
}

/// What a refusal by the service says. A kept ICE answer hides that refusal until a socket meets it, so
/// a socket refused the same way gives the message the answer would have given.
fn refusal(status: u16, service: bool) -> &'static str {
    match status {
        403 if service => HOST_ABSENT,
        401 if service => "服务密钥无效，请返回设备页检查服务器设置",
        _ => AUTH_FAILED,
    }
}

/// What an ICE answer that was not given says to the user.
fn ice_refusal(err: &anyhow::Error, service: bool) -> &'static str {
    match err
        .downcast_ref::<reqwest::Error>()
        .and_then(reqwest::Error::status)
    {
        Some(status) if matches!(status.as_u16(), 401 | 403) => refusal(status.as_u16(), service),
        _ => signal_error("ice_config_failed"),
    }
}

/// What a socket that did not open says to the user. A refusal reaches a socket first only when the
/// ICE answer was kept, and then it reads as the answer would have.
fn socket_failure(err: OpenError, service: bool, kept: bool) -> &'static str {
    match err {
        OpenError::Address => "服务地址无效",
        OpenError::Admission => AUTH_FAILED,
        OpenError::Refused(status) if kept => refusal(status, service),
        OpenError::Refused(_) => AUTH_FAILED,
        OpenError::Unreachable => SERVICE_UNREACHABLE,
    }
}

/// A kept ICE answer hides the service's "offline" answer to its ICE request until the hello meets it.
/// That is said as the request would have said it.
fn kept_refusal(reason: &'static str, kept: bool) -> &'static str {
    if kept && reason == signal_error("host_offline") {
        HOST_ABSENT
    } else {
        reason
    }
}

/// Sends the session token when there is one, then the hello of the connect.
async fn send_hello(
    ws: &mut SignalSocket,
    host_id: &str,
    config: &ClientConnectConfig,
    bearer_token: Option<&str>,
) -> Result<(), &'static str> {
    if let Some(token) = bearer_token {
        let auth = SignalMessage::AuthSession {
            session_token: token.to_owned(),
            device_id: config.device_id.clone(),
            actor: openuu_core::protocol::DeviceActor::Controller,
            last_revocation_seq: config.known_revocation_seq.unwrap_or(0),
        };
        send_signal(ws, auth).await?;
    }
    let hello = SignalMessage::ConnectHello {
        host_id: host_id.to_owned(),
        device_id: config.device_id.clone(),
        device_cert_json: config.device_cert_json.clone(),
        known_revocation_seq: config.known_revocation_seq,
        resume: config.resume,
    };
    send_signal(ws, hello).await
}

/// Starts a connect. The ICE answer is kept or asked for while the socket opens, and the socket is an
/// idle one that a status poll kept (when `warm_allowed`) or a new one. Then comes the hello.
async fn greet(
    host_id: &str,
    config: &ClientConnectConfig,
    timeline: &Timeline,
    warm_allowed: bool,
) -> Result<Greeted, &'static str> {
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

    let key = ice_cache::Key {
        signal_url: config.signal_url.clone(),
        service_key: service
            .as_ref()
            .map(|profile| profile.service_key.clone())
            .unwrap_or_default(),
        host_id: host_id.to_owned(),
        device_id: config.device_id.clone(),
    };
    let warm_profile = service
        .as_ref()
        .filter(|_| warm_allowed && bearer_token.is_none());
    let answer = ice_cache::resolve(
        &key,
        &config.signal_url,
        bearer_token.as_deref(),
        service.as_ref(),
    );
    let socket = async {
        match warm_profile {
            Some(profile) => match warm_socket::take(profile).await {
                Some(socket) => Ok((socket, true)),
                None => open_signal(&config.signal_url, service.as_ref())
                    .await
                    .map(|socket| (socket, false)),
            },
            None => open_signal(&config.signal_url, service.as_ref())
                .await
                .map(|socket| (socket, false)),
        }
    };
    let (answer, socket) = tokio::join!(answer, socket);
    // The ICE answer's refusal is said first, as it always was.
    let (ice, from_kept) = answer.map_err(|err| ice_refusal(&err, service.is_some()))?;
    let kept_key = from_kept.then(|| key.clone());
    let (mut ws, mut warm) =
        socket.map_err(|err| socket_failure(err, service.is_some(), from_kept))?;
    timeline.reach(Step::Socket);

    if let Err(reason) = send_hello(&mut ws, host_id, config, bearer_token.as_deref()).await {
        if !warm {
            return Err(reason);
        }
        // An idle socket that was dead costs no more than a new one, and says nothing of the old.
        timeline.restart_from(Step::Socket);
        ws = open_signal(&config.signal_url, service.as_ref())
            .await
            .map_err(|err| socket_failure(err, service.is_some(), from_kept))?;
        warm = false;
        timeline.reach(Step::Socket);
        send_hello(&mut ws, host_id, config, bearer_token.as_deref()).await?;
    }
    Ok(Greeted {
        ice,
        ws,
        identity,
        pinned_host,
        kept_key,
        warm,
    })
}

/// Waits for the host's challenge, checks the host's signature over the nonce, and answers it with this
/// device's signature. Nothing else of this device goes out before that check.
async fn answer_challenge(
    ws: &mut SignalSocket,
    host_id: &str,
    config: &ClientConnectConfig,
    identity: &MasterIdentity,
    pinned_host: &PinnedHost,
    timeline: &Timeline,
) -> Result<(), &'static str> {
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
        timeline.reach(Step::Challenge);

        let transcript = device_auth_transcript(&config.device_id, &nonce);
        let dev_sig = identity.sign(&transcript);
        let resp = SignalMessage::ConnectResponse {
            host_id: host_id.to_owned(),
            device_id: config.device_id.clone(),
            nonce_b64,
            device_sig_b64: STANDARD.encode(dev_sig),
        };
        return send_signal(ws, resp).await;
    }
}

/// The challenge answered within the time its socket deserves. A kept socket that stays silent is dead:
/// it is said as a lost network, so that the connect opens a socket of its own.
fn verified_challenge<'a>(
    ws: &'a mut SignalSocket,
    host_id: &'a str,
    config: &'a ClientConnectConfig,
    identity: &'a MasterIdentity,
    pinned_host: &'a PinnedHost,
    timeline: &'a Timeline,
    warm: bool,
) -> impl std::future::Future<Output = Result<(), &'static str>> + 'a {
    let limit = if warm { WARM_ANSWER } else { AUTH_TIMEOUT };
    async move {
        match timeout(
            limit,
            answer_challenge(ws, host_id, config, identity, pinned_host, timeline),
        )
        .await
        {
            Ok(result) => result,
            Err(_) if warm => Err(NETWORK_LOST),
            Err(_) => Err(AUTH_TIMED_OUT),
        }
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
    // The timeline starts at the click, which is when the session task is started.
    let timeline = Timeline::starting(Instant::now());
    let mut kept_key = None;
    let result = connect(
        host_id,
        stream_id,
        &config,
        &viewport,
        &mut outbound_rx,
        session,
        &timeline,
        &mut kept_key,
    )
    .await;
    // A kept ICE answer that led to no picture is not kept for the next connect.
    if let Some(key) = kept_key
        && result.is_err()
        && !session.opened
    {
        ice_cache::forget(&key);
    }
    timeline.log(
        path_of(session.relayed),
        if result.is_ok() { "stopped" } else { "failed" },
    );
    result
}

/// What the attempts of a connect start from: the socket on which the host's challenge was answered,
/// the key of that host, the servers of the relay, and the peer connection of the first attempt.
struct SetUp {
    ws: SignalSocket,
    pinned_host: PinnedHost,
    relay_servers: Vec<RTCIceServer>,
    first: anyhow::Result<Prepared>,
}

/// Greets the host and answers its challenge. A kept socket that is dead gives way to a new one at once.
async fn set_up(
    host_id: &str,
    stream_id: &str,
    config: &ClientConnectConfig,
    viewport: &ViewportSpec,
    clipboard_switch: watch::Receiver<bool>,
    timeline: &Arc<Timeline>,
    kept_key: &mut Option<ice_cache::Key>,
) -> Result<SetUp, &'static str> {
    let greeted = timeout(AUTH_TIMEOUT, greet(host_id, config, timeline, true))
        .await
        .map_err(|_| AUTH_TIMED_OUT)??;
    *kept_key = greeted.kept_key.clone();
    let Greeted {
        ice,
        mut ws,
        identity,
        pinned_host,
        warm,
        ..
    } = greeted;
    let IceBundle {
        all_servers,
        relay_servers,
    } = ice;

    // The first attempt's peer connection is made while the host's challenge is on its way.
    let first = prepare_peer(
        stream_id,
        host_id,
        config,
        viewport,
        all_servers,
        RTCIceTransportPolicy::All,
        timeline,
        clipboard_switch,
    );
    let (first, verdict) = tokio::join!(
        first,
        verified_challenge(
            &mut ws,
            host_id,
            config,
            &identity,
            &pinned_host,
            timeline,
            warm
        ),
    );
    if let Err(reason) = verdict {
        if reason != NETWORK_LOST || !warm {
            return Err(kept_refusal(reason, kept_key.is_some()));
        }
        // The kept socket was dead: the connect goes on over a socket of its own, and the peer
        // connection already made serves it.
        timeline.restart_from(Step::Socket);
        let again = timeout(AUTH_TIMEOUT, greet(host_id, config, timeline, false))
            .await
            .map_err(|_| AUTH_TIMED_OUT)??;
        ws = again.ws;
        *kept_key = again.kept_key.clone();
        verified_challenge(
            &mut ws,
            host_id,
            config,
            &identity,
            &pinned_host,
            timeline,
            false,
        )
        .await
        .map_err(|reason| kept_refusal(reason, kept_key.is_some()))?;
    }
    Ok(SetUp {
        ws,
        pinned_host,
        relay_servers,
        first,
    })
}

/// The offers that a connect has sent, and what tells the answers of its host from any other.
struct Offers {
    host: PinnedHost,
    host_id: String,
    device_id: String,
    sent: Vec<String>,
}

impl Offers {
    /// How many offers were sent after the one that the host signed `answer` for. None when it signed it for none of
    /// them: then somebody on the way made or changed it.
    fn since(&self, answer: &str, sig_b64: &str) -> Option<usize> {
        let sig = STANDARD.decode(sig_b64).ok()?;
        let signed_for = |offer: &String| {
            self.host
                .verify_answer(&self.host_id, &self.device_id, offer, answer, &sig)
                .is_ok()
        };
        self.sent.iter().rev().position(signed_for)
    }
}

/// The attempts of one connect: a direct one, then, when the first ran out of time with paths still
/// open, one with the relay only.
#[allow(clippy::too_many_arguments)]
async fn connect(
    host_id: &str,
    stream_id: &str,
    config: &ClientConnectConfig,
    viewport: &ViewportSpec,
    outbound_rx: &mut mpsc::UnboundedReceiver<OutboundPacket>,
    session: &mut ControllerSession<'_>,
    timeline: &Arc<Timeline>,
    kept_key: &mut Option<ice_cache::Key>,
) -> Result<(), &'static str> {
    let clipboard_switch = session.clipboard_switch.clone();
    let SetUp {
        mut ws,
        pinned_host,
        relay_servers,
        first,
    } = tokio::select! {
        biased;
        _ = session.stop.clone() => return Ok(()),
        ready = set_up(host_id, stream_id, config, viewport, clipboard_switch, timeline, kept_key) => ready?,
    };
    let has_relay = !relay_servers.is_empty();
    let mut prepared = Some(first);
    let mut offers = Offers {
        host: pinned_host,
        host_id: host_id.to_owned(),
        device_id: config.device_id.clone(),
        sent: Vec::new(),
    };

    for (policy, open_timeout) in [
        (RTCIceTransportPolicy::All, DIRECT_TIMEOUT),
        (RTCIceTransportPolicy::Relay, RELAY_TIMEOUT),
    ] {
        let relay = policy == RTCIceTransportPolicy::Relay;
        if relay && !has_relay {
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

        let attempt = match prepared.take() {
            Some(first) => first,
            None => {
                timeline.restart_from(Step::Answer);
                prepare_peer(
                    stream_id,
                    host_id,
                    config,
                    viewport,
                    relay_servers.clone(),
                    policy,
                    timeline,
                    session.clipboard_switch.clone(),
                )
                .await
            }
        };
        let (ready_tx, ready_rx) = oneshot::channel();
        let mut closing = Closing::default();
        let outcome = match attempt {
            Ok(mut attempt) => {
                std::mem::swap(&mut closing, &mut attempt.closing);
                supervise_attempt(
                    session.stop.clone(),
                    open_timeout,
                    ready_rx,
                    send_and_run(
                        attempt,
                        &mut ws,
                        &mut offers,
                        outbound_rx,
                        session,
                        ready_tx,
                        timeline,
                    ),
                )
                .await
            }
            Err(_) => AttemptOutcome::NegotiationFailed,
        };
        closing.now().await;
        match outcome {
            AttemptOutcome::Stopped => return Ok(()),
            AttemptOutcome::Failed(reason) => return Err(reason),
            AttemptOutcome::NegotiationFailed if session.opened => return Err(NETWORK_LOST),
            // Every path failed: a relay-only attempt would meet the same paths, so the outcome is
            // said now rather than after the time-out.
            AttemptOutcome::PathsExhausted => {
                return Err(if has_relay { RELAY_FAILED } else { NO_RELAY });
            }
            AttemptOutcome::NegotiationFailed => {}
        }
    }
    Err(RELAY_FAILED)
}

#[derive(Debug, PartialEq, Eq)]
enum AttemptOutcome {
    Stopped,
    NegotiationFailed,
    /// Every candidate pair failed before a path opened: nothing is left to try.
    PathsExhausted,
    Failed(&'static str),
}

async fn supervise_attempt(
    stop: Shared<Notified<'_>>,
    open_timeout: Duration,
    ready: oneshot::Receiver<()>,
    attempt: impl std::future::Future<Output = anyhow::Result<AttemptOutcome>>,
) -> AttemptOutcome {
    let started = (Instant::now(), awake::now());
    tokio::select! {
        biased;
        _ = stop => AttemptOutcome::Stopped,
        // A successful handshake disables this arm for the rest of the attempt.
        Err(_) = timeout(open_timeout, ready) => AttemptOutcome::NegotiationFailed,
        // Asleep for long: what was set up has not waited for this Mac, so the attempt makes way for a new one.
        () = slept_away(started, awake::now) => AttemptOutcome::NegotiationFailed,
        result = attempt => result.unwrap_or(AttemptOutcome::NegotiationFailed),
    }
}

/// Completes once this Mac has slept for `SLEPT_AWAY` since `started`: the clock that counts sleep has gone on
/// further than `Instant`, which stands still in sleep.
async fn slept_away(started: (Instant, Duration), clock: impl Fn() -> Duration) {
    let mut every = interval(Duration::from_secs(1));
    loop {
        every.tick().await;
        if awake::slept(clock().saturating_sub(started.1), started.0.elapsed()) >= SLEPT_AWAY {
            return;
        }
    }
}

#[cfg(target_os = "macos")]
use crate::video_view::push_annex_b_frame as push_video_frame;

#[cfg(not(target_os = "macos"))]
fn push_video_frame(_stream_id: &str, _annex_b: &[u8], _pts_us: i64) -> bool {
    true
}

#[cfg(target_os = "macos")]
use crate::video_view::push_screen_picture;

#[cfg(not(target_os = "macos"))]
fn push_screen_picture(_stream_id: &str, _pixels: &[u32], _width: usize, _height: usize) -> bool {
    true
}

/// What the host is told of the screen stream, as it is sent.
fn screen_message(say: ScreenSay) -> ControlMessage {
    match say {
        ScreenSay::Ack { seq } => ControlMessage::ScreenAck { seq },
        ScreenSay::Resend { first, last } => ControlMessage::ScreenResend { first, last },
        ScreenSay::Restart => ControlMessage::ScreenRestart,
    }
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
    // The host sends lost frames of the screen stream again when it is asked.
    repairs: Arc<AtomicBool>,
    timeline: Arc<Timeline>,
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
    let mut screen = ScreenSide::new(Instant::now());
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
            .chain(screen.next())
            .min();
        let events = match read_or_deadline(read.as_mut(), deadline).await {
            Some(Ok((packet, _))) => {
                read.set(track.read_rtp());
                timeline.reach(Step::Video);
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
        // The view shows nothing of what it was given: it is not there, or it started anew.
        let mut view_lost = false;
        for event in events {
            match event {
                VideoEvent::Frame { timestamp, annex_b } => {
                    // The jitter buffer may release a batch. After a missed
                    // delivery, none of its remaining frames are safe to feed.
                    if render && !missed {
                        missed = !push_video_frame(&stream_id, &annex_b, clock.pts_us(timestamp));
                        view_lost = missed;
                        if !missed {
                            screen.video_shown();
                        }
                        check_at.get_or_insert(now + Duration::from_millis(80));
                    }
                    receiver.recycle_frame(annex_b);
                }
                // The stream goes on whatever the view does: its picture is kept here.
                VideoEvent::Screen(frame) if render => screen.frame(frame),
                VideoEvent::Screen(_) => {}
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
                view_lost = state == Playback::Missing;
                missed =
                    view_lost || visible || now.duration_since(since) >= Duration::from_secs(1);
                check_at = Some(now + Duration::from_millis(80));
            }
        }
        let turn = match render {
            true => screen.turn(
                view_lost,
                repairs.load(Ordering::Relaxed),
                now,
                |pixels, width, height| push_screen_picture(&stream_id, pixels, width, height),
            ),
            false => ScreenTurn::default(),
        };
        if turn.gave {
            if !visible {
                let _ = peer_tx.send(PeerEvent::VideoReady(true));
            }
            visible = true;
            check_at.get_or_insert(now + Duration::from_millis(80));
        }
        if missed {
            // Video has to go on from a keyframe, whatever the view shows meanwhile.
            request |= receiver.decoder_lost(now);
            if !turn.gave {
                if visible {
                    let _ = peer_tx.send(PeerEvent::VideoReady(false));
                }
                visible = false;
                decoding_since = None;
                check_at = None;
            }
        }
        if request || turn.keyframe {
            let Some(pc) = pc.upgrade() else { return };
            let _ = send_pli(&pc, sender_ssrc, media_ssrc).await;
        }
        for say in turn.say {
            let _ = peer_tx.send(PeerEvent::Screen(screen_message(say)));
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
    /// The local candidates of the attempt are all gathered.
    Gathered,
    /// What the host is told of the screen stream: what arrived of it, and what is missing.
    Screen(ControlMessage),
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

/// How long a candidate that has just arrived keeps the attempt from being given up on.
const REMOTE_QUIET: Duration = Duration::from_secs(1);
/// How often the candidate pairs are looked at while no path is open yet.
const PROBE_EVERY: Duration = Duration::from_millis(200);

/// Closes a peer connection when it is let go of, wherever the connect ends. One that is only dropped
/// keeps its sockets and its tasks.
#[derive(Default)]
struct Closing(Option<Arc<RTCPeerConnection>>);

impl Closing {
    /// Closes it and waits for that, but not for long: a slow close goes on by itself. True when it was
    /// closed in time.
    async fn now(mut self) -> bool {
        match self.start() {
            Some(close) => matches!(timeout(Duration::from_secs(2), close).await, Ok(Ok(()))),
            None => true,
        }
    }

    fn start(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let pc = self.0.take()?;
        Some(runtime().spawn(close_for_good(pc)))
    }
}

/// Closes a peer connection, its channels first. A send that waits for room on a dead path never gets it,
/// so its channel never closes: after a second the transport is taken away, which ends the association and
/// wakes that send. The close is given two seconds more after that, and then let go.
async fn close_for_good(pc: Arc<RTCPeerConnection>) {
    let mut close = std::pin::pin!(pc.close());
    if timeout(Duration::from_secs(1), close.as_mut())
        .await
        .is_err()
    {
        let _ = pc.dtls_transport().stop().await;
        let _ = timeout(Duration::from_secs(2), close).await;
    }
}

impl Drop for Closing {
    fn drop(&mut self) {
        self.start();
    }
}

/// The base address of each local candidate of an attempt, by the stats id that its candidate pairs name it with.
type LocalBases = Arc<Mutex<HashMap<String, IpAddr>>>;

/// One attempt's peer connection, made while the challenge is on its way: its channels, its handlers and
/// its local offer. Nothing of it reaches the host before the offer does, which is after the challenge.
struct Prepared {
    pc: Arc<RTCPeerConnection>,
    closing: Closing,
    policy: RTCIceTransportPolicy,
    ctrl_dc: Arc<RTCDataChannel>,
    screen_dc: Option<Arc<RTCDataChannel>>,
    input: InputWriter,
    repairs: Arc<AtomicBool>,
    peer_rx: mpsc::UnboundedReceiver<PeerEvent>,
    sig_out_rx: mpsc::UnboundedReceiver<String>,
    handshake: Vec<u8>,
    offer_sdp: String,
    wait_for_desktop: bool,
    local_bases: LocalBases,
    _clipboard: Option<openuu_core::clipboard::Running>,
}

/// Builds the peer connection of one attempt, its channels and handlers, and its local offer. The offer
/// is set without the handshake; the copy that is sent carries it (contract C1).
#[allow(clippy::too_many_arguments)]
async fn prepare_peer(
    stream_id: &str,
    host_id: &str,
    config: &ClientConnectConfig,
    viewport: &ViewportSpec,
    ice_servers: Vec<RTCIceServer>,
    policy: RTCIceTransportPolicy,
    timeline: &Arc<Timeline>,
    clipboard_switch: watch::Receiver<bool>,
) -> anyhow::Result<Prepared> {
    let api = controller_api()?;
    let pc = Arc::new(
        api.new_peer_connection(RTCConfiguration {
            ice_servers,
            ice_transport_policy: policy,
            ..Default::default()
        })
        .await?,
    );
    let closing = Closing(Some(Arc::clone(&pc)));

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
    // What the host hears of the lossless screen stream this Mac shows. Unordered, so that one of
    // these held up on the way holds up neither the next nor the keys.
    let screen_dc = match cfg!(target_os = "macos") {
        true => {
            let unordered = RTCDataChannelInit {
                ordered: Some(false),
                ..Default::default()
            };
            Some(pc.create_data_channel("screen", Some(unordered)).await?)
        }
        false => None,
    };
    let repairs = Arc::new(AtomicBool::new(false));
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

    let (sig_out_tx, sig_out_rx) = mpsc::unbounded_channel::<String>();
    let ice_host = host_id.to_string();
    let ice_dev = config.device_id.clone();
    let local_bases = LocalBases::default();
    let bases = Arc::clone(&local_bases);
    pc.on_ice_candidate(Box::new(move |cand| {
        if let Some(c) = &cand
            && let Some(base) = candidate_base(c.typ, &c.address, &c.related_address)
        {
            bases.lock().unwrap().insert(c.stats_id.clone(), base);
        }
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
    let (peer_tx, peer_rx) = mpsc::unbounded_channel();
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
    let tx = peer_tx.clone();
    pc.on_ice_gathering_state_change(Box::new(move |state| {
        if matches!(state, RTCIceGathererState::Complete) {
            let _ = tx.send(PeerEvent::Gathered);
        }
        Box::pin(async {})
    }));

    let stream_video = stream_id.to_string();
    let pc_for_tracks = Arc::downgrade(&pc);
    let tx = peer_tx.clone();
    let repairs_for_tracks = Arc::clone(&repairs);
    let timeline_for_tracks = Arc::clone(timeline);
    pc.on_track(Box::new(move |track, receiver, _| {
        let sid = stream_video.clone();
        let pc = pc_for_tracks.clone();
        let tx = tx.clone();
        let repairs = Arc::clone(&repairs_for_tracks);
        let timeline = Arc::clone(&timeline_for_tracks);
        // WebRTC announces the next track only after this callback finishes, so reading here would
        // let sound and picture block each other.
        tokio::spawn(async move {
            if track.kind() == RTPCodecType::Video {
                crate::video_receiver::read_sender_reports(receiver);
                run_video_pipeline(track, sid, pc, &tx, repairs, timeline).await;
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
                clipboard_switch,
                move |event| {
                    let _ = tx.send(PeerEvent::Clipboard(event));
                },
            ))
        }
        _ => None,
    };

    let handshake = serde_json::to_vec(&ControlMessage::Handshake {
        device_id: config.device_id.clone(),
        platform: crate::account_client::current_platform(),
        viewport: viewport.clone(),
    })?;
    let offer = pc.create_offer(None).await?;
    let offer_sdp = offer.sdp.clone();
    pc.set_local_description(offer).await?;
    Ok(Prepared {
        pc,
        closing,
        policy,
        ctrl_dc,
        screen_dc,
        input,
        repairs,
        peer_rx,
        sig_out_rx,
        handshake,
        offer_sdp,
        // Window-only hosts need an app selection before they can send video.
        wait_for_desktop: cfg!(target_os = "macos")
            && config.target_platform == Some(openuu_core::protocol::DevicePlatform::MacOs),
        local_bases,
        _clipboard,
    })
}

/// What the host hears of the screen stream goes beside the keys once the host reads that channel, and
/// among the keys before that.
async fn send_screen(
    ctrl_dc: &RTCDataChannel,
    screen_dc: Option<&Arc<RTCDataChannel>>,
    repairs: &AtomicBool,
    message: ControlMessage,
) -> anyhow::Result<()> {
    let beside = screen_dc.filter(|channel| {
        repairs.load(Ordering::Relaxed) && channel.ready_state() == RTCDataChannelState::Open
    });
    let bytes = serde_json::to_vec(&message)?;
    // A failed send means the channel is closing, which its own event reports.
    let _ = match beside {
        Some(channel) => channel.send(&bytes.into()).await,
        None => ctrl_dc.send(&bytes.into()).await,
    };
    Ok(())
}

/// The states of the candidate pairs of a connection, as its stats report them.
async fn pair_states(pc: &RTCPeerConnection) -> Vec<CandidatePairState> {
    let stats = pc.get_stats().await;
    stats
        .reports
        .values()
        .filter_map(|report| match report {
            StatsReportType::CandidatePair(pair) => Some(pair.state),
            _ => None,
        })
        .collect()
}

/// Runs a prepared attempt once its offer has gone out: applies the answer, the candidates and the
/// picture, and says when the attempt is over.
async fn run_attempt(
    prepared: Prepared,
    ws: &mut SignalSocket,
    offers: &Offers,
    outbound_rx: &mut mpsc::UnboundedReceiver<OutboundPacket>,
    session: &mut ControllerSession<'_>,
    ready_tx: oneshot::Sender<()>,
    timeline: &Timeline,
) -> anyhow::Result<AttemptOutcome> {
    let Prepared {
        pc,
        policy,
        ctrl_dc,
        screen_dc,
        input,
        repairs,
        mut peer_rx,
        mut sig_out_rx,
        handshake,
        wait_for_desktop,
        local_bases,
        ..
    } = prepared;
    let offered = Instant::now();
    let mut ready_tx = Some(ready_tx);
    let mut answered = false;
    // Candidates that come before the answer is applied wait here; they are added once it is.
    let mut early_candidates: Vec<RTCIceCandidateInit> = Vec::new();
    let mut early_screen: Vec<ControlMessage> = Vec::new();
    let mut gathered = false;
    let mut last_remote: Option<Instant> = None;
    let mut answered_after = Duration::MAX;
    let mut shown = false;
    let mut picture_ready = !wait_for_desktop;
    let mut recover_by: Option<Instant> = None;
    let mut signaling = true;
    let mut stats_tick = interval(Duration::from_secs(1));
    let mut probe = interval(PROBE_EVERY);
    loop {
        tokio::select! {
            _ = async { tokio::time::sleep_until(recover_by.unwrap().into()).await }, if recover_by.is_some() => {
                return Ok(AttemptOutcome::Failed(NETWORK_LOST));
            }
            Some(event) = peer_rx.recv() => match event {
                PeerEvent::Gathered => gathered = true,
                PeerEvent::Ice(state) => {
                    if matches!(state, RTCIceConnectionState::Connected | RTCIceConnectionState::Completed) {
                        timeline.reach(Step::Ice);
                    }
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
                    session.connection_opens();
                    ctrl_dc.send(&handshake.clone().into()).await?;
                    // This Mac shows the lossless screen stream and asks again for what is lost of
                    // it. Other controllers take video only.
                    if cfg!(target_os = "macos") {
                        let codec = ControlMessage::ScreenCodec {
                            version: openuu_screen::EXCHANGE,
                        };
                        ctrl_dc.send(&serde_json::to_vec(&codec)?.into()).await?;
                    }
                    session.opened = true;
                    timeline.reach(Step::Control);
                    // Transport negotiation succeeded. Display readiness has a
                    // separate deadline and must never trigger a relay switch.
                    let _ = ready.send(());
                    for message in early_screen.drain(..) {
                        send_screen(&ctrl_dc, screen_dc.as_ref(), &repairs, message).await?;
                    }
                    session.video_ready(picture_ready, Instant::now());
                    if shown {
                        timeline.log(path_of(session.relayed), "shown");
                    }
                }
                PeerEvent::VideoReady(ready) => {
                    if ready {
                        timeline.reach(Step::Shown);
                        shown = true;
                        if session.opened {
                            timeline.log(path_of(session.relayed), "shown");
                        }
                    }
                    if wait_for_desktop {
                        picture_ready = ready;
                        if session.opened { session.video_ready(ready, Instant::now()); }
                    }
                }
                PeerEvent::Control(ControlMessage::ScreenCodec { version }) if session.opened => {
                    session.hear(own_addresses());
                    // The host sends lost frames of the screen stream again when it is asked.
                    repairs.store(version >= openuu_screen::EXCHANGE, Ordering::Relaxed);
                }
                PeerEvent::Control(ctrl) if session.opened => {
                    session.hear(own_addresses());
                    if let Some(outcome) = session.control(ctrl) {
                        return Ok(outcome);
                    }
                }
                PeerEvent::Control(_) => {}
                PeerEvent::Clipboard(event) => session.clipboard(event),
                // The picture can come before the control channel opens: what the host hears of it waits.
                PeerEvent::Screen(message) if !session.opened => early_screen.push(message),
                PeerEvent::Screen(message) => {
                    send_screen(&ctrl_dc, screen_dc.as_ref(), &repairs, message).await?;
                }
            },
            Some(pkt) = outbound_rx.recv(), if session.opened => {
                session.note_stall(input.stalled(), Instant::now());
                if !session.lets_out(&pkt) { continue; }
                match pkt {
                    OutboundPacket::Control(c) => input.control(c),
                    OutboundPacket::Pointer(p) => input.pointer(p),
                    #[cfg(any(target_os = "macos", test))]
                    OutboundPacket::Unlock(unlock) => {
                        input.control(session.unlock(unlock));
                    }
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
                let now = (Instant::now(), awake::now());
                let stats = pc.get_stats().await;
                let in_use = base_in_use(&stats, &local_bases);
                if session.way_gone(in_use, &own_addresses(), input.stalled(), now.0, now.1) {
                    return Ok(AttemptOutcome::Failed(NETWORK_LOST));
                }
                for report in stats.reports.values() {
                    if let StatsReportType::CandidatePair(cp) = report
                        && cp.nominated
                    {
                        let rtt_ms = (cp.current_round_trip_time * 1000.0).round() as u32;
                        let mut relayed = policy == RTCIceTransportPolicy::Relay;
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
            // Before a path opens, the pairs tell whether any is still left to try. When all of them have
            // failed, and the candidates of the Mac have stopped coming, the attempt is over at once.
            _ = probe.tick(), if !session.opened && gathered && answered => {
                let states = pair_states(&pc).await;
                let quiet = !last_remote.is_some_and(|at| at.elapsed() < REMOTE_QUIET);
                if all_paths_failed(&states) && quiet {
                    return Ok(AttemptOutcome::PathsExhausted);
                }
            }
            inbound = ws.next(), if signaling => match controller_signal(inbound) {
                Err(reason) if signal_ends_session(reason, session.opened) => {
                    return Ok(AttemptOutcome::Failed(reason));
                }
                // Stop reading a socket that is gone; other complaints are passing.
                Err(reason) => signaling = reason != NETWORK_LOST,
                // After a connect to another host was given up, its answer can still come here.
                Ok(Some(SignalMessage::Answer { host_id, sdp, answer_sig_b64, .. }))
                    if host_id == offers.host_id =>
                {
                    let signed = match answer_sig_b64.map(|sig| offers.since(&sdp, &sig)) {
                        Some(Some(0)) => true,
                        // The attempt before this one was given up, and its answer comes now.
                        Some(Some(_)) => continue,
                        Some(None) => return Ok(AttemptOutcome::Failed(HOST_IDENTITY_FAILED)),
                        // An older host signs nothing.
                        None => false,
                    };
                    answered_after = offered.elapsed();
                    // Said only of the answer that is in use: a second one is refused here.
                    pc.set_remote_description(RTCSessionDescription::answer(sdp)?).await?;
                    session.answer_signed = signed;
                    answered = true;
                    timeline.reach(Step::Answer);
                    for candidate in early_candidates.drain(..) {
                        let _ = pc.add_ice_candidate(candidate).await;
                    }
                }
                Ok(Some(SignalMessage::IceCandidate { candidate, sdp_mid, sdp_mline_index, .. })) => {
                    last_remote = Some(Instant::now());
                    let init = RTCIceCandidateInit {
                        candidate,
                        sdp_mid,
                        sdp_mline_index,
                        username_fragment: None,
                    };
                    if answered {
                        let _ = pc.add_ice_candidate(init).await;
                    } else {
                        early_candidates.push(init);
                    }
                }
                _ => {}
            }
        }
    }
}

/// Sends the offer of a prepared attempt, with the handshake it carries (C1), then runs the attempt.
async fn send_and_run(
    prepared: Prepared,
    ws: &mut SignalSocket,
    offers: &mut Offers,
    outbound_rx: &mut mpsc::UnboundedReceiver<OutboundPacket>,
    session: &mut ControllerSession<'_>,
    ready_tx: oneshot::Sender<()>,
    timeline: &Timeline,
) -> anyhow::Result<AttemptOutcome> {
    let sdp = carrying_handshake(&prepared.offer_sdp, &prepared.handshake);
    offers.sent.push(sdp.clone());
    let offer = SignalMessage::Offer {
        host_id: offers.host_id.clone(),
        device_id: offers.device_id.clone(),
        sdp,
    };
    if let Err(reason) = send_signal(ws, offer).await {
        return Ok(AttemptOutcome::Failed(reason));
    }
    run_attempt(
        prepared,
        ws,
        offers,
        outbound_rx,
        session,
        ready_tx,
        timeline,
    )
    .await
}

/// Whether every candidate pair has failed, and there is at least one. Then no candidate left can carry
/// the session, so the attempt is over.
fn all_paths_failed(states: &[CandidatePairState]) -> bool {
    !states.is_empty()
        && states
            .iter()
            .all(|state| *state == CandidatePairState::Failed)
}

/// The address of this Mac that a local candidate is reached at: a host candidate is its own, a server- or
/// peer-reflexive one comes from the address it was made from, and a relayed one has none.
fn candidate_base(
    typ: RTCIceCandidateType,
    address: &str,
    related_address: &str,
) -> Option<IpAddr> {
    let base = match typ {
        RTCIceCandidateType::Host => address,
        RTCIceCandidateType::Srflx | RTCIceCandidateType::Prflx => related_address,
        _ => return None,
    };
    base.parse().ok()
}

/// The address of this Mac that the nominated pair of `stats` leaves from, when that is known.
fn base_in_use(stats: &StatsReport, bases: &LocalBases) -> Option<IpAddr> {
    let bases = bases.lock().unwrap();
    stats.reports.values().find_map(|report| match report {
        StatsReportType::CandidatePair(pair) if pair.nominated => {
            bases.get(&pair.local_candidate_id).copied()
        }
        _ => None,
    })
}

/// The addresses that another computer may reach this Mac at.
fn own_addresses() -> HashSet<IpAddr> {
    let interfaces = webrtc::util::ifaces::ifaces().unwrap_or_default();
    let addresses = interfaces.iter().filter_map(|i| Some(i.addr?.ip()));
    addresses
        .filter(|ip| match ip {
            IpAddr::V4(ip) => !ip.is_loopback() && !ip.is_link_local(),
            IpAddr::V6(ip) => !ip.is_loopback() && !ip.is_unicast_link_local(),
        })
        .collect()
}

/// How a path is named in the log.
fn path_of(relayed: bool) -> &'static str {
    if relayed { "relay" } else { "direct" }
}

pub fn block_on_future<F: std::future::Future>(fut: F) -> F::Output {
    runtime().block_on(fut)
}

#[cfg(test)]
mod tests {
    use webrtc::ice::candidate::CandidatePairState::{Failed, InProgress, Succeeded, Waiting};

    #[test]
    fn a_refused_kept_answer_says_what_the_answer_would_have_said() {
        assert_eq!(
            socket_failure(OpenError::Refused(403), true, true),
            HOST_ABSENT
        );
        assert_eq!(
            socket_failure(OpenError::Refused(401), true, true),
            "服务密钥无效，请返回设备页检查服务器设置"
        );
        assert_eq!(
            socket_failure(OpenError::Refused(403), true, false),
            AUTH_FAILED
        );
        assert_eq!(
            socket_failure(OpenError::Refused(403), false, true),
            AUTH_FAILED
        );
        assert_eq!(
            socket_failure(OpenError::Unreachable, true, true),
            SERVICE_UNREACHABLE
        );
    }

    #[test]
    fn a_kept_answer_says_offline_as_the_answer_would_have() {
        let offline = signal_error("host_offline");
        assert_eq!(kept_refusal(offline, true), HOST_ABSENT);
        assert_eq!(kept_refusal(offline, false), offline);
        assert_eq!(kept_refusal(NETWORK_LOST, true), NETWORK_LOST);
    }

    #[test]
    fn an_attempt_is_over_once_every_path_has_failed_and_not_before() {
        assert!(!all_paths_failed(&[]));
        assert!(!all_paths_failed(&[Failed, InProgress]));
        assert!(!all_paths_failed(&[Failed, Waiting]));
        assert!(!all_paths_failed(&[Succeeded, Failed]));
        assert!(all_paths_failed(&[Failed, Failed]));
    }

    use openuu_screen::{OFFER_AGAIN, RESEND_EVERY, SCREEN_ACK_EVERY, later};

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

    const SCREEN: (usize, usize) = (96, 64);

    /// A picture that differs from the one before in a few rows.
    fn screen_picture(step: u32) -> Vec<u8> {
        let (width, height) = SCREEN;
        (0..width * height)
            .flat_map(|at| {
                let row = (at / width) as u32;
                let shade = if row / 8 <= step % 8 {
                    step * 37 + row
                } else {
                    0
                };
                [shade as u8, (shade >> 3) as u8, (shade >> 5) as u8, 0xFF]
            })
            .collect()
    }

    fn screen_frame(encoder: &mut openuu_screen::Encoder, step: u32) -> Vec<u8> {
        let frame = encoder
            .encode(&screen_picture(step), SCREEN.0 * 4, usize::MAX)
            .expect("each picture differs from the last");
        assert!(frame.complete);
        frame.data.to_vec()
    }

    /// One turn in which the view takes what it is given: what the host is told, whether a
    /// keyframe is asked for, and the picture given.
    fn screen_turn(
        side: &mut ScreenSide,
        view_lost: bool,
        repairs: bool,
        now: Instant,
    ) -> (Vec<ControlMessage>, bool, Option<Vec<u32>>) {
        let mut given = None;
        let turn = side.turn(view_lost, repairs, now, |pixels, width, height| {
            assert_eq!((width, height), SCREEN);
            given = Some(pixels.to_vec());
            true
        });
        assert_eq!(turn.gave, given.is_some());
        let say = turn.say.into_iter().map(screen_message).collect();
        (say, turn.keyframe, given)
    }

    fn screen_words(step: u32) -> Vec<u32> {
        screen_picture(step)
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| u32::from_le_bytes(*pixel) | 0xFF00_0000)
            .collect()
    }

    #[test]
    fn controller_asks_again_for_a_lost_screen_frame_and_shows_the_picture_it_completes() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut encoder = openuu_screen::Encoder::new(SCREEN.0, SCREEN.1);
        let frames: Vec<Vec<u8>> = (1..=4)
            .map(|step| screen_frame(&mut encoder, step))
            .collect();
        let seq = |frame: usize| openuu_screen::seq_of(&frames[frame]).unwrap();
        let mut side = ScreenSide::new(start);

        side.frame(frames[0].clone());
        let (say, keyframe, given) = screen_turn(&mut side, false, true, at(30));
        assert_eq!(say, [ControlMessage::ScreenAck { seq: seq(0) }]);
        assert_eq!((keyframe, given), (false, Some(screen_words(1))));

        // The second frame is lost. The third shows that, and cannot be applied without it.
        side.frame(frames[2].clone());
        let lost = ControlMessage::ScreenResend {
            first: seq(1),
            last: seq(1),
        };
        let (say, keyframe, given) = screen_turn(&mut side, false, true, at(60));
        assert_eq!((say, keyframe, given), (vec![lost.clone()], false, None));
        // Not asked for with every packet that arrives meanwhile.
        assert_eq!(screen_turn(&mut side, false, true, at(100)).0, []);
        assert_eq!(side.next(), Some(at(60) + RESEND_EVERY));
        assert_eq!(screen_turn(&mut side, false, true, at(310)).0, [lost]);

        // Sent again, it lets the third through as well.
        side.frame(frames[1].clone());
        let (say, keyframe, given) = screen_turn(&mut side, false, true, at(340));
        assert_eq!(say, [ControlMessage::ScreenAck { seq: seq(2) }]);
        assert_eq!((keyframe, given), (false, Some(screen_words(3))));
        assert_eq!(side.next(), None);

        // The stream goes on from there.
        side.frame(frames[3].clone());
        let (say, _, given) = screen_turn(&mut side, false, true, at(400));
        assert_eq!(say, [ControlMessage::ScreenAck { seq: seq(3) }]);
        assert_eq!(given, Some(screen_words(4)));

        // A view that lost the picture is given the same one again, and only then.
        assert_eq!(screen_turn(&mut side, false, true, at(430)).2, None);
        let again = screen_turn(&mut side, true, true, at(460));
        assert_eq!(again, (vec![], false, Some(screen_words(4))));
    }

    #[test]
    fn controller_asks_an_older_host_for_a_keyframe_when_screen_frames_are_lost() {
        let start = Instant::now();
        let mut encoder = openuu_screen::Encoder::new(SCREEN.0, SCREEN.1);
        let frames: Vec<Vec<u8>> = (1..=3)
            .map(|step| screen_frame(&mut encoder, step))
            .collect();
        let mut side = ScreenSide::new(start);
        side.frame(frames[0].clone());
        side.frame(frames[2].clone());
        let (say, keyframe, _) = screen_turn(&mut side, false, false, start + SCREEN_ACK_EVERY);
        let seq = openuu_screen::seq_of(&frames[0]).unwrap();
        assert_eq!(say, [ControlMessage::ScreenAck { seq }]);
        assert!(keyframe);
    }

    #[test]
    fn controller_asks_for_a_new_screen_stream_when_this_one_cannot_be_read() {
        let start = Instant::now();
        let mut encoder = openuu_screen::Encoder::new(SCREEN.0, SCREEN.1);
        let first = screen_frame(&mut encoder, 1);
        let mut broken = screen_frame(&mut encoder, 2);
        broken.extend_from_slice(&[0xFF; 9]);
        let mut side = ScreenSide::new(start);
        side.frame(first);
        // The host hears what arrived at most every so often.
        let (say, _, given) = screen_turn(&mut side, false, true, start);
        assert_eq!(say, []);
        assert!(given.is_some());
        assert_eq!(side.next(), Some(start + SCREEN_ACK_EVERY));
        side.frame(broken);
        // A view that lost its picture is given nothing of a stream that may be half applied.
        let (say, keyframe, given) = screen_turn(&mut side, true, true, start);
        assert_eq!(say, [ControlMessage::ScreenRestart]);
        assert_eq!((keyframe, given), (false, None));

        // The stream that starts over is shown.
        encoder.reset();
        side.frame(screen_frame(&mut encoder, 3));
        let (say, _, given) = screen_turn(&mut side, false, true, start + SCREEN_ACK_EVERY);
        assert!(
            matches!(say[..], [ControlMessage::ScreenAck { .. }]),
            "{say:?}"
        );
        assert_eq!(given, Some(screen_words(3)));
    }

    #[test]
    fn controller_offers_a_view_that_was_not_there_the_screen_picture_again() {
        let start = Instant::now();
        let mut encoder = openuu_screen::Encoder::new(SCREEN.0, SCREEN.1);
        let mut side = ScreenSide::new(start);
        side.frame(screen_frame(&mut encoder, 1));
        let offered = std::cell::Cell::new(0);
        let mut turn = |now, takes: bool| {
            side.turn(false, true, now, |_, _, _| {
                offered.set(offered.get() + 1);
                takes
            })
            .gave
        };
        let first = start + SCREEN_ACK_EVERY;
        assert!(!turn(first, false));
        // Not with every packet that arrives, and by itself when nothing does.
        assert!(!turn(first + Duration::from_millis(1), true));
        assert_eq!(offered.get(), 1);
        assert_eq!(side.next(), Some(first + OFFER_AGAIN));
        let mut turn = |now, takes: bool| side.turn(false, true, now, |_, _, _| takes).gave;
        assert!(turn(first + OFFER_AGAIN, true));
        assert_eq!(side.next(), None);
    }

    /// A host that makes a new encoder, as it does for a screen of another size or a lock screen,
    /// numbers the new stream from a number of its own, which can be behind the old ones.
    #[test]
    fn controller_shows_a_new_screen_stream_whose_numbers_are_behind_the_old_ones() {
        let start = Instant::now();
        let mut encoder = openuu_screen::Encoder::new(SCREEN.0, SCREEN.1);
        let mut side = ScreenSide::new(start);
        side.frame(screen_frame(&mut encoder, 1));
        assert!(screen_turn(&mut side, false, true, start).2.is_some());
        // The page changes and goes as video first.
        side.video_shown();
        // Until a new stream is found that numbers itself behind the one before.
        let (mut fresh, frame) = loop {
            let mut fresh = openuu_screen::Encoder::new(SCREEN.0, SCREEN.1);
            let frame = screen_frame(&mut fresh, 2);
            let seq = openuu_screen::seq_of(&frame).unwrap();
            if !later(seq, encoder.seq()) {
                break (fresh, frame);
            }
        };
        side.frame(frame);
        let (_, _, given) = screen_turn(&mut side, false, true, start + SCREEN_ACK_EVERY);
        assert_eq!(given, Some(screen_words(2)));
        // The frames after it are shown as they come.
        side.frame(screen_frame(&mut fresh, 3));
        let (_, _, given) = screen_turn(&mut side, false, true, start + 2 * SCREEN_ACK_EVERY);
        assert_eq!(given, Some(screen_words(3)));
    }

    /// Video takes over for a while and the picture comes back to the one the host already sent:
    /// the host only says so with a heartbeat, and the view has to get the picture again.
    #[test]
    fn controller_shows_the_screen_picture_again_after_video_when_it_returns() {
        let start = Instant::now();
        let mut encoder = openuu_screen::Encoder::new(SCREEN.0, SCREEN.1);
        let mut side = ScreenSide::new(start);
        side.frame(screen_frame(&mut encoder, 1));
        assert!(screen_turn(&mut side, false, true, start).2.is_some());
        // The page changes, and the host sends video instead of lossless frames.
        side.video_shown();
        // The change is undone: the host has the picture it sent before again.
        let beat = encoder.heartbeat().expect("a stream runs").data.to_vec();
        side.frame(beat);
        let (_, _, given) = screen_turn(&mut side, false, true, start + SCREEN_ACK_EVERY);
        assert_eq!(given, Some(screen_words(1)));
    }

    #[test]
    fn controller_does_not_put_a_screen_picture_sent_again_over_newer_video() {
        let start = Instant::now();
        let mut encoder = openuu_screen::Encoder::new(SCREEN.0, SCREEN.1);
        let frames: Vec<Vec<u8>> = (1..=4)
            .map(|step| screen_frame(&mut encoder, step))
            .collect();
        let mut side = ScreenSide::new(start);
        side.frame(frames[0].clone());
        assert!(screen_turn(&mut side, false, true, start).2.is_some());
        // The second frame is lost, the third comes, and then the page goes as video.
        side.frame(frames[2].clone());
        side.video_shown();
        side.frame(frames[1].clone());
        assert_eq!(screen_turn(&mut side, false, true, start).2, None);
        // Nor is a view that lost its picture given that one: video is what it showed.
        assert_eq!(screen_turn(&mut side, true, true, start).2, None);
        // What the host sent after the video is the page as it is now.
        side.frame(frames[3].clone());
        assert_eq!(
            screen_turn(&mut side, false, true, start).2,
            Some(screen_words(4))
        );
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
            json!({"phase":"locked", "path":"relay", "rttMs":56, "fps":30, "bitrateKbps":4500, "takesUnlock":false})
        );
        session.control(ControlMessage::SessionLocked {
            locked: false,
            controllable: false,
        });
        assert_eq!(snapshot()["phase"], "connected");
    }

    #[test]
    fn controller_shows_the_way_as_it_sees_it_itself() {
        let stop = Notify::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let slot = Arc::new(Mutex::new(String::new()));
        let mut session = ControllerSession::new(&stop, tx, slot.clone(), Arc::default());
        let snapshot = || serde_json::from_str::<serde_json::Value>(&slot.lock().unwrap()).unwrap();
        session.opened = true;
        session.update_path(true, 56);
        // The Mac does not know the round trip, and may name a path that is no longer used.
        session.control(ControlMessage::PathReport {
            relayed: false,
            rtt_ms: 0,
            fps: 29.9,
            bitrate_kbps: 4500,
        });
        assert_eq!(
            snapshot(),
            json!({"phase":"connected", "path":"relay", "rttMs":56, "fps":30, "bitrateKbps":4500, "takesUnlock":false})
        );
    }

    #[test]
    fn controller_types_the_password_only_on_a_lock_screen_that_takes_it_now() {
        let stop = Notify::new();
        let (events, _events_rx) = mpsc::unbounded_channel();
        let mut session = ControllerSession::new(&stop, events, Arc::default(), Arc::default());
        let locked = |session: &mut ControllerSession, locked, controllable| {
            session.control(ControlMessage::SessionLocked {
                locked,
                controllable,
            });
        };
        let mut password = {
            let mut answers = Vec::new();
            move || {
                let (typed, answer) = oneshot::channel();
                answers.push(answer);
                OutboundPacket::Unlock(Unlock {
                    secret: "pw".into(),
                    typed,
                })
            }
        };
        session.opened = true;
        session.video_ready(true, Instant::now());
        assert!(!session.lets_out(&password()), "typed on the desktop");
        locked(&mut session, true, true);
        assert!(
            !session.lets_out(&password()),
            "typed on a Mac that does not know the message"
        );
        session.control(ControlMessage::TakesUnlock);
        assert!(
            !session.lets_out(&password()),
            "typed for a Mac that signed nothing"
        );
        session.answer_signed = true;
        session.control(ControlMessage::TakesUnlock);
        assert!(session.lets_out(&password()));
        // It would wait on the way until that Mac is perhaps unlocked.
        session.stalled = true;
        assert!(!session.lets_out(&password()), "typed into a stall");
        session.stalled = false;
        session.reconnecting = true;
        assert!(!session.lets_out(&password()), "typed into an outage");
        session.reconnecting = false;
        assert!(session.lets_out(&password()));
        locked(&mut session, true, false);
        assert!(
            !session.lets_out(&password()),
            "typed on a lock screen that takes nothing"
        );
        locked(&mut session, false, false);
        assert!(!session.lets_out(&password()), "typed on the desktop");
    }

    /// A session with a Mac that shows its lock screen and takes the password there.
    fn at_the_lock_screen(stop: &Notify) -> ControllerSession<'_> {
        let mut session = ControllerSession::new(
            stop,
            mpsc::unbounded_channel().0,
            Arc::default(),
            Arc::default(),
        );
        session.opened = true;
        session.answer_signed = true;
        session.video_ready(true, Instant::now());
        session.control(ControlMessage::SessionLocked {
            locked: true,
            controllable: true,
        });
        session.control(ControlMessage::TakesUnlock);
        session
    }

    fn password() -> (Unlock, oneshot::Receiver<bool>) {
        let (typed, answer) = oneshot::channel();
        let secret = "pw".into();
        (Unlock { secret, typed }, answer)
    }

    #[test]
    fn what_the_mac_did_with_the_password_is_heard_from_the_mac() {
        let stop = Notify::new();
        let mut session = at_the_lock_screen(&stop);
        for entered in [true, false] {
            let (unlock, mut answer) = password();
            session.unlock(unlock);
            // On its way, and not typed yet.
            assert_eq!(answer.try_recv(), Err(oneshot::error::TryRecvError::Empty));
            // The answer does not say whose it is, so there is one at a time.
            assert!(!session.lets_out(&OutboundPacket::Unlock(password().0)));
            session.control(ControlMessage::UnlockTried { entered });
            assert_eq!(answer.try_recv(), Ok(entered));
            assert!(session.lets_out(&OutboundPacket::Unlock(password().0)));
        }
    }

    #[test]
    fn the_screen_is_told_when_the_person_sends_off_a_password_of_their_own() {
        let key = |key_code| {
            OutboundPacket::Control(ControlMessage::KeyEvent {
                key_code,
                modifiers: 0,
                action: KeyAction::Down,
                text: None,
            })
        };
        let stop = Notify::new();
        let (events, mut events_rx) = mpsc::unbounded_channel();
        let mut session = at_the_lock_screen(&stop);
        session.event_tx = events;
        let text = OutboundPacket::Control(ControlMessage::TextCommit { text: "a".into() });
        session.unlock(password().0);
        for (typed, return_key) in [(key(0x00), RETURN_KEYS[0]), (text, RETURN_KEYS[1])] {
            // Return alone may only be meant to hurry the Mac.
            for packet in [key(return_key), typed] {
                assert!(session.lets_out(&packet));
                session.report();
                assert_eq!(last_state(&mut events_rx).get("unlockByHand"), None);
            }
            assert!(session.lets_out(&key(return_key)));
            assert_eq!(last_state(&mut events_rx)["unlockByHand"], json!(true));
            // The next saved password starts anew.
            session.unlock(password().0);
            assert_eq!(last_state(&mut events_rx).get("unlockByHand"), None);
        }
        // On the desktop they are keys like any others.
        session.control(ControlMessage::SessionLocked {
            locked: false,
            controllable: false,
        });
        for key_code in [0x00, RETURN_KEYS[0]] {
            assert!(session.lets_out(&key(key_code)));
        }
        session.report();
        assert_eq!(last_state(&mut events_rx).get("unlockByHand"), None);
    }

    #[test]
    fn a_password_whose_answer_was_lost_with_the_connection_counts_as_typed() {
        let stop = Notify::new();
        let mut session = at_the_lock_screen(&stop);
        let (unlock, mut answer) = password();
        session.unlock(unlock);
        session.connection_opens();
        assert_eq!(answer.try_recv(), Ok(true));
        assert!(!session.takes_unlock);

        let mut session = at_the_lock_screen(&stop);
        let (unlock, mut answer) = password();
        session.unlock(unlock);
        drop(session);
        assert_eq!(answer.try_recv(), Ok(true));
    }

    #[test]
    fn the_password_goes_over_as_one_unlock_message_and_never_shows() {
        let secret = "密码".repeat(80);
        let (typed, _) = oneshot::channel();
        let unlock = Unlock {
            secret: secret.clone(),
            typed,
        };
        assert!(!format!("{:?}", OutboundPacket::Unlock(unlock)).contains('密'));

        let (typed, _) = oneshot::channel();
        let stop = Notify::new();
        let message = at_the_lock_screen(&stop).unlock(Unlock {
            secret: secret.clone(),
            typed,
        });
        assert_eq!(
            message,
            ControlMessage::Unlock {
                password: Password(secret)
            }
        );
        assert!(!format!("{message:?}").contains('密'));
    }

    #[tokio::test]
    async fn a_password_longer_than_one_message_is_not_sent() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sender = ControllerSender {
            tx,
            gate: Arc::new(AtomicU8::new(EVERYTHING)),
        };
        let longer = "a".repeat(MAX_TEXT_COMMIT_BYTES + 1);
        assert_eq!(
            timeout(Duration::from_secs(1), sender.unlock(longer)).await,
            Ok(false)
        );
        assert!(rx.try_recv().is_err(), "queued");
    }

    #[tokio::test]
    async fn nobody_taking_the_password_is_said_to_the_one_who_waits() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let gate = Arc::new(AtomicU8::new(EVERYTHING));
        let sender = ControllerSender { tx, gate };
        let (typed, _) = tokio::join!(sender.unlock("pw".into()), async { drop(rx.recv().await) });
        assert!(!typed);
    }

    #[test]
    fn an_unlock_whose_caller_has_gone_is_not_typed() {
        let stop = Notify::new();
        let (unlock, answer) = password();
        drop(answer);
        assert!(
            !at_the_lock_screen(&stop).lets_out(&OutboundPacket::Unlock(unlock)),
            "typed for a caller that is gone"
        );
    }

    /// The payload of the last state the screen was given.
    fn last_state(events: &mut mpsc::UnboundedReceiver<String>) -> serde_json::Value {
        let mut last = None;
        while let Ok(event) = events.try_recv() {
            last = Some(event);
        }
        let event: serde_json::Value = serde_json::from_str(&last.expect("a state")).unwrap();
        serde_json::from_str(event["data"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn the_screen_is_told_whether_the_mac_takes_the_password() {
        let stop = Notify::new();
        let (events, mut events_rx) = mpsc::unbounded_channel();
        let mut session = ControllerSession::new(&stop, events, Arc::default(), Arc::default());
        session.opened = true;
        session.report();
        assert_eq!(last_state(&mut events_rx)["takesUnlock"], json!(false));
        session.answer_signed = true;
        session.control(ControlMessage::TakesUnlock);
        assert_eq!(last_state(&mut events_rx)["takesUnlock"], json!(true));
    }

    #[test]
    fn an_answer_is_the_hosts_for_the_offer_that_it_signed_it_for() {
        use openuu_core::auth::HostIdentity;

        let host = HostIdentity::generate();
        let offers = Offers {
            host: host.pinned(),
            host_id: "mac".into(),
            device_id: "ipad".into(),
            sent: vec!["direct".into(), "relay".into()],
        };
        let signed = |host: &HostIdentity, offer| {
            STANDARD.encode(host.sign_answer("mac", "ipad", offer, "answer"))
        };
        assert_eq!(offers.since("answer", &signed(&host, "relay")), Some(0));
        // The answer to the attempt before comes late. It is the host's, and is not for this one.
        assert_eq!(offers.since("answer", &signed(&host, "direct")), Some(1));
        assert_eq!(offers.since("changed", &signed(&host, "relay")), None);
        assert_eq!(offers.since("answer", &signed(&host, "another")), None);
        let other = HostIdentity::generate();
        assert_eq!(offers.since("answer", &signed(&other, "relay")), None);
        assert_eq!(offers.since("answer", "not base64!"), None);
    }

    #[test]
    fn controller_gives_up_a_way_that_will_not_come_back() {
        let stop = Notify::new();
        let (events, _events_rx) = mpsc::unbounded_channel();
        let mut session = ControllerSession::new(&stop, events, Arc::default(), Arc::default());
        let of = |addresses: &[&str]| -> HashSet<IpAddr> {
            addresses.iter().map(|a| a.parse().unwrap()).collect()
        };
        let home = of(&["192.168.1.5"]);
        let phone = of(&["172.20.10.2"]);
        let both = of(&["192.168.1.5", "172.20.10.2"]);
        session.hear(home.clone());
        let (heard, clock) = (session.heard, session.heard_awake);
        // This Mac has the addresses `here`, `awake` seconds after the other one was heard, and slept
        // `asleep` seconds more.
        let mut gone = |here: &HashSet<IpAddr>, awake: u64, asleep: u64| {
            let past = Duration::from_secs(awake);
            let by_clock = past + Duration::from_secs(asleep);
            session.way_gone(None, here, false, heard + past, clock + by_clock)
        };
        assert!(!gone(&home, 0, 0));
        // Silence alone says nothing: ICE waits for the network to come back.
        assert!(!gone(&home, 20, 0));
        // Nor does a new network beside the one in use.
        assert!(!gone(&both, 20, 0));
        // Another network in its place.
        assert!(!gone(&phone, 1, 0));
        assert!(gone(&phone, 2, 0));
        // No network: the old one may be back in a moment.
        assert!(!gone(&of(&[]), 4, 0));
        assert!(gone(&of(&[]), 5, 0));
        // Asleep for longer than the other Mac waits: nothing else tells once this one is awake.
        assert!(!gone(&home, 0, 20));
        assert!(gone(&home, 0, 30));
    }

    #[test]
    fn controller_gives_up_a_channel_that_brings_nothing_over_while_the_mac_is_heard() {
        let stop = Notify::new();
        let (events, _events_rx) = mpsc::unbounded_channel();
        let mut session = ControllerSession::new(&stop, events, Arc::default(), Arc::default());
        let (start, clock) = (session.heard, session.heard_awake);
        // The Mac is heard every second. Nothing sent to it is answered in the seconds listed.
        let mut over = |unanswered: &dyn Fn(u64) -> bool, silent: &dyn Fn(u64) -> bool| {
            for second in 0..40 {
                let now = start + Duration::from_secs(second);
                if !silent(second) {
                    session.heard = now;
                }
                if session.way_gone(None, &HashSet::new(), unanswered(second), now, clock) {
                    return Some(second);
                }
            }
            None
        };
        assert_eq!(over(&|_| false, &|_| false), None);
        assert_eq!(over(&|second| second >= 5, &|_| false), Some(15));
        // It gets through now and then: slow, but alive.
        assert_eq!(over(&|second| second % 9 != 0, &|_| false), None);
        // An outage: it has as long as at first once the Mac is heard again.
        let outage = |second| (5..20).contains(&second);
        assert_eq!(over(&|second| second >= 5, &outage), Some(30));
    }

    /// The second, within a minute, at which a session gives up its way: this Mac was heard with `heard`
    /// addresses, and then was silent while the addresses were `here`.
    fn gives_up_at(
        in_use: Option<IpAddr>,
        heard: &HashSet<IpAddr>,
        here: &HashSet<IpAddr>,
    ) -> Option<u64> {
        let stop = Notify::new();
        let (events, _events_rx) = mpsc::unbounded_channel();
        let mut session = ControllerSession::new(&stop, events, Arc::default(), Arc::default());
        session.hear(heard.clone());
        let (start, clock) = (session.heard, session.heard_awake);
        (0..=60).find(|&second| {
            let past = Duration::from_secs(second);
            session.way_gone(in_use, here, false, start + past, clock + past)
        })
    }

    #[test]
    fn a_way_gone_is_judged_by_the_address_in_use() {
        let of = |addresses: &[&str]| -> HashSet<IpAddr> {
            addresses.iter().map(|a| a.parse().unwrap()).collect()
        };
        let home: IpAddr = "192.168.1.5".parse().unwrap();
        let (home_only, phone) = (of(&["192.168.1.5"]), of(&["172.20.10.2"]));
        let both = of(&["192.168.1.5", "172.20.10.2"]);
        // The address in use is still there: another one going, or one coming, changes nothing.
        assert_eq!(gives_up_at(Some(home), &both, &home_only), None);
        assert_eq!(
            gives_up_at(Some(home), &both, &of(&["192.168.1.5", "10.0.0.9"])),
            None
        );
        // The address in use goes: after 5 s of silence the way is given up, and not after 4 s.
        assert_eq!(gives_up_at(Some(home), &both, &phone), Some(5));
        // Another network comes in its place: 2 s are enough.
        assert_eq!(gives_up_at(Some(home), &home_only, &phone), Some(2));
        // No address in use is known, as for a relayed pair: any address going is a network gone.
        assert_eq!(gives_up_at(None, &both, &home_only), Some(5));
        assert_eq!(gives_up_at(None, &both, &phone), Some(5));
        // An address in use that this Mac was not heard with cannot be told apart from the others: as before, any going counts.
        let unheard: IpAddr = "10.9.9.9".parse().unwrap();
        assert_eq!(gives_up_at(Some(unheard), &both, &home_only), Some(5));
    }

    #[test]
    fn a_candidate_is_reached_from_the_address_it_was_made_from() {
        let ip = |address: &str| Some(address.parse::<IpAddr>().unwrap());
        assert_eq!(
            candidate_base(RTCIceCandidateType::Host, "192.168.1.5", ""),
            ip("192.168.1.5")
        );
        assert_eq!(
            candidate_base(RTCIceCandidateType::Srflx, "203.0.113.7", "192.168.1.5"),
            ip("192.168.1.5")
        );
        assert_eq!(
            candidate_base(RTCIceCandidateType::Prflx, "203.0.113.7", "172.20.10.2"),
            ip("172.20.10.2")
        );
        // A relayed candidate is reached through the relay, from no address of this Mac.
        assert_eq!(
            candidate_base(RTCIceCandidateType::Relay, "198.51.100.1", "192.168.1.5"),
            None
        );
        assert_eq!(
            candidate_base(RTCIceCandidateType::Host, "not an address", ""),
            None
        );
    }

    /// The clock that counts sleep is 40 s on while `Instant` has barely moved: this Mac slept.
    #[tokio::test]
    async fn an_attempt_that_slept_for_the_span_is_given_up() {
        let started = (Instant::now(), Duration::ZERO);
        let slept = || Duration::from_secs(40);
        assert!(
            timeout(Duration::from_secs(1), slept_away(started, slept))
                .await
                .is_ok()
        );
        // Asleep for less than the span: the attempt goes on.
        let slept = || Duration::from_secs(20);
        assert!(
            timeout(Duration::from_millis(1500), slept_away(started, slept))
                .await
                .is_err()
        );
    }

    fn connect_config(signal_url: &str) -> ClientConnectConfig {
        ClientConnectConfig {
            signal_url: signal_url.into(),
            host_pubkey_b64: STANDARD.encode([7; 32]),
            device_id: "here".into(),
            data_dir: None,
            target_platform: None,
            device_cert_json: None,
            known_revocation_seq: None,
            resume: false,
        }
    }

    fn viewport() -> ViewportSpec {
        serde_json::from_value(json!({
            "width": 1280, "height": 720, "scale": 1.0, "orientation": "landscape", "virtual_display": false
        }))
        .unwrap()
    }

    /// A service that admits a connect and then says nothing.
    async fn silent_service() -> std::net::SocketAddr {
        use axum::{Json, Router, extract::ws::WebSocketUpgrade, routing::get};
        let ice = get(|| async { Json(json!({"stun": [], "turn": []})) });
        let ws = get(|ws: WebSocketUpgrade| async {
            ws.on_upgrade(
                |mut socket| async move { while let Some(Ok(_)) = socket.recv().await {} },
            )
        });
        let app = Router::new().route("/v1/ice-config", ice).route("/ws", ws);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        address
    }

    #[tokio::test]
    async fn a_stopped_connect_ends_at_once_also_after_a_kept_socket_that_was_dead() {
        let dir = std::env::temp_dir().join(format!("ou-stop-{}", rand::random::<u64>()));
        let service = format!("http://{}", silent_service().await);
        let key = uuid::Uuid::new_v4().simple().to_string();
        let mut profile = ServiceSettings::new(&service, &key).unwrap();
        let mut config = connect_config(&profile.signal_url);
        config.data_dir = Some(dir.to_string_lossy().into_owned());
        profile.hosts.push(openuu_core::service::PairedHost {
            host_id: "host".into(),
            host_name: "Mac".into(),
            host_pubkey_b64: config.host_pubkey_b64.clone(),
            fingerprint: String::new(),
            signal_url: profile.signal_url.clone(),
            device_id: config.device_id.clone(),
        });
        let profile = ServiceSettings::update(&dir, |_| Ok(profile)).unwrap();
        warm_socket::keep(&profile);
        tokio::time::sleep(Duration::from_millis(500)).await;

        let stop = Notify::new();
        let (events, _events_rx) = mpsc::unbounded_channel();
        let (_outbound, mut outbound_rx) = mpsc::unbounded_channel();
        let mut session = ControllerSession::new(&stop, events, Arc::default(), Arc::default());
        let (viewport, timeline) = (viewport(), Timeline::starting(Instant::now()));
        let mut kept_key = None;
        let connecting = connect(
            "host",
            "stream",
            &config,
            &viewport,
            &mut outbound_rx,
            &mut session,
            &timeline,
            &mut kept_key,
        );
        // By then the kept socket was given up, and the connect waits for an answer on its own one.
        let stopping = async {
            tokio::time::sleep(WARM_ANSWER + Duration::from_millis(700)).await;
            stop.notify_one();
            Instant::now()
        };
        let (result, stopped) = tokio::join!(connecting, stopping);
        assert_eq!(result, Ok(()));
        assert!(
            stopped.elapsed() < Duration::from_secs(1),
            "{:?}",
            stopped.elapsed()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn an_attempt_that_is_given_up_closes_its_peer_connection() {
        let prepared = prepare_peer(
            "stream",
            "host",
            &connect_config(""),
            &viewport(),
            Vec::new(),
            RTCIceTransportPolicy::All,
            &Timeline::starting(Instant::now()),
            watch::channel(false).1,
        )
        .await
        .unwrap();
        let pc = Arc::clone(&prepared.pc);
        drop(prepared);
        timeout(Duration::from_secs(5), async {
            while pc.connection_state() != RTCPeerConnectionState::Closed {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("it is still open");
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

    /// A send that waits for room on a dead path keeps its channel from closing. The close of the peer
    /// connection still ends: the transport is taken away after a second, and that send is let go.
    #[test]
    fn a_close_ends_while_a_send_waits_for_room_on_a_dead_path() {
        block_on_future(async {
            let api = APIBuilder::new().build();
            let a = Arc::new(
                api.new_peer_connection(RTCConfiguration::default())
                    .await
                    .unwrap(),
            );
            let b = Arc::new(
                api.new_peer_connection(RTCConfiguration::default())
                    .await
                    .unwrap(),
            );
            let dc = a.create_data_channel("bulk", None).await.unwrap();
            let mut gather = a.gathering_complete_promise().await;
            let offer = a.create_offer(None).await.unwrap();
            a.set_local_description(offer).await.unwrap();
            timeout(Duration::from_secs(10), gather.recv())
                .await
                .unwrap();
            b.set_remote_description(a.local_description().await.unwrap())
                .await
                .unwrap();
            let answer = b.create_answer(None).await.unwrap();
            let mut gather = b.gathering_complete_promise().await;
            b.set_local_description(answer).await.unwrap();
            timeout(Duration::from_secs(10), gather.recv())
                .await
                .unwrap();
            a.set_remote_description(b.local_description().await.unwrap())
                .await
                .unwrap();
            timeout(Duration::from_secs(15), async {
                while dc.ready_state() != RTCDataChannelState::Open {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();

            // The path of b goes dead: nothing it gets is answered, so what a sends stays queued.
            b.sctp().transport().ice_transport().stop().await.unwrap();
            let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let sending = {
                let (dc, sent) = (Arc::clone(&dc), Arc::clone(&sent));
                tokio::spawn(async move {
                    let message = bytes::Bytes::from(vec![7u8; 16 * 1024]);
                    while dc.send(&message).await.is_ok() {
                        sent.fetch_add(1, Ordering::SeqCst);
                    }
                })
            };
            // Parked once nothing more is queued for half a second.
            let (mut seen, mut still) = (0, 0);
            while still < 5 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let now = sent.load(Ordering::SeqCst);
                if now == seen {
                    still += 1;
                } else {
                    seen = now;
                    still = 0;
                }
            }
            assert!(seen > 0, "nothing was queued before the path went dead");

            let closed = Closing(Some(Arc::clone(&a))).now().await;
            assert!(
                closed,
                "the close of a waits for a send that never gets room"
            );
            timeout(Duration::from_secs(5), sending)
                .await
                .unwrap()
                .unwrap();
        });
    }
}
