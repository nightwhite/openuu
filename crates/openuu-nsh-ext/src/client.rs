use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::bail;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::{SinkExt as _, StreamExt as _};
use openuu_core::auth::{MasterIdentity, PinnedHost, device_auth_transcript};
use openuu_core::protocol::{ControlMessage, PointerMessage, SignalMessage, ViewportSpec};
use rand::RngCore as _;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::runtime::Runtime;
use tokio::sync::{Notify, mpsc};
use tokio::time::{interval, timeout};
use tokio_tungstenite::tungstenite::Message;
use webrtc::api::APIBuilder;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::MediaEngine;
use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::ice_transport::ice_connection_state::RTCIceConnectionState;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::configuration::RTCConfiguration;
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
    let (ws, _) = tokio_tungstenite::connect_async(signal_url)
        .await
        .map_err(|e| format!("failed to connect signaling server: {e}"))?;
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
                        reason,
                        host_id: approved_hid,
                        ..
                    } => {
                        if !approved {
                            return Err(reason.unwrap_or_else(|| "配对被拒绝".into()));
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
                    SignalMessage::Error { message, .. } => {
                        return Err(message);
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
struct IceConfigPayload {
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
        .build()?;
    let mut req = client.get(url);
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
    pub device_cert_json: Option<String>,
    #[serde(default)]
    pub known_revocation_seq: Option<u64>,
}

#[derive(Debug)]
pub enum OutboundPacket {
    Control(ControlMessage),
    Pointer(PointerMessage),
}

pub struct LiveSessionHandle {
    pub stop_notify: Arc<Notify>,
    pub outbound_tx: mpsc::UnboundedSender<OutboundPacket>,
}

pub fn spawn_controller_session(
    host_id: String,
    stream_id: String,
    config: ClientConnectConfig,
    viewport: ViewportSpec,
    event_tx: mpsc::UnboundedSender<String>,
    state_slot: Arc<Mutex<String>>,
) -> LiveSessionHandle {
    let stop_notify = Arc::new(Notify::new());
    let (outbound_tx, outbound_rx) = mpsc::unbounded_channel();
    let stop_clone = Arc::clone(&stop_notify);

    runtime().spawn(async move {
        if let Err(err) = run_controller_task(
            host_id,
            stream_id,
            config,
            viewport,
            outbound_rx,
            event_tx.clone(),
            state_slot.clone(),
            stop_clone,
        )
        .await
        {
            let failed = json!({
                "phase": "failed",
                "path": "direct",
                "rttMs": 0,
                "fps": 0,
                "bitrateKbps": 0,
                "reason": err.to_string(),
            })
            .to_string();
            *state_slot.lock().unwrap() = failed.clone();
            let _ = event_tx.send(json!({ "event": "state", "data": failed }).to_string());
        }
    });

    LiveSessionHandle {
        stop_notify,
        outbound_tx,
    }
}

fn emit_state(
    state_slot: &Arc<Mutex<String>>,
    event_tx: &mpsc::UnboundedSender<String>,
    payload: serde_json::Value,
) {
    let raw = payload.to_string();
    *state_slot.lock().unwrap() = raw.clone();
    let _ = event_tx.send(json!({ "event": "state", "data": raw }).to_string());
}

#[allow(clippy::too_many_arguments)]
async fn run_controller_task(
    host_id: String,
    stream_id: String,
    config: ClientConnectConfig,
    viewport: ViewportSpec,
    mut outbound_rx: mpsc::UnboundedReceiver<OutboundPacket>,
    event_tx: mpsc::UnboundedSender<String>,
    state_slot: Arc<Mutex<String>>,
    stop_notify: Arc<Notify>,
) -> anyhow::Result<()> {
    let pk_raw = STANDARD.decode(&config.host_pubkey_b64)?;
    let pk_arr: [u8; 32] = pk_raw
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid pinned host_pubkey_b64"))?;
    let pinned_host = PinnedHost::from_pubkey(pk_arr);

    let data_dir = config
        .data_dir
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(crate::host_ipc::default_data_dir);
    let identity = load_or_create_controller_identity(&data_dir).map_err(|e| anyhow::anyhow!(e))?;

    let bearer_token = if config.device_cert_json.is_some() {
        let acct = crate::account_client::AccountClient::new(data_dir.clone());
        let tok = acct
            .device_session_token(&config.signal_url, &config.device_id)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        Some(tok)
    } else {
        None
    };

    let ice_bundle = fetch_ice_bundle(
        &config.signal_url,
        &host_id,
        &config.device_id,
        bearer_token.as_deref(),
    )
    .await?;

    let request = crate::account_client::windows_capable_ws_request(&config.signal_url)?;
    let (ws, _) = tokio_tungstenite::connect_async(request).await?;
    let (mut ws_sink, mut ws_stream) = ws.split();

    if let Some(ref tok) = bearer_token {
        let auth = SignalMessage::AuthSession {
            session_token: tok.clone(),
            device_id: config.device_id.clone(),
            actor: openuu_core::protocol::DeviceActor::Controller,
            last_revocation_seq: config.known_revocation_seq.unwrap_or(0),
        };
        ws_sink
            .send(Message::Text(serde_json::to_string(&auth)?.into()))
            .await?;
    }

    let hello = SignalMessage::ConnectHello {
        host_id: host_id.clone(),
        device_id: config.device_id.clone(),
        device_cert_json: config.device_cert_json.clone(),
        known_revocation_seq: config.known_revocation_seq,
    };
    ws_sink
        .send(Message::Text(serde_json::to_string(&hello)?.into()))
        .await?;

    // Wait for ConnectChallenge and respond with signed device challenge.
    loop {
        tokio::select! {
            _ = stop_notify.notified() => return Ok(()),
            msg = ws_stream.next() => {
                let Some(Ok(Message::Text(txt))) = msg else {
                    bail!("signaling closed during authentication");
                };
                if let Ok(sig) = serde_json::from_str::<SignalMessage>(&txt) {
                    match sig {
                        SignalMessage::ConnectChallenge { nonce_b64, host_pubkey_b64, host_sig_b64, .. } => {
                            let nonce_raw = STANDARD.decode(&nonce_b64)?;
                            let nonce: [u8; 32] = nonce_raw.try_into().map_err(|_| anyhow::anyhow!("invalid challenge nonce"))?;
                            let presented_pk: [u8; 32] = STANDARD.decode(&host_pubkey_b64)?
                                .try_into()
                                .map_err(|_| anyhow::anyhow!("invalid presented host pubkey"))?;
                            let host_sig = STANDARD.decode(&host_sig_b64)?;
                            pinned_host.verify_host_handshake(&presented_pk, &nonce, &config.device_id, &host_sig)?;

                            let transcript = device_auth_transcript(&config.device_id, &nonce);
                            let dev_sig = identity.sign(&transcript);
                            let resp = SignalMessage::ConnectResponse {
                                host_id: host_id.clone(),
                                device_id: config.device_id.clone(),
                                nonce_b64,
                                device_sig_b64: STANDARD.encode(dev_sig),
                            };
                            ws_sink.send(Message::Text(serde_json::to_string(&resp)?.into())).await?;
                            break;
                        }
                        SignalMessage::Error { code, message, .. } => bail!("{code}: {message}"),
                        _ => {}
                    }
                }
            }
        }
    }

    // Direct-first ICE attempt, escalating once to Relay if direct fails and TURN is configured.
    let mut use_relay = false;
    loop {
        let servers = if use_relay {
            ice_bundle.relay_servers.clone()
        } else {
            ice_bundle.all_servers.clone()
        };
        let policy = if use_relay {
            RTCIceTransportPolicy::Relay
        } else {
            RTCIceTransportPolicy::All
        };

        emit_state(
            &state_slot,
            &event_tx,
            json!({
                "phase": if use_relay { "switching_relay" } else { "probing_direct" },
                "path": if use_relay { "relay" } else { "direct" },
                "rttMs": 0,
                "fps": 0,
                "bitrateKbps": 0,
            }),
        );

        let result = run_peer_attempt(
            &host_id,
            &stream_id,
            &config.device_id,
            &viewport,
            servers,
            policy,
            &mut ws_sink,
            &mut ws_stream,
            &mut outbound_rx,
            &event_tx,
            &state_slot,
            &stop_notify,
        )
        .await?;

        match result {
            AttemptOutcome::Stopped => return Ok(()),
            AttemptOutcome::DirectFailed => {
                if !use_relay && !ice_bundle.relay_servers.is_empty() {
                    use_relay = true;
                    continue;
                }
                bail!("未配置中继服务器，且当前网络无法直连");
            }
        }
    }
}

enum AttemptOutcome {
    Stopped,
    DirectFailed,
}

#[cfg(target_os = "macos")]
fn push_video_frame(stream_id: &str, annex_b: &[u8], pts_us: i64) {
    crate::video_view::push_annex_b_frame(stream_id, annex_b, pts_us);
}

#[cfg(not(target_os = "macos"))]
fn push_video_frame(_stream_id: &str, _annex_b: &[u8], _pts_us: i64) {}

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
) {
    use crate::jbuf::{JitterConfig, RtpIn};
    use crate::video_receiver::{RtpClock, VideoEvent, VideoReceiver, send_pli};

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
    loop {
        let deadline = receiver.next_deadline(Instant::now());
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

        for event in events {
            match event {
                VideoEvent::Frame { timestamp, annex_b } => {
                    push_video_frame(&stream_id, &annex_b, clock.pts_us(timestamp));
                    receiver.recycle_frame(annex_b);
                }
                VideoEvent::RequestKeyframe => {
                    let Some(pc) = pc.upgrade() else { return };
                    let _ = send_pli(&pc, sender_ssrc, media_ssrc).await;
                }
            }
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

#[allow(clippy::too_many_arguments)]
async fn run_peer_attempt<S, R>(
    host_id: &str,
    stream_id: &str,
    device_id: &str,
    viewport: &ViewportSpec,
    ice_servers: Vec<RTCIceServer>,
    ice_policy: RTCIceTransportPolicy,
    ws_sink: &mut S,
    ws_stream: &mut R,
    outbound_rx: &mut mpsc::UnboundedReceiver<OutboundPacket>,
    event_tx: &mpsc::UnboundedSender<String>,
    state_slot: &Arc<Mutex<String>>,
    stop_notify: &Arc<Notify>,
) -> anyhow::Result<AttemptOutcome>
where
    S: futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
    R: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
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

    let registry = register_default_interceptors(Registry::new(), &mut engine)?;
    let api = APIBuilder::new()
        .with_media_engine(engine)
        .with_interceptor_registry(registry)
        .build();
    let pc = Arc::new(
        api.new_peer_connection(RTCConfiguration {
            ice_servers,
            ice_transport_policy: ice_policy,
            ..Default::default()
        })
        .await?,
    );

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

    let (ice_fail_tx, mut ice_fail_rx) = mpsc::unbounded_channel::<bool>();
    let ice_fail_state = ice_fail_tx.clone();
    pc.on_ice_connection_state_change(Box::new(move |state| {
        let tx = ice_fail_state.clone();
        Box::pin(async move {
            match state {
                RTCIceConnectionState::Connected | RTCIceConnectionState::Completed => {
                    let _ = tx.send(true);
                }
                RTCIceConnectionState::Failed | RTCIceConnectionState::Disconnected => {
                    let _ = tx.send(false);
                }
                _ => {}
            }
        })
    }));

    let stream_video = stream_id.to_string();
    let pc_for_tracks = Arc::downgrade(&pc);
    pc.on_track(Box::new(move |track, _, _| {
        let sid = stream_video.clone();
        let pc = pc_for_tracks.clone();
        Box::pin(async move {
            if track.kind() == RTPCodecType::Video {
                run_video_pipeline(track, sid, pc).await;
            } else if track.kind() == RTPCodecType::Audio {
                let mut opus = OpusPacket;
                let player = AudioPlayerGuard::create();
                while let Ok((pkt, _)) = track.read_rtp().await {
                    if let Ok(raw_opus) = opus.depacketize(&pkt.payload) {
                        player.feed_opus(&raw_opus);
                    }
                }
            }
        })
    }));

    let (dc_open_tx, mut dc_open_rx) = mpsc::unbounded_channel::<()>();
    let ctrl_dc_for_open = Arc::clone(&ctrl_dc);
    let dev_hs = device_id.to_string();
    let vp_hs = viewport.clone();
    ctrl_dc.on_open(Box::new(move || {
        let dc = Arc::clone(&ctrl_dc_for_open);
        let d = dev_hs.clone();
        let vp = vp_hs.clone();
        let open_tx = dc_open_tx.clone();
        Box::pin(async move {
            let hs = ControlMessage::Handshake {
                device_id: d,
                platform: crate::account_client::current_platform(),
                viewport: vp,
            };
            if let Ok(bytes) = serde_json::to_vec(&hs) {
                let _ = dc.send(&bytes.into()).await;
            }
            let _ = open_tx.send(());
        })
    }));

    let ev_tx_msg = event_tx.clone();
    let st_slot_msg = Arc::clone(state_slot);
    ctrl_dc.on_message(Box::new(move |msg| {
        let ev_tx = ev_tx_msg.clone();
        let st_slot = Arc::clone(&st_slot_msg);
        Box::pin(async move {
            if let Ok(ctrl) = ControlMessage::decode_checked(&msg.data) {
                match ctrl {
                    ControlMessage::WindowList { windows, error } => {
                        // The "windows" payload stays a bare JSON array; a
                        // failure rides on a separate event so the UI can show
                        // the reason instead of an empty list that reads as
                        // "no windows". The list event must come first: the UI
                        // clears a previous failure whenever a list is
                        // accepted, and this error then re-arms it.
                        if let Ok(s) = serde_json::to_string(&windows) {
                            let _ = ev_tx.send(json!({ "event": "windows", "data": s }).to_string());
                        }
                        if let Some(message) = error {
                            let _ = ev_tx
                                .send(json!({ "event": "windows_error", "data": message }).to_string());
                        }
                    }
                    app_message @ (ControlMessage::AppList { .. } | ControlMessage::AppLaunchResult { .. }) => {
                        if let Ok(data) = serde_json::to_string(&app_message) {
                            let _ = ev_tx.send(json!({ "event": "app_control", "data": data }).to_string());
                        }
                    }
                    ControlMessage::SessionLocked { locked } => {
                        let phase = if locked { "locked" } else { "connected" };
                        let _ = ev_tx.send(json!({ "event": "locked", "data": locked }).to_string());
                        emit_state(&st_slot, &ev_tx, json!({
                            "phase": phase,
                            "path": if ice_policy == RTCIceTransportPolicy::Relay { "relay" } else { "direct" },
                            "rttMs": 0,
                            "fps": 0,
                            "bitrateKbps": 0,
                        }));
                    }
                    ControlMessage::PathReport { relayed, rtt_ms, fps, bitrate_kbps } => {
                        emit_state(&st_slot, &ev_tx, json!({
                            "phase": "connected",
                            "path": if relayed { "relay" } else { "direct" },
                            "rttMs": rtt_ms,
                            "fps": fps.round() as u32,
                            "bitrateKbps": bitrate_kbps,
                        }));
                    }
                    ControlMessage::ClipboardText { text } => {
                        let _ = ev_tx.send(json!({ "event": "clipboard", "data": text }).to_string());
                    }
                    _ => {}
                }
            }
        })
    }));

    let offer = pc.create_offer(None).await?;
    let offer_sdp = offer.sdp.clone();
    pc.set_local_description(offer).await?;
    ws_sink
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::Offer {
                host_id: host_id.to_string(),
                device_id: device_id.to_string(),
                sdp: offer_sdp,
            })?
            .into(),
        ))
        .await?;

    let mut dc_open = false;
    let mut connected_once = false;
    let probe_deadline = tokio::time::sleep(Duration::from_secs(9));
    tokio::pin!(probe_deadline);
    let mut stats_tick = interval(Duration::from_secs(1));

    loop {
        tokio::select! {
            _ = stop_notify.notified() => {
                let _ = pc.close().await;
                return Ok(AttemptOutcome::Stopped);
            }
            _ = &mut probe_deadline, if !connected_once && ice_policy == RTCIceTransportPolicy::All => {
                let _ = pc.close().await;
                return Ok(AttemptOutcome::DirectFailed);
            }
            Some(is_up) = ice_fail_rx.recv() => {
                if is_up {
                    connected_once = true;
                } else if !connected_once && ice_policy == RTCIceTransportPolicy::All {
                    let _ = pc.close().await;
                    return Ok(AttemptOutcome::DirectFailed);
                }
            }
            Some(_) = dc_open_rx.recv() => {
                dc_open = true;
                connected_once = true;
            }
            Some(pkt) = outbound_rx.recv(), if dc_open => {
                match pkt {
                    OutboundPacket::Control(c) => {
                        if let Ok(bytes) = serde_json::to_vec(&c) {
                            let _ = ctrl_dc.send(&bytes.into()).await;
                        }
                    }
                    OutboundPacket::Pointer(p) => {
                        if let Ok(bytes) = serde_json::to_vec(&p) {
                            let _ = ptr_dc.send(&bytes.into()).await;
                        }
                    }
                }
            }
            Some(out_sig) = sig_out_rx.recv() => {
                ws_sink.send(Message::Text(out_sig.into())).await?;
            }
            _ = stats_tick.tick(), if connected_once => {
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
                        emit_state(
                            state_slot,
                            event_tx,
                            json!({
                                "phase": "connected",
                                "path": if relayed { "relay" } else { "direct" },
                                "rttMs": rtt_ms,
                                "fps": 0,
                                "bitrateKbps": 0,
                            }),
                        );
                        break;
                    }
                }
            }
            inbound = ws_stream.next() => {
                let Some(Ok(Message::Text(txt))) = inbound else { break };
                if let Ok(sig) = serde_json::from_str::<SignalMessage>(&txt) {
                    match sig {
                        SignalMessage::Answer { sdp, .. } => {
                            pc.set_remote_description(RTCSessionDescription::answer(sdp)?).await?;
                        }
                        SignalMessage::IceCandidate { candidate, sdp_mid, sdp_mline_index, .. } => {
                            let _ = pc.add_ice_candidate(RTCIceCandidateInit {
                                candidate,
                                sdp_mid,
                                sdp_mline_index,
                                username_fragment: None,
                            }).await;
                        }
                        SignalMessage::TakeoverNotice { .. } => {
                            let _ = pc.close().await;
                            bail!("另一个已配对设备已接管控制权");
                        }
                        SignalMessage::Error { code, message, .. } => {
                            let _ = pc.close().await;
                            bail!("{code}: {message}");
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    let _ = pc.close().await;
    Ok(AttemptOutcome::Stopped)
}

pub fn block_on_future<F: std::future::Future>(fut: F) -> F::Output {
    runtime().block_on(fut)
}

#[cfg(test)]
mod tests {
    use super::*;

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
