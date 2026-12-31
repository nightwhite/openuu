use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::bail;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use futures_util::{SinkExt as _, StreamExt as _};
use openuu_core::account::{DeviceCertificate, RevocationEvent};
use openuu_core::auth::{
    DeviceSubkeyVerifyingKey, HostIdentity, SignedChallenge, sign_in_nonce, verify_device_challenge,
};
use openuu_core::ledger::TrustedDeviceRecord;
use openuu_core::protocol::{
    AppSummary, ControlMessage, DeviceActor, EndReason, PointerMessage, SignalMessage,
    WINDOWS_PLATFORM_CAPABILITY_HEADER, WindowSummary, is_valid_app_id,
};
use openuu_core::service::{SERVICE_KEY_HEADER, ServiceSettings, private_host_id};
use openuu_core::session::RECONNECT_GRACE_MS;
use rand::{Rng as _, RngCore as _};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::time::{interval, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use webrtc::api::APIBuilder;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::MediaEngine;
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::policy::ice_transport_policy::RTCIceTransportPolicy;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtcp::payload_feedbacks::full_intra_request::FullIntraRequest;
use webrtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use webrtc::rtp::codecs::h264::H264Payloader;
use webrtc::rtp::codecs::opus::OpusPayloader;
use webrtc::rtp::extension::HeaderExtension;
use webrtc::rtp::extension::playout_delay_extension::PlayoutDelayExtension;
use webrtc::rtp::header::Header;
use webrtc::rtp::packet::Packet;
use webrtc::rtp::packetizer::Payloader as _;
use webrtc::rtp_transceiver::RTCPFeedback;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTCRtpHeaderExtensionCapability, RTPCodecType,
};
use webrtc::rtp_transceiver::rtp_sender::RTCRtpSender;
use webrtc::stats::{StatsReport, StatsReportType};
use webrtc::track::track_local::TrackLocalWriter as _;
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;

use crate::bridge_ipc::MediaEvent;
use crate::rate_control::RateControl;
use crate::{DaemonError, HostDaemon, HostDaemonConfig};

mod early;
mod ice_cache;
mod offer;
mod screen_link;

use early::{Early, Taken};
use ice_cache::IceCache;
use offer::IceForOffer;
use screen_link::{ScreenLink, Way};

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

#[derive(Default)]
struct MediaTelemetry {
    video_frames: AtomicU64,
    video_bytes: AtomicU64,
}

/// Floor between forwarded keyframe requests so a burst or abusive PLI flood
/// cannot pin the encoder to continuous IDRs, while staying below the client's
/// 500 ms PLI retry cadence with 100 ms jitter headroom.
const KEYFRAME_REQUEST_MIN_INTERVAL: Duration = Duration::from_millis(400);

/// A live service answers every ping, so `SIGNAL_SILENCE` without a frame means a dead socket.
const SIGNAL_PING: Duration = Duration::from_millis(if cfg!(test) { 200 } else { 20_000 });
const SIGNAL_SILENCE: Duration = Duration::from_millis(if cfg!(test) { 3_000 } else { 50_000 });
const SIGNAL_REDIAL_DELAY: Duration = Duration::from_secs(3);
/// How long a controller has to take in why its peer is being closed.
const END_REASON_WAIT: Duration = Duration::from_millis(500);
/// How long closing a peer may take before its transport is taken away.
const CLOSE_WAIT: Duration = Duration::from_secs(1);
/// A lock state read at a tick, with the time the tick began.
type LockPoll = (u64, Result<Option<ControlMessage>, DaemonError>);

/// Reusable RTCP read buffer sized above typical compound RTCP packets so
/// legal oversized compounds (>1460 B) do not fail with `ErrBufferShort`.
const RTCP_READ_BUFFER_BYTES: usize = 8192;

/// Returns whether this batch asks for a keyframe and the last new FIR
/// sequence number. The caller commits that sequence only after the bridge
/// acknowledges the request, so throttled, timed-out, or rejected requests
/// remain retryable with the same RFC 5104 sequence number.
fn rtcp_requests_keyframe(
    packets: &[Box<dyn webrtc::rtcp::packet::Packet + Send + Sync>],
    video_ssrc: Option<u32>,
    last_fir_seq: &Option<u8>,
) -> (bool, Option<u8>) {
    let mut requested = false;
    let mut new_fir_seq = None;
    for p in packets {
        if let Some(pli) = p.as_any().downcast_ref::<PictureLossIndication>() {
            if video_ssrc.is_none_or(|ssrc| pli.media_ssrc == ssrc) {
                requested = true;
            }
        } else if let Some(fir) = p.as_any().downcast_ref::<FullIntraRequest>() {
            for entry in &fir.fir {
                if video_ssrc.is_some_and(|ssrc| entry.ssrc != ssrc) {
                    continue;
                }
                if *last_fir_seq != Some(entry.sequence_number) {
                    new_fir_seq = Some(entry.sequence_number);
                }
            }
        }
    }
    (requested || new_fir_seq.is_some(), new_fir_seq)
}

fn is_transient_rtcp_read_error(err: &webrtc::Error) -> bool {
    match err {
        webrtc::Error::Rtcp(_)
        | webrtc::Error::Util(webrtc::util::Error::ErrBufferShort)
        | webrtc::Error::Srtp(
            webrtc::srtp::Error::Util(webrtc::util::Error::ErrBufferShort)
            | webrtc::srtp::Error::Rtcp(_),
        )
        | webrtc::Error::Interceptor(
            webrtc::interceptor::Error::ErrShortBuffer
            | webrtc::interceptor::Error::Rtcp(_)
            | webrtc::interceptor::Error::Util(webrtc::util::Error::ErrBufferShort)
            | webrtc::interceptor::Error::Srtp(
                webrtc::srtp::Error::Util(webrtc::util::Error::ErrBufferShort)
                | webrtc::srtp::Error::Rtcp(_),
            ),
        ) => true,
        // SrtpWriterFuture reads through webrtc::Error, which the interceptor
        // converts to Util(Std(webrtc::Error)). Preserve and inspect that chain
        // instead of treating a peer's oversized RTCP datagram as fatal.
        webrtc::Error::Interceptor(webrtc::interceptor::Error::Util(webrtc::util::Error::Std(
            inner,
        ))) => inner
            .0
            .downcast_ref::<webrtc::Error>()
            .is_some_and(is_transient_rtcp_read_error),
        _ => false,
    }
}

/// Advance the 90 kHz video RTP timestamp strictly monotonically after the
/// first frame so back-to-back live and refed frames never reuse a timestamp
/// (the receiver jitter buffer drops reused timestamps as loss), while
/// re-anchoring on `pts_us` so a backward jump / stream restart immediately
/// resumes normal frame pacing instead of sticking at 1 tick/frame.
fn next_video_rtp_timestamp(last_pts_us: &mut Option<i64>, current_ts: u32, pts_us: i64) -> u32 {
    let step = match *last_pts_us {
        Some(prev) => {
            let delta = pts_us.saturating_sub(prev).max(0) as u128;
            *last_pts_us = Some(pts_us);
            (((delta * 90_000) / 1_000_000) as u32).max(1)
        }
        None => {
            *last_pts_us = Some(pts_us);
            0
        }
    };
    current_ts.wrapping_add(step)
}

/// Asks a libwebrtc controller to show each picture at once instead of smoothing over jitter.
fn play_at_once() -> HeaderExtension {
    HeaderExtension::PlayoutDelay(PlayoutDelayExtension::new(0, 0))
}

fn send_bitrate(bridge: &Arc<dyn crate::SystemBridge>, bps: u32) -> tokio::task::JoinHandle<()> {
    let bridge = Arc::clone(bridge);
    tokio::task::spawn_blocking(move || {
        if let Err(err) = bridge.set_bitrate(bps) {
            eprintln!("[openuu-hostd] set_bitrate failed: {err}");
        }
    })
}

/// Most bytes of one video packet's payload.
const PAYLOAD: usize = 1180;

struct VideoRtp {
    track: Arc<TrackLocalStaticRTP>,
    payloader: H264Payloader,
    seq: u16,
    timestamp: u32,
    last_pts_us: Option<i64>,
    ssrc: u32,
    rate: Arc<Mutex<RateControl>>,
}

impl VideoRtp {
    async fn add(
        pc: &RTCPeerConnection,
        codec: RTCRtpCodecCapability,
        id: &str,
        stream_id: &str,
        rate: Arc<Mutex<RateControl>>,
    ) -> anyhow::Result<(Self, Arc<RTCRtpSender>)> {
        let track = Arc::new(TrackLocalStaticRTP::new(codec, id.into(), stream_id.into()));
        let sender = pc.add_track(Arc::clone(&track) as _).await?;
        let ssrc = sender
            .get_parameters()
            .await
            .encodings
            .first()
            .map(|e| e.ssrc);
        let video = Self {
            track,
            payloader: H264Payloader::default(),
            seq: rand::random(),
            timestamp: 0,
            last_pts_us: None,
            ssrc: ssrc.unwrap_or_default(),
            rate,
        };
        Ok((video, sender))
    }

    async fn write_frame(&mut self, pts_us: i64, annex_b: Vec<u8>, telemetry: &MediaTelemetry) {
        let byte_len = annex_b.len();
        // The Mac bridge starts every keyframe with its parameter sets.
        let keyframe = annex_b.get(4).is_some_and(|nal| nal & 0x1f == 7);
        let Ok(chunks) = self.payloader.payload(PAYLOAD, &annex_b.into()) else {
            return;
        };
        // Unlocked again before the first packet is awaited.
        self.rate
            .lock()
            .unwrap()
            .sent(Instant::now(), self.ssrc, byte_len, chunks.len(), keyframe);
        self.send(pts_us, chunks, byte_len, telemetry).await;
    }

    /// A frame of the lossless screen stream, on the same track and sequence as the video. One that
    /// starts the stream over is no answer to a request for a keyframe.
    async fn write_screen(&mut self, pts_us: i64, frame: Vec<u8>, telemetry: &MediaTelemetry) {
        let chunks: Vec<_> = openuu_screen::rtp::payloads(&frame, PAYLOAD)
            .map(Bytes::from)
            .collect();
        self.rate
            .lock()
            .unwrap()
            .sent_screen(Instant::now(), self.ssrc, frame.len(), chunks.len());
        self.send(pts_us, chunks, frame.len(), telemetry).await;
    }

    async fn send(
        &mut self,
        pts_us: i64,
        chunks: Vec<Bytes>,
        byte_len: usize,
        telemetry: &MediaTelemetry,
    ) {
        self.timestamp = next_video_rtp_timestamp(&mut self.last_pts_us, self.timestamp, pts_us);
        let extensions = [play_at_once()];
        let count = chunks.len();
        for (idx, payload) in chunks.into_iter().enumerate() {
            self.seq = self.seq.wrapping_add(1);
            // TrackLocalStaticRTP fills in this sender's negotiated SSRC and payload type.
            let pkt = Packet {
                header: Header {
                    version: 2,
                    marker: idx + 1 == count,
                    sequence_number: self.seq,
                    timestamp: self.timestamp,
                    ..Default::default()
                },
                payload,
            };
            let _ = self
                .track
                .write_rtp_with_extensions(&pkt, &extensions)
                .await;
        }
        telemetry.video_frames.fetch_add(1, Ordering::Relaxed);
        telemetry
            .video_bytes
            .fetch_add(byte_len as u64, Ordering::Relaxed);
    }
}

/// A keyframe asked of the bridge, and the sequence number of the FIR that asked for it.
type KeyframeRequest = (tokio::task::JoinHandle<Result<(), DaemonError>>, Option<u8>);

fn spawn_video_rtcp_loop(
    video_sender: Arc<RTCRtpSender>,
    bridge: Arc<dyn crate::SystemBridge>,
    peer_alive: Arc<AtomicBool>,
    mut shutdown_rx: watch::Receiver<bool>,
    min_interval: Duration,
    rate: Arc<Mutex<RateControl>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let video_ssrc = video_sender
            .get_parameters()
            .await
            .encodings
            .first()
            .map(|e| e.ssrc)
            .filter(|&ssrc| ssrc != 0);
        let mut last_request: Option<Instant> = None;
        let mut last_fir_seq: Option<u8> = None;
        // The bridge can take long to answer, and the reports read meanwhile are what the rate goes by.
        let mut asking: Option<KeyframeRequest> = None;
        let mut rtcp_buf = vec![0u8; RTCP_READ_BUFFER_BYTES];
        loop {
            if *shutdown_rx.borrow() || !peer_alive.load(Ordering::Relaxed) {
                break;
            }
            let read = tokio::select! {
                biased;
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                    continue;
                }
                res = video_sender.read(&mut rtcp_buf) => res,
            };
            let (packets, _) = match read {
                Ok(res) => res,
                Err(err) if is_transient_rtcp_read_error(&err) => {
                    eprintln!("[openuu-hostd] ignoring transient video RTCP read error: {err}");
                    continue;
                }
                Err(err) => {
                    if !matches!(err, webrtc::Error::ErrClosedPipe)
                        && !*shutdown_rx.borrow()
                        && peer_alive.load(Ordering::Relaxed)
                    {
                        eprintln!("[openuu-hostd] video RTCP loop exited: {err}");
                    }
                    break;
                }
            };
            if *shutdown_rx.borrow() || !peer_alive.load(Ordering::Relaxed) {
                break;
            }
            let changed = rate.lock().unwrap().receive(&packets, video_ssrc);
            if let Some(bps) = changed {
                send_bitrate(&bridge, bps);
            }
            if let Some((request, fir_seq)) = asking.take_if(|(request, _)| request.is_finished()) {
                match request.await {
                    Ok(Ok(())) => last_fir_seq = fir_seq.or(last_fir_seq),
                    Ok(Err(err)) => eprintln!("[openuu-hostd] request_keyframe failed: {err}"),
                    Err(err) => eprintln!("[openuu-hostd] request_keyframe task failed: {err}"),
                }
            }
            let (requested, fir_seq) = rtcp_requests_keyframe(&packets, video_ssrc, &last_fir_seq);
            if !requested {
                continue;
            }
            let now = Instant::now();
            if asking.is_some()
                || last_request.is_some_and(|prev| now.duration_since(prev) < min_interval)
                // The controller asks again while one arrives. A second would only queue behind it.
                || rate.lock().unwrap().keyframe_on_the_way(now)
            {
                continue;
            }
            // Throttle attempts, not only successes: a broken bridge must not
            // turn a PLI flood into an IPC/log flood. FIR dedup is committed
            // above only after the bridge acknowledges the request.
            last_request = Some(now);
            let bridge = Arc::clone(&bridge);
            let request = tokio::task::spawn_blocking(move || bridge.request_keyframe());
            asking = Some((request, fir_seq));
        }
    })
}

fn signal_url_to_http(signal_url: &str, path: &str) -> anyhow::Result<url::Url> {
    let mut url = url::Url::parse(signal_url)?;
    let http_scheme = match url.scheme() {
        "ws" => "http",
        "wss" => "https",
        "http" => "http",
        "https" => "https",
        other => bail!("unsupported signaling URL scheme: {other}"),
    };
    url.set_scheme(http_scheme)
        .map_err(|_| anyhow::anyhow!("failed to convert signaling scheme to HTTP"))?;
    url.set_path(path);
    url.set_query(None);
    Ok(url)
}

#[derive(Debug)]
enum HostAuthError {
    DeviceRevoked,
    Other(anyhow::Error),
}

async fn authenticate_host_session_checked(
    client: &reqwest::Client,
    signal_url: &str,
    device_id: &str,
    identity: &HostIdentity,
) -> Result<String, HostAuthError> {
    let ch_url = signal_url_to_http(signal_url, "/v2/auth/device/challenge")
        .map_err(HostAuthError::Other)?;
    let ch_resp = client
        .post(ch_url)
        .json(&json!({ "device_id": device_id, "actor": "host" }))
        .send()
        .await
        .map_err(|e| HostAuthError::Other(e.into()))?;
    let ch_status = ch_resp.status();
    if !ch_status.is_success() {
        let body = ch_resp.text().await.unwrap_or_default();
        if ch_status == reqwest::StatusCode::FORBIDDEN && body.contains("device_revoked") {
            return Err(HostAuthError::DeviceRevoked);
        }
        return Err(HostAuthError::Other(anyhow::anyhow!(
            "host device challenge failed ({ch_status}): {body}"
        )));
    }
    let ch: Value = ch_resp
        .json()
        .await
        .map_err(|e| HostAuthError::Other(e.into()))?;
    let challenge_id = ch["challenge_id"]
        .as_str()
        .ok_or_else(|| HostAuthError::Other(anyhow::anyhow!("missing challenge_id from signal")))?;
    let nonce_b64 = ch["nonce_b64"]
        .as_str()
        .ok_or_else(|| HostAuthError::Other(anyhow::anyhow!("missing nonce_b64 from signal")))?;
    let nonce = sign_in_nonce(nonce_b64).map_err(|e| HostAuthError::Other(e.into()))?;
    let sig = identity.sign_raw(&nonce);

    let verify_url =
        signal_url_to_http(signal_url, "/v2/auth/device/verify").map_err(HostAuthError::Other)?;
    let v_resp = client
        .post(verify_url)
        .json(&json!({
            "challenge_id": challenge_id,
            "device_id": device_id,
            "actor": "host",
            "signature_b64": STANDARD.encode(sig),
        }))
        .send()
        .await
        .map_err(|e| HostAuthError::Other(e.into()))?;
    let v_status = v_resp.status();
    if !v_status.is_success() {
        let body = v_resp.text().await.unwrap_or_default();
        if v_status == reqwest::StatusCode::FORBIDDEN && body.contains("device_revoked") {
            return Err(HostAuthError::DeviceRevoked);
        }
        return Err(HostAuthError::Other(anyhow::anyhow!(
            "host device verify failed ({v_status}): {body}"
        )));
    }
    let resp: Value = v_resp
        .json()
        .await
        .map_err(|e| HostAuthError::Other(e.into()))?;
    let token = resp["session_token"].as_str().ok_or_else(|| {
        HostAuthError::Other(anyhow::anyhow!("missing session_token from signal"))
    })?;
    Ok(token.to_string())
}

pub async fn authenticate_host_session(
    signal_url: &str,
    device_id: &str,
    identity: &HostIdentity,
) -> anyhow::Result<String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()?;
    match authenticate_host_session_checked(&client, signal_url, device_id, identity).await {
        Ok(tok) => Ok(tok),
        Err(HostAuthError::DeviceRevoked) => bail!("device_revoked"),
        Err(HostAuthError::Other(e)) => Err(e),
    }
}

pub async fn fetch_ice_servers(
    signal_url: &str,
    host_id: &str,
) -> anyhow::Result<Vec<RTCIceServer>> {
    fetch_ice_servers_with_bearer(signal_url, host_id, None).await
}

#[derive(Debug)]
enum IceFetchError {
    Unauthorized,
    Other(anyhow::Error),
}

async fn fetch_ice_servers_with_client(
    client: &reqwest::Client,
    signal_url: &str,
    host_id: &str,
    bearer_token: Option<&str>,
) -> Result<Vec<RTCIceServer>, IceFetchError> {
    let mut url = signal_url_to_http(signal_url, "/v1/ice-config").map_err(IceFetchError::Other)?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("user", &format!("host-{host_id}"));
        if bearer_token.is_none() {
            pairs.append_pair("host_id", host_id);
        }
    }
    let mut req = client.get(url);
    if let Some(tok) = bearer_token {
        req = req.bearer_auth(tok);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| IceFetchError::Other(e.into()))?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err(IceFetchError::Unauthorized);
    }
    let payload: IceConfigPayload = resp
        .error_for_status()
        .map_err(|e| IceFetchError::Other(e.into()))?
        .json()
        .await
        .map_err(|e| IceFetchError::Other(e.into()))?;

    let mut out = Vec::new();
    if !payload.stun.is_empty() {
        out.push(RTCIceServer {
            urls: payload.stun,
            ..Default::default()
        });
    }
    for turn in payload.turn {
        out.push(RTCIceServer {
            urls: turn.urls,
            username: turn.username,
            credential: turn.credential,
        });
    }
    Ok(out)
}

pub async fn fetch_ice_servers_with_bearer(
    signal_url: &str,
    host_id: &str,
    bearer_token: Option<&str>,
) -> anyhow::Result<Vec<RTCIceServer>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    match fetch_ice_servers_with_client(&client, signal_url, host_id, bearer_token).await {
        Ok(servers) => Ok(servers),
        Err(IceFetchError::Unauthorized) => bail!("ice-config returned 401 unauthorized"),
        Err(IceFetchError::Other(e)) => Err(e),
    }
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn device_verifying_key_from_bytes(bytes: &[u8]) -> Result<DeviceSubkeyVerifyingKey, String> {
    if bytes.len() == 32 {
        let mut arr = [0u8; 32];
        arr.copy_from_slice(bytes);
        // Validate curve point decoding upfront by wrapping in ed25519::VerifyingKey via probe.
        if ed25519_dalek::VerifyingKey::from_bytes(&arr).is_ok() {
            return Ok(DeviceSubkeyVerifyingKey::Ed25519(arr));
        }
        return Err("invalid ed25519 device public key".into());
    }
    if bytes.is_empty() {
        return Err("empty device public key".into());
    }
    Ok(DeviceSubkeyVerifyingKey::P256SpkiDer(bytes.to_vec()))
}

const HOST_TOKEN_REFRESH_AFTER: Duration = Duration::from_secs(20 * 3600);

struct AccountSessionCtx {
    owner_id: String,
    owner_pubkey: [u8; 32],
    device_id: String,
    signal_url: String,
    session_token: String,
    token_issued_at: Instant,
    snapshot_synced: bool,
    last_synced_display_name: String,
    last_synced_sharing_enabled: bool,
}

async fn refresh_host_token_if_needed(
    client: &reqwest::Client,
    ctx: &mut AccountSessionCtx,
    host_identity: &HostIdentity,
    force: bool,
) -> Result<(), HostAuthError> {
    if !force && ctx.token_issued_at.elapsed() < HOST_TOKEN_REFRESH_AFTER {
        return Ok(());
    }
    let fresh =
        authenticate_host_session_checked(client, &ctx.signal_url, &ctx.device_id, host_identity)
            .await?;
    ctx.session_token = fresh;
    ctx.token_issued_at = Instant::now();
    Ok(())
}

fn store_token(ctx: &mut Option<AccountSessionCtx>, token: Option<String>) {
    if let (Some(ctx), Some(token)) = (ctx, token) {
        ctx.session_token = token;
        ctx.token_issued_at = Instant::now();
    }
}

fn shared_http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .build()
            .expect("reqwest HTTP client")
    })
}

/// The client that asks the service for ICE servers: this host's own, when it has one.
fn ice_client(private_http: &Option<reqwest::Client>) -> &reqwest::Client {
    match private_http {
        Some(client) => client,
        None => shared_http_client(),
    }
}

type SignalSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// How this host introduces itself on a new signaling socket.
#[derive(Clone)]
enum Hello {
    Register(SignalMessage),
    Account {
        signal_url: String,
        device_id: String,
        identity: HostIdentity,
    },
}

/// What it takes to reach the signaling service, owned so redialing can run beside a session.
#[derive(Clone)]
struct Dialer {
    daemon: Arc<Mutex<HostDaemon>>,
    request: tokio_tungstenite::tungstenite::handshake::client::Request,
    hello: Hello,
}

impl Dialer {
    /// Returns the introduced socket and, for an account host, its new session token.
    async fn dial(self, delay: Duration) -> Result<(SignalSocket, Option<String>), HostAuthError> {
        tokio::time::sleep(delay).await;
        let (hello, token) = match self.hello {
            Hello::Register(register) => (register, None),
            Hello::Account {
                signal_url,
                device_id,
                identity,
            } => {
                let token = authenticate_host_session_checked(
                    shared_http_client(),
                    &signal_url,
                    &device_id,
                    &identity,
                )
                .await?;
                let last_revocation_seq = {
                    let d = self.daemon.lock().unwrap();
                    let ledger = d.ledger.lock().unwrap();
                    ledger.max_revocation_seq().unwrap_or(0)
                };
                let auth = SignalMessage::AuthSession {
                    session_token: token.clone(),
                    device_id,
                    actor: DeviceActor::Host,
                    last_revocation_seq,
                };
                (auth, Some(token))
            }
        };
        let hello = serde_json::to_string(&hello).map_err(|e| HostAuthError::Other(e.into()))?;
        let (mut socket, _) = timeout(
            Duration::from_secs(10),
            tokio_tungstenite::connect_async(self.request),
        )
        .await
        .map_err(|e| HostAuthError::Other(e.into()))?
        .map_err(|e| HostAuthError::Other(e.into()))?;
        socket
            .send(Message::Text(hello.into()))
            .await
            .map_err(|e| HostAuthError::Other(e.into()))?;
        Ok((socket, token))
    }
}

/// A send that fails gives the socket up, and the loop redials.
async fn send_signal(socket: &mut Option<SignalSocket>, frame: Message) -> bool {
    let sent = match socket {
        Some(open) => open.send(frame).await.is_ok(),
        None => false,
    };
    if !sent {
        *socket = None;
    }
    sent
}

fn unbind_local_host_account(daemon: &Arc<Mutex<HostDaemon>>) {
    let d = daemon.lock().unwrap();
    let mut ledger = d.ledger.lock().unwrap();
    let _ = ledger.unbind_host_account();
}

/// Closes a peer in a task of its own, and returns that task. A close that has not finished after `CLOSE_WAIT`
/// takes the transport away: the association ends, and with it any send that waits for room on a path that is gone.
fn close_peer(pc: Arc<RTCPeerConnection>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let closing = Arc::clone(&pc);
        let mut close = tokio::spawn(async move {
            let _ = closing.close().await;
        });
        if timeout(CLOSE_WAIT, &mut close).await.is_err() {
            let _ = pc.dtls_transport().stop().await;
        }
    })
}

/// Sends what changes on the control channel, one message after another in the order it changed. A message waits
/// until the channel takes it, and is dropped only once the peer is over.
async fn send_changes(
    mut changes: mpsc::UnboundedReceiver<ControlMessage>,
    control: Arc<Mutex<Option<Arc<RTCDataChannel>>>>,
    alive: Arc<AtomicBool>,
) {
    while let Some(message) = changes.recv().await {
        let Ok(json) = serde_json::to_vec(&message) else {
            continue;
        };
        loop {
            if !alive.load(Ordering::Acquire) {
                return;
            }
            let channel = control.lock().unwrap().clone();
            if let Some(channel) = channel
                && channel.ready_state() == RTCDataChannelState::Open
                && channel.send(&json.clone().into()).await.is_ok()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// Whether the path the peer is on is relayed, and its round trip in milliseconds, once a pair is nominated.
fn nominated_path(stats: &StatsReport) -> Option<(bool, u32)> {
    let relay = |candidate: &str| candidate.to_lowercase().contains("relay");
    stats.reports.values().find_map(|report| {
        let StatsReportType::CandidatePair(pair) = report else {
            return None;
        };
        if !pair.nominated {
            return None;
        }
        let local = match stats.reports.get(&pair.local_candidate_id) {
            Some(StatsReportType::LocalCandidate(c)) => relay(&format!("{:?}", c.candidate_type)),
            _ => false,
        };
        let remote = match stats.reports.get(&pair.remote_candidate_id) {
            Some(StatsReportType::RemoteCandidate(c)) => relay(&format!("{:?}", c.candidate_type)),
            _ => false,
        };
        let rtt_ms = (pair.current_round_trip_time * 1000.0).round() as u32;
        Some((local || remote, rtt_ms))
    })
}

/// Reports the path and the picture to the controller, in a task of the peer: reading the stats and sending may wait
/// for a path that is gone, and the loop must not.
fn report_path(
    daemon: Arc<Mutex<HostDaemon>>,
    pc: Arc<RTCPeerConnection>,
    control: Arc<Mutex<Option<Arc<RTCDataChannel>>>>,
    alive: Arc<AtomicBool>,
    waiting: Arc<AtomicBool>,
    fps: f32,
    bitrate_kbps: u32,
) {
    tokio::spawn(async move {
        let stats = pc.get_stats().await;
        if let Some((relayed, rtt_ms)) = nominated_path(&stats)
            && alive.load(Ordering::SeqCst)
        {
            let current = Arc::clone(&alive);
            // A peer that is over is marked before its session is given up, so the check under the lock holds.
            let _ = tokio::task::spawn_blocking(move || {
                let mut d = daemon.lock().unwrap();
                if current.load(Ordering::SeqCst) {
                    d.session
                        .on_ice_state(false, now_millis(), true, relayed, true);
                }
            })
            .await;
            let channel = control.lock().unwrap().clone();
            if let Some(channel) = channel
                && alive.load(Ordering::SeqCst)
            {
                let report = ControlMessage::PathReport {
                    relayed,
                    rtt_ms,
                    fps,
                    bitrate_kbps,
                };
                if let Ok(json) = serde_json::to_vec(&report) {
                    let _ = channel.send(&json.into()).await;
                }
            }
        }
        waiting.store(false, Ordering::SeqCst);
    });
}

/// How long the password is given to take on the lock screen before Return is pressed.
const UNLOCK_WAIT: Duration = Duration::from_millis(300);

/// The lock state read for an unlock, off the daemon's lock.
async fn read_lock_status(daemon: &Mutex<HostDaemon>) -> crate::SessionStatus {
    let bridge = Arc::clone(&daemon.lock().unwrap().bridge);
    tokio::task::spawn_blocking(move || bridge.check_session_status())
        .await
        .unwrap_or_else(|e| Err(DaemonError::Bridge(e.to_string())))
}

async fn send_heard(reply: &RTCDataChannel, heard: Option<ControlMessage>) {
    if let Some(message) = heard
        && let Ok(json) = serde_json::to_vec(&message)
    {
        let _ = reply.send(&json.into()).await;
    }
}

/// What an unlock from the controller does: a look at the lock screen, the password typed there, and after a wait
/// Return pressed if the Mac still shows the lock screen. A desktop gets nothing typed. What a look changes is sent
/// to the controller at once. The password is never logged. Returns whether both went in.
async fn unlock_lock_screen(
    daemon: &Arc<Mutex<HostDaemon>>,
    alive: &AtomicBool,
    generation: u64,
    device: &str,
    password: &str,
    reply: &RTCDataChannel,
) -> bool {
    if !alive.load(Ordering::Acquire) {
        return false;
    }
    let status = read_lock_status(daemon).await;
    let (heard, typed) = {
        let mut d = daemon.lock().unwrap();
        match d.look_at_lock(generation, device, status) {
            Ok((heard, true)) => (heard, d.type_at_lock_screen(password).is_ok()),
            Ok((heard, false)) => (heard, false),
            Err(err) => {
                eprintln!("[openuu-hostd] unlock: {err}");
                (None, false)
            }
        }
    };
    send_heard(reply, heard).await;
    if !typed || !alive.load(Ordering::Acquire) {
        return false;
    }
    tokio::time::sleep(UNLOCK_WAIT).await;
    let status = read_lock_status(daemon).await;
    let (heard, pressed) = {
        let mut d = daemon.lock().unwrap();
        match d.look_at_lock(generation, device, status) {
            Ok((heard, true)) => {
                let pressed = d.press_return_at_lock_screen();
                if let Err(err) = &pressed {
                    eprintln!("[openuu-hostd] unlock: {err}");
                }
                (heard, pressed.is_ok())
            }
            Ok((heard, false)) => (heard, false),
            Err(err) => {
                eprintln!("[openuu-hostd] unlock: {err}");
                (None, false)
            }
        }
    };
    send_heard(reply, heard).await;
    pressed
}

async fn teardown_active_session(
    daemon: &Arc<Mutex<HostDaemon>>,
    active_peer_alive: &mut Option<Arc<AtomicBool>>,
    active_pc: &mut Option<Arc<RTCPeerConnection>>,
    active_ctrl_dc: &mut Option<Arc<Mutex<Option<Arc<webrtc::data_channel::RTCDataChannel>>>>>,
    active_device: &mut Option<String>,
    active_telemetry: &mut Option<Arc<MediaTelemetry>>,
) {
    if let Some(alive) = active_peer_alive.take() {
        alive.store(false, Ordering::SeqCst);
    }
    *active_device = None;
    *active_ctrl_dc = None;
    *active_telemetry = None;
    if let Some(pc) = active_pc.take() {
        close_peer(pc);
    }
    let mut d = daemon.lock().unwrap();
    let _ = d.end_session_and_restore();
}

/// Says why on the control channel, then closes the peer. The caller has muted it already.
async fn close_with_reason(
    pc: Arc<RTCPeerConnection>,
    ctrl_dc: Option<Arc<Mutex<Option<Arc<webrtc::data_channel::RTCDataChannel>>>>>,
    reason: EndReason,
) {
    let channel = ctrl_dc.and_then(|slot| slot.lock().unwrap().clone());
    if let Some(dc) = channel
        && let Ok(json) = serde_json::to_vec(&ControlMessage::SessionEnded { reason })
    {
        let _ = timeout(END_REASON_WAIT, async {
            if dc.send(&json.into()).await.is_ok() {
                // Closing drops what the other side has not acknowledged.
                while dc.buffered_amount().await > 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        })
        .await;
    }
    // Awaited for a second: a process that is being ended exits as soon as the session is gone.
    let _ = timeout(CLOSE_WAIT, close_peer(pc)).await;
}

/// Tells the controller that sharing was switched off, so that it does not bring the session back.
async fn stop_sharing(
    daemon: &Mutex<HostDaemon>,
    active_peer_alive: &mut Option<Arc<AtomicBool>>,
    active_pc: &mut Option<Arc<RTCPeerConnection>>,
    active_ctrl_dc: &mut Option<Arc<Mutex<Option<Arc<webrtc::data_channel::RTCDataChannel>>>>>,
) {
    daemon.lock().unwrap().remember_sharing_stopped();
    if let Some(alive) = active_peer_alive.take() {
        alive.store(false, Ordering::SeqCst);
    }
    if let Some(pc) = active_pc.take() {
        // Awaited: a process that is being ended exits as soon as the session is gone.
        close_with_reason(pc, active_ctrl_dc.take(), EndReason::CaptureStopped).await;
    }
}

/// What a controller that reconnects by itself is told when it may not.
fn resume_refused(host_id: String, device_id: String, reason: EndReason) -> SignalMessage {
    let (code, message) = match reason {
        EndReason::TakenOver => ("session_taken_over", "另一个已配对设备已接管控制权"),
        EndReason::CaptureStopped => ("sharing_stopped", "对方停止了屏幕共享"),
    };
    SignalMessage::Error {
        code: code.into(),
        message: message.into(),
        host_id: Some(host_id),
        device_id: Some(device_id),
    }
}

/// Clear acknowledged state on every exit, including connection errors and cancellation.
struct ServicePresence(Arc<Mutex<HostDaemon>>);

impl Drop for ServicePresence {
    fn drop(&mut self) {
        if let Ok(mut d) = self.0.lock() {
            d.service_online = false;
            d.pairing_published = false;
        }
    }
}

pub async fn run_signaling_loop(
    daemon: Arc<Mutex<HostDaemon>>,
    config: HostDaemonConfig,
    media_tx: broadcast::Sender<MediaEvent>,
) -> anyhow::Result<()> {
    let (
        host_identity,
        host_pubkey_b64,
        mut abort_rx,
        mut reload_rx,
        audio_enabled,
        bridge,
        initial_binding,
    ) = {
        let d = daemon.lock().unwrap();
        let abort_rx = d.session_abort_notify.subscribe();
        let reload_rx = d.account_reload_notify.subscribe();
        let ledger = d.ledger.lock().unwrap();
        let binding = ledger.get_host_account_binding().ok().flatten();
        (
            d.identity.clone(),
            STANDARD.encode(d.identity.public_key_bytes()),
            abort_rx,
            reload_rx,
            Arc::clone(&d.audio_enabled),
            Arc::clone(&d.bridge),
            binding,
        )
    };

    let service = if initial_binding.is_none() {
        ServiceSettings::load(&config.data_dir)?
    } else {
        None
    };
    let _presence = service
        .as_ref()
        .map(|_| ServicePresence(Arc::clone(&daemon)));
    let shared = match &initial_binding {
        Some(binding) => binding.sharing_enabled,
        None => service.as_ref().is_some_and(|profile| profile.sharing),
    };
    let _ = bridge.set_keep_awake(shared);
    if service.as_ref().is_some_and(|profile| !profile.sharing) {
        let _ = reload_rx.changed().await;
        return Ok(());
    }
    let trust_prefix = service
        .as_ref()
        .map(ServiceSettings::trust_prefix)
        .unwrap_or_default();
    let trusted_id = |id: &str| format!("{trust_prefix}{id}");
    let (effective_signal_url, effective_host_id, mut account_ctx) =
        if let Some(binding) = initial_binding {
            let owner_pubkey = binding.owner_pubkey_bytes()?;
            let sig_url = binding.signal_url.clone();
            let dev_id = binding.device_id.clone();
            let initial_display_name = binding.display_name.clone();
            let initial_sharing_enabled = binding.sharing_enabled;
            (
                sig_url.clone(),
                dev_id.clone(),
                Some(AccountSessionCtx {
                    owner_id: binding.owner_id,
                    owner_pubkey,
                    device_id: dev_id,
                    signal_url: sig_url,
                    session_token: String::new(),
                    token_issued_at: Instant::now(),
                    snapshot_synced: false,
                    last_synced_display_name: initial_display_name,
                    last_synced_sharing_enabled: initial_sharing_enabled,
                }),
            )
        } else if let Some(profile) = &service {
            (
                profile.signal_url.clone(),
                private_host_id(&host_identity.public_key_bytes()),
                None,
            )
        } else {
            (config.signal_url.clone(), config.host_id.clone(), None)
        };

    let mut request = effective_signal_url.as_str().into_client_request()?;
    let private_http = if let Some(profile) = &service {
        let mut key = reqwest::header::HeaderValue::from_str(&profile.service_key)?;
        key.set_sensitive(true);
        request
            .headers_mut()
            .insert(SERVICE_KEY_HEADER, key.clone());
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(SERVICE_KEY_HEADER, key);
        Some(
            reqwest::Client::builder()
                .timeout(Duration::from_secs(8))
                .redirect(reqwest::redirect::Policy::none())
                .default_headers(headers)
                .build()?,
        )
    } else {
        None
    };
    request
        .headers_mut()
        .insert(WINDOWS_PLATFORM_CAPABILITY_HEADER, "1".parse()?);
    let dialer = Dialer {
        daemon: Arc::clone(&daemon),
        request,
        hello: match &account_ctx {
            Some(ctx) => Hello::Account {
                signal_url: ctx.signal_url.clone(),
                device_id: ctx.device_id.clone(),
                identity: host_identity.clone(),
            },
            None => Hello::Register(SignalMessage::RegisterHost {
                host_id: effective_host_id.clone(),
                host_name: if service.is_some() {
                    config.private_name(&effective_host_id)
                } else {
                    config.host_name.clone()
                },
                host_pubkey_b64: host_pubkey_b64.clone(),
            }),
        },
    };
    let mut socket = match dialer.clone().dial(Duration::ZERO).await {
        Ok((open, token)) => {
            store_token(&mut account_ctx, token);
            Some(open)
        }
        Err(HostAuthError::DeviceRevoked) => {
            unbind_local_host_account(&daemon);
            return Ok(());
        }
        Err(HostAuthError::Other(err)) => return Err(err),
    };
    let (out_tx, mut out_rx) = mpsc::channel::<String>(128);
    // Only polled while `redialing`, and replaced first.
    let redial = dialer.clone().dial(SIGNAL_REDIAL_DELAY);
    tokio::pin!(redial);
    let mut redialing = false;
    let mut last_heard = Instant::now();
    let mut ping = interval(SIGNAL_PING);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut active_pc: Option<Arc<RTCPeerConnection>> = None;
    let mut active_peer_alive: Option<Arc<AtomicBool>> = None;
    let mut active_telemetry: Option<Arc<MediaTelemetry>> = None;
    let mut active_ctrl_dc: Option<Arc<Mutex<Option<Arc<webrtc::data_channel::RTCDataChannel>>>>> =
        None;
    let mut active_changes: Option<mpsc::UnboundedSender<ControlMessage>> = None;
    // Set while a report of the path waits for the peer; a new peer starts with none waiting.
    let mut report_waiting = Arc::new(AtomicBool::new(false));
    let mut lock_poll: Option<Pin<Box<dyn Future<Output = LockPoll> + Send>>> = None;
    let mut active_device: Option<String> = None;
    let mut pending_nonces: HashMap<String, ([u8; 32], i64)> = HashMap::new();
    let mut pending_account_keys: HashMap<String, DeviceSubkeyVerifyingKey> = HashMap::new();
    // Readiness checks begun at a verified signature, for the offer that may follow it.
    let mut readiness: HashMap<String, offer::Readiness> = HashMap::new();
    let mut ice_cache = IceCache::default();
    let mut authenticated_devices: HashMap<String, i64> = HashMap::new();
    // Devices whose latest hello said they are reconnecting by themselves.
    let mut resuming: HashSet<String> = HashSet::new();
    let mut last_tick_at = Instant::now();
    let mut prev_frames = 0u64;
    let mut prev_bytes = 0u64;

    let mut last_publication: Option<(String, i64)> = None;
    let mut tick = interval(Duration::from_millis(500));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    // The handshake of the last offer while it is taken. The daemon's lock is held until the capture runs then, and the
    // candidates that connect the peer come and go through this loop meanwhile: it does nothing by itself that waits
    // for that lock.
    let mut taking: Option<Arc<Early>> = None;
    // The peer outlives this socket, so the arms below keep enforcing revocation, sharing and lock.
    loop {
        if socket.is_none() && !redialing {
            // Whatever was agreed over that socket goes with it.
            pending_nonces.clear();
            pending_account_keys.clear();
            authenticated_devices.clear();
            readiness.clear();
            if let Some(ctx) = &mut account_ctx {
                ctx.snapshot_synced = false;
            }
            last_publication = None;
            if service.is_some() {
                let mut d = daemon.lock().unwrap();
                d.service_online = false;
                d.pairing_published = false;
            }
            redial.set(dialer.clone().dial(SIGNAL_REDIAL_DELAY));
            redialing = true;
        }
        tokio::select! {
            // Also while the socket is down: the renewal is what replaces a bridge that ended.
            _ = ping.tick() => {
                send_signal(&mut socket, Message::Ping(Vec::new().into())).await;
                let _ = bridge.renew_keep_awake();
            }
            _ = tokio::time::sleep_until((last_heard + SIGNAL_SILENCE).into()), if socket.is_some() => {
                socket = None;
            }
            connected = &mut redial, if redialing => match connected {
                Ok((open, token)) => {
                    store_token(&mut account_ctx, token);
                    socket = Some(open);
                    redialing = false;
                    last_heard = Instant::now();
                }
                Err(HostAuthError::DeviceRevoked) => {
                    teardown_active_session(
                        &daemon,
                        &mut active_peer_alive,
                        &mut active_pc,
                        &mut active_ctrl_dc,
                        &mut active_device,
                        &mut active_telemetry,
                    )
                    .await;
                    unbind_local_host_account(&daemon);
                    return Ok(());
                }
                Err(HostAuthError::Other(err)) => {
                    eprintln!("[openuu-hostd] signaling reconnect: {err}");
                    redial.set(dialer.clone().dial(SIGNAL_REDIAL_DELAY));
                }
            },
            Ok(()) = reload_rx.changed() => {
                let latest = {
                    let d = daemon.lock().unwrap();
                    let ledger = d.ledger.lock().unwrap();
                    ledger.get_host_account_binding().ok().flatten()
                };
                // Unbinding the account ends its sharing as well.
                let sharing_off = match &account_ctx {
                    Some(_) => !latest.as_ref().is_some_and(|b| b.sharing_enabled),
                    None => matches!(
                        ServiceSettings::load(&config.data_dir),
                        Ok(Some(profile)) if !profile.sharing
                    ),
                };
                if sharing_off {
                    stop_sharing(&daemon, &mut active_peer_alive, &mut active_pc, &mut active_ctrl_dc).await;
                }
                let needs_reconnect = match (&account_ctx, &latest) {
                    (None, Some(_)) | (Some(_), None) => true,
                    (Some(ctx), Some(b)) => {
                        ctx.owner_id != b.owner_id
                            || ctx.device_id != b.device_id
                            || ctx.signal_url != b.signal_url
                    }
                    (None, None) => true,
                };
                if needs_reconnect {
                    teardown_active_session(
                        &daemon,
                        &mut active_peer_alive,
                        &mut active_pc,
                        &mut active_ctrl_dc,
                        &mut active_device,
                        &mut active_telemetry,
                    )
                    .await;
                    return Ok(());
                }
                if let (Some(ctx), Some(b)) = (&mut account_ctx, &latest) {
                    let _ = bridge.set_keep_awake(b.sharing_enabled);
                    if !b.sharing_enabled && active_device.is_some() {
                        teardown_active_session(
                            &daemon,
                            &mut active_peer_alive,
                            &mut active_pc,
                            &mut active_ctrl_dc,
                            &mut active_device,
                            &mut active_telemetry,
                        )
                        .await;
                    }
                    let http_client = shared_http_client();
                    if let Err(HostAuthError::DeviceRevoked) =
                        refresh_host_token_if_needed(http_client, ctx, &host_identity, false).await
                    {
                        teardown_active_session(
                            &daemon,
                            &mut active_peer_alive,
                            &mut active_pc,
                            &mut active_ctrl_dc,
                            &mut active_device,
                            &mut active_telemetry,
                        )
                        .await;
                        unbind_local_host_account(&daemon);
                        return Ok(());
                    }
                    let mut patch_map = serde_json::Map::new();
                    if b.display_name != ctx.last_synced_display_name {
                        patch_map.insert(
                            "display_name".into(),
                            serde_json::Value::String(b.display_name.clone()),
                        );
                    }
                    if b.sharing_enabled != ctx.last_synced_sharing_enabled {
                        patch_map.insert(
                            "sharing_enabled".into(),
                            serde_json::Value::Bool(b.sharing_enabled),
                        );
                    }
                    if !patch_map.is_empty()
                        && let Ok(patch_url) = signal_url_to_http(
                            &ctx.signal_url,
                            &format!("/v2/devices/{}", ctx.device_id),
                        )
                    {
                        let patch_body = serde_json::Value::Object(patch_map);
                        let resp = http_client
                            .patch(patch_url.clone())
                            .bearer_auth(&ctx.session_token)
                            .json(&patch_body)
                            .send()
                            .await;
                        let mut synced_ok = resp.as_ref().is_ok_and(|r| r.status().is_success());
                        if let Ok(r) = resp
                            && r.status() == reqwest::StatusCode::UNAUTHORIZED
                        {
                            match refresh_host_token_if_needed(
                                http_client,
                                ctx,
                                &host_identity,
                                true,
                            )
                            .await
                            {
                                Ok(()) => {
                                    synced_ok = http_client
                                        .patch(patch_url)
                                        .bearer_auth(&ctx.session_token)
                                        .json(&patch_body)
                                        .send()
                                        .await
                                        .is_ok_and(|r2| r2.status().is_success());
                                }
                                Err(HostAuthError::DeviceRevoked) => {
                                    teardown_active_session(
                                        &daemon,
                                        &mut active_peer_alive,
                                        &mut active_pc,
                                        &mut active_ctrl_dc,
                                        &mut active_device,
                                        &mut active_telemetry,
                                    )
                                    .await;
                                    unbind_local_host_account(&daemon);
                                    return Ok(());
                                }
                                Err(HostAuthError::Other(_)) => {}
                            }
                        }
                        if synced_ok {
                            ctx.last_synced_display_name = b.display_name.clone();
                            ctx.last_synced_sharing_enabled = b.sharing_enabled;
                        }
                    }
                }
            }
            Ok(()) = abort_rx.changed() => {
                let (revoked_devs, must_abort_active, sharing_off) = {
                    let d = daemon.lock().unwrap();
                    let ledger = d.ledger.lock().unwrap();
                    if account_ctx.is_some() {
                        let binding = ledger.get_host_account_binding().ok().flatten();
                        let sharing_ok = binding.as_ref().is_some_and(|b| b.sharing_enabled);
                        let revs: Vec<String> = authenticated_devices
                            .keys()
                            .filter(|dev| {
                                !sharing_ok
                                    || ledger.is_account_device_revoked(dev).unwrap_or(true)
                            })
                            .cloned()
                            .collect();
                        let active_bad = active_device.as_deref().is_some_and(|dev| {
                            !sharing_ok
                                || ledger.is_account_device_revoked(dev).unwrap_or(true)
                        });
                        (revs, active_bad, !sharing_ok)
                    } else {
                        let revs: Vec<String> = authenticated_devices
                            .keys()
                            .filter(|dev| ledger.is_device_revoked(&trusted_id(dev)).ok().flatten().unwrap_or(true))
                            .cloned()
                            .collect();
                        let active_is_revoked = active_device
                            .as_deref()
                            .is_some_and(|dev| ledger.is_device_revoked(&trusted_id(dev)).ok().flatten().unwrap_or(true));
                        (revs, active_is_revoked, false)
                    }
                };
                for dev in revoked_devs {
                    authenticated_devices.remove(&dev);
                    pending_nonces.remove(&dev);
                    pending_account_keys.remove(&dev);
                }
                if sharing_off {
                    stop_sharing(&daemon, &mut active_peer_alive, &mut active_pc, &mut active_ctrl_dc).await;
                }
                if must_abort_active {
                    teardown_active_session(
                        &daemon,
                        &mut active_peer_alive,
                        &mut active_pc,
                        &mut active_ctrl_dc,
                        &mut active_device,
                        &mut active_telemetry,
                    )
                    .await;
                }
            }
            _ = async { taking.as_ref().unwrap().over().await }, if taking.is_some() => taking = None,
            _ = tick.tick(), if taking.is_none() && lock_poll.is_none() => {
                // Taken before the status query: a grace that runs out while the query is out is
                // ended by the next tick, after a fresh look at what the person did meanwhile.
                let ticked = now_millis();
                let polling = Arc::clone(&daemon);
                lock_poll = Some(Box::pin(async move {
                    (ticked, crate::poll_lock_state(&polling).await)
                }));
            }
            // While the status is queried the loop goes on with its pings, the server's messages and offers. The
            // result is applied once no offer is being taken, as the rest of the tick.
            (ticked, lock_state) = async { lock_poll.as_mut().unwrap().await },
                if taking.is_none() && lock_poll.is_some() => {
                lock_poll = None;
                // A grace period starts with its peer already ended, so a live one was begun since.
                // Its handshake takes the session back: hold the session for it, though not for ever.
                let reconnecting = active_peer_alive
                    .as_ref()
                    .is_some_and(|alive| alive.load(Ordering::SeqCst));
                let (capture_ran, grace_expired, publication, privacy_msg) = {
                    let mut d = daemon.lock().unwrap();
                    // Read before the grace can end the session, which stops the capture itself.
                    let capture_ran = d.capturing_desktop;
                    let held = if reconnecting { RECONNECT_GRACE_MS } else { 0 };
                    let ge = d.tick_grace(ticked.saturating_sub(held)).unwrap_or(false);
                    let publication = service.as_ref().and_then(|_| {
                        d.current_pairing.as_ref()
                            .filter(|t| d.service_online && t.expires_at_unix > now_unix_secs()
                                && t.host_id == effective_host_id && t.signal_url == effective_signal_url)
                            .map(|t| (t.code_6digit.clone(), t.expires_at_unix))
                    });
                    (capture_ran, ge, publication, d.restore_privacy_screen())
                };
                // Respect a system stop even when the data channel is healthy.
                // Require a fresh connection instead of silently restarting capture.
                if matches!(lock_state, Err(DaemonError::CaptureStopped)) {
                    // Nobody stopped a replaced bridge, or a capture that failed to start: with no
                    // reason, the controller comes back.
                    if capture_ran && !bridge.capture_lost() {
                        daemon.lock().unwrap().remember_sharing_stopped();
                        if let Some(alive) = active_peer_alive.take() {
                            alive.store(false, Ordering::SeqCst);
                        }
                        if let Some(pc) = active_pc.take() {
                            let reason = EndReason::CaptureStopped;
                            tokio::spawn(close_with_reason(pc, active_ctrl_dc.take(), reason));
                        }
                    }
                    teardown_active_session(
                        &daemon,
                        &mut active_peer_alive,
                        &mut active_pc,
                        &mut active_ctrl_dc,
                        &mut active_device,
                        &mut active_telemetry,
                    ).await;
                    continue;
                }
                let lock_msg = lock_state.ok().flatten();
                if publication != last_publication {
                    let (code, expires_at_unix) = publication.clone().unwrap_or_default();
                    let msg = SignalMessage::PublishPairing { host_id: effective_host_id.clone(), code, expires_at_unix };
                    if send_signal(&mut socket, Message::Text(serde_json::to_string(&msg)?.into())).await {
                        last_publication = publication;
                    }
                }
                if grace_expired && !reconnecting {
                    if let Some(alive) = active_peer_alive.take() {
                        alive.store(false, Ordering::SeqCst);
                    }
                    if let Some(pc) = active_pc.take() {
                        close_peer(pc);
                    }
                    active_ctrl_dc = None;
                    active_device = None;
                    active_telemetry = None;
                }
                if let Some(changes) = &active_changes {
                    for msg in lock_msg.into_iter().chain(privacy_msg) {
                        let _ = changes.send(msg);
                    }
                }
                if socket.is_some() && ice_cache.is_due(offer::now_unix()) {
                    offer::prefetch_ice(
                        &mut ice_cache,
                        account_ctx.as_ref(),
                        ice_client(&private_http),
                        (&effective_signal_url, &effective_host_id),
                    );
                }
                let elapsed_secs = last_tick_at.elapsed().as_secs_f64().max(0.1);
                last_tick_at = Instant::now();
                if let (Some(pc), Some(dc_slot), Some(tel), Some(alive)) =
                    (&active_pc, &active_ctrl_dc, &active_telemetry, &active_peer_alive)
                {
                    let cur_frames = tel.video_frames.load(Ordering::Relaxed);
                    let cur_bytes = tel.video_bytes.load(Ordering::Relaxed);
                    let df = cur_frames.saturating_sub(prev_frames);
                    let db = cur_bytes.saturating_sub(prev_bytes);
                    prev_frames = cur_frames;
                    prev_bytes = cur_bytes;
                    let fps = (df as f64 / elapsed_secs) as f32;
                    let bitrate_kbps = (((db as f64) * 8.0) / elapsed_secs / 1000.0).round() as u32;

                    if !report_waiting.swap(true, Ordering::SeqCst) {
                        report_path(
                            Arc::clone(&daemon),
                            Arc::clone(pc),
                            Arc::clone(dc_slot),
                            Arc::clone(alive),
                            Arc::clone(&report_waiting),
                            fps,
                            bitrate_kbps,
                        );
                    }
                }
            }
            Some(msg_str) = out_rx.recv() => {
                // With no socket this is dropped: it answers a conversation that ended with it.
                send_signal(&mut socket, Message::Text(msg_str.into())).await;
            }
            inbound = async { socket.as_mut().unwrap().next().await }, if socket.is_some() => {
                last_heard = Instant::now();
                let txt = match inbound {
                    Some(Ok(Message::Text(txt))) => txt,
                    Some(Ok(Message::Ping(_))) => {
                        // The pong is already queued.
                        if let Some(open) = &mut socket && open.flush().await.is_err() {
                            socket = None;
                        }
                        continue;
                    }
                    Some(Ok(Message::Pong(_))) => continue,
                    _ => {
                        socket = None;
                        continue;
                    }
                };
                let Ok(signal) = serde_json::from_str::<SignalMessage>(&txt) else { continue };
                match signal {
                    SignalMessage::RegisterHost { host_id, host_pubkey_b64: pk, .. }
                        if service.is_some() && host_id == effective_host_id && pk == host_pubkey_b64 => {
                        daemon.lock().unwrap().service_online = true;
                    }
                    SignalMessage::PublishPairing { host_id, code, expires_at_unix }
                        if service.is_some() && host_id == effective_host_id => {
                        let mut d = daemon.lock().unwrap();
                        if d.current_pairing.as_ref().is_some_and(|t| {
                            t.code_6digit == code && t.expires_at_unix == expires_at_unix
                                && expires_at_unix > now_unix_secs()
                        }) {
                            d.pairing_published = true;
                        }
                    }
                    SignalMessage::Error { code, .. } if service.is_some() && code == "pairing_conflict" => {
                        let mut d = daemon.lock().unwrap();
                        if let Some(t) = d.current_pairing.as_mut() {
                            t.code_6digit = format!("{:08}", rand::rngs::OsRng.gen_range(0..100_000_000u32));
                            d.pairing_published = false;
                        }
                    }
                    SignalMessage::Error { code, .. } if service.is_some() && code == "host_conflict" => {
                        socket = None;
                    }
                    SignalMessage::DeviceDirectorySnapshot {
                        devices,
                        revocations,
                        ..
                    } => {
                        if let Some(ref mut ctx) = account_ctx {
                            let server_self_name = devices
                                .iter()
                                .find(|d| d.device_id == ctx.device_id)
                                .map(|d| d.display_name.clone());
                            let (applied, active_revoked, self_revoked) = {
                                let d = daemon.lock().unwrap();
                                let mut ledger = d.ledger.lock().unwrap();
                                if let Some(ref name) = server_self_name
                                    && name != &ctx.last_synced_display_name
                                {
                                    let _ = ledger.update_host_display_name(name);
                                }
                                let applied = ledger
                                    .apply_revocation_events(&ctx.owner_pubkey, &revocations);
                                let self_rev = ledger
                                    .is_account_device_revoked(&ctx.device_id)
                                    .unwrap_or(false);
                                if self_rev {
                                    let _ = ledger.unbind_host_account();
                                }
                                // A list that cannot be applied leaves trust unknown.
                                let act_rev = active_device.as_deref().is_some_and(|dev| {
                                    applied.is_err()
                                        || ledger.is_account_device_revoked(dev).unwrap_or(true)
                                });
                                (applied, act_rev, self_rev)
                            };
                            if let Some(name) = server_self_name {
                                ctx.last_synced_display_name = name;
                            }
                            ctx.snapshot_synced = applied.is_ok();
                            match applied {
                                Ok(applied_seq) => {
                                    let ack = SignalMessage::RevocationAck { applied_seq };
                                    let _ = out_tx.send(serde_json::to_string(&ack)?).await;
                                }
                                Err(err) => {
                                    eprintln!("[openuu-hostd] revocation list rejected: {err}");
                                    socket = None;
                                }
                            }
                            if self_revoked || active_revoked {
                                teardown_active_session(
                                    &daemon,
                                    &mut active_peer_alive,
                                    &mut active_pc,
                                    &mut active_ctrl_dc,
                                    &mut active_device,
                                    &mut active_telemetry,
                                )
                                .await;
                            }
                            if self_revoked {
                                return Ok(());
                            }
                        }
                    }
                    SignalMessage::RevocationSync { events } => {
                        if let Some(ref ctx) = account_ctx {
                            let (applied, revoked_ids, active_revoked, self_revoked) = {
                                let d = daemon.lock().unwrap();
                                let mut ledger = d.ledger.lock().unwrap();
                                let applied =
                                    ledger.apply_revocation_events(&ctx.owner_pubkey, &events);
                                let self_rev = ledger
                                    .is_account_device_revoked(&ctx.device_id)
                                    .unwrap_or(false);
                                if self_rev {
                                    let _ = ledger.unbind_host_account();
                                }
                                let ids: Vec<String> = events
                                    .iter()
                                    .map(|e| e.revoked_device_id.clone())
                                    .collect();
                                let act_rev = active_device.as_deref().is_some_and(|dev| {
                                    applied.is_err()
                                        || ledger.is_account_device_revoked(dev).unwrap_or(true)
                                });
                                (applied, ids, act_rev, self_rev)
                            };
                            for id in revoked_ids {
                                authenticated_devices.remove(&id);
                                pending_nonces.remove(&id);
                                pending_account_keys.remove(&id);
                            }
                            match applied {
                                Ok(applied_seq) => {
                                    let ack = SignalMessage::RevocationAck { applied_seq };
                                    let _ = out_tx.send(serde_json::to_string(&ack)?).await;
                                }
                                Err(err) => {
                                    eprintln!("[openuu-hostd] revocation list rejected: {err}");
                                    socket = None;
                                }
                            }
                            if self_revoked || active_revoked {
                                teardown_active_session(
                                    &daemon,
                                    &mut active_peer_alive,
                                    &mut active_pc,
                                    &mut active_ctrl_dc,
                                    &mut active_device,
                                    &mut active_telemetry,
                                )
                                .await;
                            }
                            if self_revoked {
                                return Ok(());
                            }
                        }
                    }
                    SignalMessage::Error { code, .. } if code == "device_revoked" && account_ctx.is_some() => {
                        teardown_active_session(
                            &daemon,
                            &mut active_peer_alive,
                            &mut active_pc,
                            &mut active_ctrl_dc,
                            &mut active_device,
                            &mut active_telemetry,
                        )
                        .await;
                        unbind_local_host_account(&daemon);
                        return Ok(());
                    }
                    SignalMessage::PairRequest { host_id, device_id, device_name, platform, device_pubkey_b64, code_6digit } => {
                        if account_ctx.is_some() {
                            let err = SignalMessage::Error {
                                code: "account_mode_active".into(),
                                message: "legacy pairing is disabled in account mode".into(),
                                host_id: Some(host_id),
                                device_id: Some(device_id),
                            };
                            let _ = out_tx.send(serde_json::to_string(&err)?).await;
                            continue;
                        }
                        if host_id != effective_host_id { continue; }
                        let now = now_unix_secs();
                        let resp = {
                            let mut d = daemon.lock().unwrap();
                            let available = service.is_none() || (d.pairing_published && d.service_online
                                && d.require_permissions().is_ok()
                                && d.current_pairing.as_ref().is_some_and(|t| {
                                    t.expires_at_unix > now && t.host_id == host_id && t.signal_url == effective_signal_url
                                }));
                            let pk_bytes = STANDARD.decode(&device_pubkey_b64).unwrap_or_default();
                            let (approved, reason) = match device_verifying_key_from_bytes(&pk_bytes) {
                                _ if !available || device_id.starts_with("private:") => {
                                    (false, Some("pairing not active".into()))
                                }
                                Err(err) => (false, Some(err)),
                                Ok(_) => match &d.current_pairing {
                                    Some(tok) => match tok.verify_submission(&code_6digit, now) {
                                        Ok(()) => {
                                            let rec = TrustedDeviceRecord {
                                                device_id: trusted_id(&device_id),
                                                name: device_name,
                                                platform,
                                                pubkey_pem: pk_bytes,
                                                created_at: now,
                                                last_seen_at: now,
                                                revoked: false,
                                            };
                                            let write_res = d.ledger.lock().unwrap().upsert_trusted_device(&rec);
                                            match write_res {
                                                Ok(()) => {
                                                    d.current_pairing = None;
                                                    d.pairing_published = false;
                                                    (true, None)
                                                }
                                                Err(e) => (false, Some(format!("ledger write failed: {e}"))),
                                            }
                                        }
                                        Err(e) => (false, Some(e.to_string())),
                                    },
                                    None => (false, Some("pairing not active".into())),
                                },
                            };
                            SignalMessage::PairApprove {
                                host_id,
                                device_id,
                                approved,
                                host_pubkey_b64: host_pubkey_b64.clone(),
                                reason,
                            }
                        };
                        let _ = out_tx.send(serde_json::to_string(&resp)?).await;
                    }
                    SignalMessage::ConnectHello {
                        host_id,
                        device_id,
                        device_cert_json,
                        known_revocation_seq,
                        resume,
                    } => {
                        if host_id != effective_host_id { continue; }
                        if device_id.starts_with("private:") { continue; }
                        if resume {
                            resuming.insert(device_id.clone());
                        } else {
                            resuming.remove(&device_id);
                        }
                        if service.is_some() {
                            // A new control socket must prove its own challenge before sending an offer.
                            authenticated_devices.remove(&device_id);
                            pending_nonces.remove(&device_id);
                        }
                        // The service's answer is fetched while the controller is at its challenge, for
                        // an offer that comes after it. A kept answer is still good.
                        if !ice_cache.has_fresh(offer::now_unix()) {
                            offer::prefetch_ice(
                                &mut ice_cache,
                                account_ctx.as_ref(),
                                ice_client(&private_http),
                                (&effective_signal_url, &effective_host_id),
                            );
                        }
                        let mut msg = if let Some(ref mut ctx) = account_ctx {
                            if !ctx.snapshot_synced {
                                SignalMessage::Error {
                                    code: "host_syncing".into(),
                                    message: "host is still synchronizing revocations".into(),
                                    host_id: Some(host_id),
                                    device_id: Some(device_id),
                                }
                            } else {
                                let mut catchup_incomplete = false;
                                if let Some(req_seq) = known_revocation_seq {
                                    let local_seq = {
                                        let d = daemon.lock().unwrap();
                                        let ledger = d.ledger.lock().unwrap();
                                        ledger.max_revocation_seq().unwrap_or(0)
                                    };
                                    if req_seq > local_seq {
                                        let http_client = shared_http_client();
                                        let mut new_seq = local_seq;
                                        let mut self_revoked = false;
                                        let mut active_revoked = false;
                                        let mut pulled_ids = Vec::new();
                                        if let Err(HostAuthError::DeviceRevoked) =
                                            refresh_host_token_if_needed(
                                                http_client,
                                                ctx,
                                                &host_identity,
                                                false,
                                            )
                                            .await
                                        {
                                            teardown_active_session(
                                                &daemon,
                                                &mut active_peer_alive,
                                                &mut active_pc,
                                                &mut active_ctrl_dc,
                                                &mut active_device,
                                                &mut active_telemetry,
                                            )
                                            .await;
                                            unbind_local_host_account(&daemon);
                                            return Ok(());
                                        }
                                        if let Ok(mut rev_url) =
                                            signal_url_to_http(&ctx.signal_url, "/v2/revocations")
                                        {
                                            rev_url.set_query(Some(&format!("since_seq={local_seq}")));
                                            let mut resp_opt = http_client
                                                .get(rev_url.clone())
                                                .bearer_auth(&ctx.session_token)
                                                .send()
                                                .await
                                                .ok();
                                            if let Some(ref r) = resp_opt
                                                && r.status() == reqwest::StatusCode::UNAUTHORIZED
                                            {
                                                match refresh_host_token_if_needed(
                                                    http_client,
                                                    ctx,
                                                    &host_identity,
                                                    true,
                                                )
                                                .await
                                                {
                                                    Ok(()) => {
                                                        resp_opt = http_client
                                                            .get(rev_url)
                                                            .bearer_auth(&ctx.session_token)
                                                            .send()
                                                            .await
                                                            .ok();
                                                    }
                                                    Err(HostAuthError::DeviceRevoked) => {
                                                        teardown_active_session(
                                                            &daemon,
                                                            &mut active_peer_alive,
                                                            &mut active_pc,
                                                            &mut active_ctrl_dc,
                                                            &mut active_device,
                                                            &mut active_telemetry,
                                                        )
                                                        .await;
                                                        unbind_local_host_account(&daemon);
                                                        return Ok(());
                                                    }
                                                    Err(HostAuthError::Other(_)) => {}
                                                }
                                            }
                                            if let Some(resp) = resp_opt
                                                && resp.status().is_success()
                                                && let Ok(body) = resp.json::<Value>().await
                                                && let Ok(events) = serde_json::from_value::<
                                                    Vec<RevocationEvent>,
                                                >(
                                                    body["revocations"].clone()
                                                )
                                            {
                                                let d = daemon.lock().unwrap();
                                                let mut ledger = d.ledger.lock().unwrap();
                                                if let Ok(seq) = ledger
                                                    .apply_revocation_events(&ctx.owner_pubkey, &events)
                                                {
                                                    new_seq = seq;
                                                    pulled_ids = events
                                                        .iter()
                                                        .map(|e| e.revoked_device_id.clone())
                                                        .collect();
                                                    self_revoked = ledger
                                                        .is_account_device_revoked(&ctx.device_id)
                                                        .unwrap_or(false);
                                                    if self_revoked {
                                                        let _ = ledger.unbind_host_account();
                                                    }
                                                    active_revoked =
                                                        active_device.as_deref().is_some_and(|dev| {
                                                            ledger
                                                                .is_account_device_revoked(dev)
                                                                .unwrap_or(true)
                                                        });
                                                }
                                            }
                                        }
                                        for id in pulled_ids {
                                            authenticated_devices.remove(&id);
                                            pending_nonces.remove(&id);
                                            pending_account_keys.remove(&id);
                                        }
                                        if new_seq > local_seq {
                                            let ack = SignalMessage::RevocationAck {
                                                applied_seq: new_seq,
                                            };
                                            let _ = out_tx.send(serde_json::to_string(&ack)?).await;
                                        }
                                        if self_revoked || active_revoked {
                                            teardown_active_session(
                                                &daemon,
                                                &mut active_peer_alive,
                                                &mut active_pc,
                                                &mut active_ctrl_dc,
                                                &mut active_device,
                                                &mut active_telemetry,
                                            )
                                            .await;
                                        }
                                        if self_revoked {
                                            return Ok(());
                                        }
                                        if new_seq < req_seq {
                                            catchup_incomplete = true;
                                        }
                                    }
                                }
                                if catchup_incomplete {
                                    SignalMessage::Error {
                                        code: "host_syncing".into(),
                                        message: "host revocation catch-up incomplete".into(),
                                        host_id: Some(host_id),
                                        device_id: Some(device_id),
                                    }
                                } else {
                                let d = daemon.lock().unwrap();
                                let ledger = d.ledger.lock().unwrap();
                                let sharing_ok = ledger
                                    .get_host_account_binding()
                                    .ok()
                                    .flatten()
                                    .is_some_and(|b| b.sharing_enabled);
                                let revoked = ledger
                                    .is_account_device_revoked(&device_id)
                                    .unwrap_or(true);
                                if !sharing_ok {
                                    SignalMessage::Error {
                                        code: "sharing_disabled".into(),
                                        message: "remote sharing is currently paused on this Mac".into(),
                                        host_id: Some(host_id),
                                        device_id: Some(device_id),
                                    }
                                } else if revoked {
                                    SignalMessage::Error {
                                        code: "device_revoked".into(),
                                        message: "device has been revoked".into(),
                                        host_id: Some(host_id),
                                        device_id: Some(device_id),
                                    }
                                } else {
                                    match device_cert_json {
                                        None => SignalMessage::Error {
                                            code: "account_cert_required".into(),
                                            message: "account-bound host requires a signed DeviceCertificate".into(),
                                            host_id: Some(host_id),
                                            device_id: Some(device_id),
                                        },
                                        Some(ref cert_str) => {
                                            match serde_json::from_str::<DeviceCertificate>(cert_str) {
                                                Ok(cert)
                                                    if cert.device_id == device_id
                                                        && cert.capabilities.can_control
                                                        && cert.verify(&ctx.owner_pubkey).is_ok() =>
                                                {
                                                    let mut nonce = [0u8; 32];
                                                    rand::rngs::OsRng.fill_bytes(&mut nonce);
                                                    let host_sig = d.identity.sign_handshake_nonce(&nonce, &device_id);
                                                    pending_nonces.insert(device_id.clone(), (nonce, now_unix_secs() + 120));
                                                    pending_account_keys.insert(device_id.clone(), cert.device_pubkey);
                                                    SignalMessage::ConnectChallenge {
                                                        host_id,
                                                        device_id,
                                                        nonce_b64: STANDARD.encode(nonce),
                                                        host_pubkey_b64: host_pubkey_b64.clone(),
                                                        host_sig_b64: STANDARD.encode(host_sig),
                                                        resume: false,
                                                    }
                                                }
                                                _ => SignalMessage::Error {
                                                    code: "invalid_device_cert".into(),
                                                    message: "controller DeviceCertificate verification failed".into(),
                                                    host_id: Some(host_id),
                                                    device_id: Some(device_id),
                                                },
                                            }
                                        }
                                    }
                                }
                                }
                            }
                        } else {
                            let d = daemon.lock().unwrap();
                            let ledger = d.ledger.lock().unwrap();
                            let dev = ledger
                                .list_trusted_devices()
                                .unwrap_or_default()
                                .into_iter()
                                .find(|x| x.device_id == trusted_id(&device_id));
                            match dev {
                                Some(rec) if !rec.revoked => {
                                    let mut nonce = [0u8; 32];
                                    rand::rngs::OsRng.fill_bytes(&mut nonce);
                                    let host_sig = d.identity.sign_handshake_nonce(&nonce, &device_id);
                                    pending_nonces.insert(device_id.clone(), (nonce, now_unix_secs() + 120));
                                    SignalMessage::ConnectChallenge {
                                        host_id,
                                        device_id,
                                        nonce_b64: STANDARD.encode(nonce),
                                        host_pubkey_b64: host_pubkey_b64.clone(),
                                        host_sig_b64: STANDARD.encode(host_sig),
                                        resume: false,
                                    }
                                }
                                Some(_) => SignalMessage::Error {
                                    code: "device_revoked".into(),
                                    message: "device has been revoked".into(),
                                    host_id: Some(host_id),
                                    device_id: Some(device_id),
                                },
                                None => SignalMessage::Error {
                                    code: "unauthorized".into(),
                                    message: "device not paired".into(),
                                    host_id: Some(host_id),
                                    device_id: Some(device_id),
                                },
                            }
                        };
                        // Only a controller that could connect learns what became of its session.
                        let mut refusal = None;
                        if let SignalMessage::ConnectChallenge { host_id, device_id, resume: accepted, .. } = &mut msg {
                            let mut d = daemon.lock().unwrap();
                            let peer_open = active_peer_alive
                                .as_ref()
                                .is_some_and(|alive| alive.load(Ordering::SeqCst));
                            if !resume {
                                d.forget_ended_session(device_id);
                            } else if let Some(reason) = d.resume_refusal(device_id, peer_open) {
                                refusal = Some(resume_refused(host_id.clone(), device_id.clone(), reason));
                            } else {
                                *accepted = true;
                            }
                        }
                        if let Some(refusal) = refusal {
                            msg = refusal;
                        }
                        let _ = out_tx.send(serde_json::to_string(&msg)?).await;
                    }
                    SignalMessage::ConnectResponse { host_id, device_id, nonce_b64, device_sig_b64 } => {
                        if host_id != effective_host_id { continue; }
                        let now = now_unix_secs();
                        let auth_err = match pending_nonces.remove(&device_id) {
                            None => Some("missing challenge nonce".to_string()),
                            Some((_, exp)) if now > exp => {
                                pending_account_keys.remove(&device_id);
                                Some("challenge expired".to_string())
                            }
                            Some((expected_nonce, _)) => {
                                if account_ctx.is_some() {
                                    let key_opt = pending_account_keys.remove(&device_id);
                                    let (sharing_ok, revoked) = {
                                        let d = daemon.lock().unwrap();
                                        let ledger = d.ledger.lock().unwrap();
                                        let sh = ledger
                                            .get_host_account_binding()
                                            .ok()
                                            .flatten()
                                            .is_some_and(|b| b.sharing_enabled);
                                        let rv = ledger
                                            .is_account_device_revoked(&device_id)
                                            .unwrap_or(true);
                                        (sh, rv)
                                    };
                                    if !sharing_ok {
                                        Some("sharing disabled".into())
                                    } else if let Some(key) = key_opt {
                                        let nonce_bytes = STANDARD.decode(&nonce_b64).unwrap_or_default();
                                        let sig_bytes = STANDARD.decode(&device_sig_b64).unwrap_or_default();
                                        match <[u8; 32]>::try_from(nonce_bytes) {
                                            Ok(nonce_arr) => {
                                                let challenge = SignedChallenge {
                                                    device_id: device_id.clone(),
                                                    nonce: nonce_arr,
                                                    signature: sig_bytes,
                                                    issued_at_unix: now,
                                                };
                                                match verify_device_challenge(&key, &challenge, &expected_nonce, revoked) {
                                                    Ok(()) => {
                                                        authenticated_devices.insert(device_id.clone(), now + 300);
                                                        None
                                                    }
                                                    Err(e) => Some(e.to_string()),
                                                }
                                            }
                                            Err(_) => Some("invalid nonce bytes".into()),
                                        }
                                    } else {
                                        Some("missing verified device certificate".into())
                                    }
                                } else {
                                    let d = daemon.lock().unwrap();
                                    let ledger = d.ledger.lock().unwrap();
                                    let dev = ledger
                                        .list_trusted_devices()
                                        .unwrap_or_default()
                                        .into_iter()
                                        .find(|x| x.device_id == trusted_id(&device_id));
                                    match dev {
                                        None => Some("unknown device".into()),
                                        Some(rec) => match device_verifying_key_from_bytes(&rec.pubkey_pem) {
                                            Err(e) => Some(e),
                                            Ok(key) => {
                                                let nonce_bytes = STANDARD.decode(&nonce_b64).unwrap_or_default();
                                                let sig_bytes = STANDARD.decode(&device_sig_b64).unwrap_or_default();
                                                match <[u8; 32]>::try_from(nonce_bytes) {
                                                    Ok(nonce_arr) => {
                                                        let challenge = SignedChallenge {
                                                            device_id: device_id.clone(),
                                                            nonce: nonce_arr,
                                                            signature: sig_bytes,
                                                            issued_at_unix: now,
                                                        };
                                                        match verify_device_challenge(&key, &challenge, &expected_nonce, rec.revoked) {
                                                            Ok(()) => {
                                                                authenticated_devices.insert(device_id.clone(), now + 300);
                                                                None
                                                            }
                                                            Err(e) => Some(e.to_string()),
                                                        }
                                                    }
                                                    Err(_) => Some("invalid nonce bytes".into()),
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        };
                        if auth_err.is_none() && service.is_some() {
                            // A verified controller may be offered next: its readiness is checked now.
                            readiness.insert(
                                device_id.clone(),
                                offer::Readiness::start(Arc::clone(&daemon)),
                            );
                        }
                        if let Some(reason) = auth_err {
                            let err = SignalMessage::Error {
                                code: "auth_failed".into(),
                                message: reason,
                                host_id: Some(host_id),
                                device_id: Some(device_id),
                            };
                            let _ = out_tx.send(serde_json::to_string(&err)?).await;
                        }
                    }
                    SignalMessage::Offer { host_id, device_id, sdp } => {
                        if host_id != effective_host_id { continue; }
                        let now = now_unix_secs();
                        // One authenticated socket may retry with TURN after direct ICE fails.
                        let is_auth = authenticated_devices.get(&device_id).is_some_and(|&exp| now <= exp);
                        let blocked = controller_is_blocked(
                            &daemon.lock().unwrap(), &device_id, &trust_prefix, account_ctx.is_some(),
                        );
                        if !is_auth || blocked {
                            authenticated_devices.remove(&device_id);
                            let err = SignalMessage::Error {
                                code: "unauthorized".into(),
                                message: "device must pass ConnectChallenge before Offer".into(),
                                host_id: Some(host_id),
                                device_id: Some(device_id),
                            };
                            let _ = out_tx.send(serde_json::to_string(&err)?).await;
                            continue;
                        }
                        // The readiness and the ICE servers are asked for together. A readiness refused
                        // here is refused before the active peer is replaced.
                        let (ready, ice) = offer::ready_and_ice(
                            readiness.remove(&device_id),
                            service.is_some(),
                            &daemon,
                            offer::ice_for_offer(
                                &mut ice_cache,
                                account_ctx.as_mut(),
                                &host_identity,
                                ice_client(&private_http),
                                (&effective_signal_url, &effective_host_id),
                            ),
                        )
                        .await;
                        if let Err(reason) = ready {
                            let (code, message) = if matches!(reason, DaemonError::SessionLocked) {
                                ("host_locked", "请先在远端 Mac 上解锁，再重新连接")
                            } else {
                                ("host_permissions", "请在远端 Mac 开启屏幕录制和辅助功能")
                            };
                            authenticated_devices.remove(&device_id);
                            let err = SignalMessage::Error {
                                code: code.into(), message: message.into(),
                                host_id: Some(host_id), device_id: Some(device_id),
                            };
                            let _ = out_tx.send(serde_json::to_string(&err)?).await;
                            continue;
                        }
                        let ice_servers = match ice {
                            IceForOffer::Servers(servers) => servers,
                            IceForOffer::Revoked => {
                                teardown_active_session(
                                    &daemon,
                                    &mut active_peer_alive,
                                    &mut active_pc,
                                    &mut active_ctrl_dc,
                                    &mut active_device,
                                    &mut active_telemetry,
                                )
                                .await;
                                unbind_local_host_account(&daemon);
                                return Ok(());
                            }
                            IceForOffer::Failed(err) => {
                                let msg = SignalMessage::Error {
                                    code: "ice_config_failed".into(),
                                    message: err.to_string(),
                                    host_id: Some(host_id),
                                    device_id: Some(device_id),
                                };
                                let _ = out_tx.send(serde_json::to_string(&msg)?).await;
                                continue;
                            }
                        };

                        // Authorization may have changed while permissions or ICE were being fetched.
                        let peer_generation = {
                            let mut d = daemon.lock().unwrap();
                            let is_auth = authenticated_devices.get(&device_id)
                                .is_some_and(|&exp| now_unix_secs() <= exp);
                            let peer_open = active_peer_alive
                                .as_ref()
                                .is_some_and(|alive| alive.load(Ordering::SeqCst));
                            if !is_auth || controller_is_blocked(&d, &device_id, &trust_prefix, account_ctx.is_some()) {
                                Err(SignalMessage::Error {
                                    code: "unauthorized".into(),
                                    message: "device authorization changed during connection".into(),
                                    host_id: Some(host_id.clone()),
                                    device_id: Some(device_id.clone()),
                                })
                            } else if resuming.contains(&device_id)
                                && let Some(reason) = d.resume_refusal(&device_id, peer_open)
                            {
                                Err(resume_refused(host_id.clone(), device_id.clone(), reason))
                            } else {
                                if let Some(alive) = active_peer_alive.take() {
                                    alive.store(false, Ordering::SeqCst);
                                }
                                let generation = d.begin_peer()?;
                                d.give_session_to(&device_id);
                                Ok(generation)
                            }
                        };
                        let peer_generation = match peer_generation {
                            Ok(generation) => generation,
                            Err(err) => {
                                authenticated_devices.remove(&device_id);
                                let _ = out_tx.send(serde_json::to_string(&err)?).await;
                                continue;
                            }
                        };
                        if let Some(prev) = active_pc.take() {
                            if let Some(prev_dev) = active_device.take()
                                && prev_dev != device_id
                            {
                                let notice = SignalMessage::TakeoverNotice {
                                    host_id: host_id.clone(),
                                    new_device_id: device_id.clone(),
                                    target_device_id: Some(prev_dev),
                                };
                                let _ = out_tx.send(serde_json::to_string(&notice)?).await;
                                // That notice leaves only after this offer is answered. The old
                                // controller must hear before its channel closes, or it comes back.
                                let reason = EndReason::TakenOver;
                                tokio::spawn(close_with_reason(prev, active_ctrl_dc.take(), reason));
                            } else {
                                // Closing waits for the old peer's ICE and SCTP, which the answer does not.
                                close_peer(prev);
                            }
                        }

                        let peer_alive = Arc::new(AtomicBool::new(true));
                        let telemetry = Arc::new(MediaTelemetry::default());
                        let (pc, ctrl_dc, early) = accept_webrtc_offer(
                            sdp,
                            ice_servers,
                            OfferContext {
                                daemon: Arc::clone(&daemon),
                                bridge: Arc::clone(&bridge),
                                media_rx: media_tx.subscribe(),
                                host_id: host_id.clone(),
                                device_id: device_id.clone(),
                                out_tx: out_tx.clone(),
                                peer_alive: Arc::clone(&peer_alive),
                                peer_generation,
                                audio_enabled: Arc::clone(&audio_enabled),
                                telemetry: Arc::clone(&telemetry),
                            },
                        )
                        .await?;
                        let (changes_tx, changes_rx) = mpsc::unbounded_channel();
                        tokio::spawn(send_changes(
                            changes_rx,
                            Arc::clone(&ctrl_dc),
                            Arc::clone(&peer_alive),
                        ));
                        active_changes = Some(changes_tx);
                        report_waiting = Arc::new(AtomicBool::new(false));
                        taking = early;
                        active_pc = Some(pc);
                        active_peer_alive = Some(peer_alive);
                        active_telemetry = Some(telemetry);
                        active_ctrl_dc = Some(ctrl_dc);
                        active_device = Some(device_id.clone());
                        prev_frames = 0;
                        prev_bytes = 0;
                        last_tick_at = Instant::now();
                    }
                    SignalMessage::IceCandidate { host_id, device_id, candidate, sdp_mid, sdp_mline_index } => {
                        if host_id != effective_host_id { continue; }
                        if active_device.as_deref() == Some(device_id.as_str())
                            && let Some(pc) = &active_pc
                        {
                            let _ = pc
                                .add_ice_candidate(RTCIceCandidateInit {
                                    candidate,
                                    sdp_mid,
                                    sdp_mline_index,
                                    username_fragment: None,
                                })
                                .await;
                        }
                    }
                    SignalMessage::DeviceRenamed {
                        device_id,
                        display_name,
                    } => {
                        if let Some(ref mut ctx) = account_ctx
                            && ctx.device_id == device_id
                        {
                            {
                                let d = daemon.lock().unwrap();
                                let mut ledger = d.ledger.lock().unwrap();
                                let _ = ledger.update_host_display_name(&display_name);
                            }
                            ctx.last_synced_display_name = display_name;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn check_offer_readiness(daemon: Arc<Mutex<HostDaemon>>) -> Result<(), DaemonError> {
    let (bridge, generation) = {
        let d = daemon.lock().unwrap();
        (Arc::clone(&d.bridge), d.peer_generation)
    };
    let lock_screen = bridge.shows_lock_screen();
    let (permissions, desktop) = tokio::task::spawn_blocking(move || bridge.check_session_status())
        .await
        .map_err(|e| DaemonError::Bridge(e.to_string()))??;
    permissions.admit(lock_screen)?;
    let d = daemon.lock().unwrap();
    if !d.is_current_peer(generation) {
        return Err(DaemonError::Auth(
            "session changed while checking permissions".into(),
        ));
    }
    // A capture that ended at the lock screen was not stopped by anyone.
    if permissions.screen_locked || d.capture_may_have_ended_at_lock() {
        return Ok(());
    }
    d.check_desktop_capture(d.last_viewport.is_some(), desktop)
}

fn controller_is_blocked(
    daemon: &HostDaemon,
    device_id: &str,
    trust_prefix: &str,
    account_mode: bool,
) -> bool {
    let ledger = daemon.ledger.lock().unwrap();
    if account_mode {
        let sharing = ledger
            .get_host_account_binding()
            .ok()
            .flatten()
            .is_some_and(|binding| binding.sharing_enabled);
        !sharing || ledger.is_account_device_revoked(device_id).unwrap_or(true)
    } else {
        ledger
            .is_device_revoked(&format!("{trust_prefix}{device_id}"))
            .ok()
            .flatten()
            .unwrap_or(true)
    }
}

const APP_LIST_BATCH_SIZE: usize = 32;
const MAX_APP_NAME_BYTES: usize = 512;

fn app_list_responses(
    request_id: u64,
    result: Result<Vec<AppSummary>, DaemonError>,
) -> Vec<ControlMessage> {
    let apps = match result {
        Ok(apps) => apps,
        Err(_) => {
            return vec![ControlMessage::AppList {
                request_id,
                apps: Vec::new(),
                done: true,
                error: Some("无法获取应用列表".into()),
            }];
        }
    };
    let mut responses = Vec::new();
    let mut batch = Vec::with_capacity(APP_LIST_BATCH_SIZE);
    let mut omitted = false;
    for app in apps {
        if !is_valid_app_id(&app.app_id)
            || app.name.is_empty()
            || app.name.len() > MAX_APP_NAME_BYTES
            || app.name.chars().any(char::is_control)
        {
            omitted = true;
            continue;
        }
        if batch.len() == APP_LIST_BATCH_SIZE {
            responses.push(ControlMessage::AppList {
                request_id,
                apps: std::mem::take(&mut batch),
                done: false,
                error: None,
            });
        }
        batch.push(app);
    }
    responses.push(ControlMessage::AppList {
        request_id,
        apps: batch,
        done: true,
        error: omitted.then(|| "部分应用名称或标识无效，未显示".into()),
    });
    responses
}

fn window_list_response(result: Result<Vec<WindowSummary>, DaemonError>) -> ControlMessage {
    match result {
        Ok(windows) => ControlMessage::WindowList {
            windows,
            error: None,
        },
        // Never leak bridge internals to the controller, but always answer:
        // a silent host would leave the controller waiting for a frame that
        // never arrives.
        Err(_) => ControlMessage::WindowList {
            windows: Vec::new(),
            error: Some("无法获取窗口列表".into()),
        },
    }
}

fn process_app_control(
    daemon: &mut HostDaemon,
    controller_id: &str,
    message: ControlMessage,
    pair_supported: bool,
) -> Vec<ControlMessage> {
    match message {
        ControlMessage::OpenWindowPair {
            request_id,
            windows,
        } => {
            let error = if !pair_supported {
                Some("未协商第二路视频，请更新两端后重新连接".into())
            } else {
                daemon
                    .open_window_pair(controller_id, request_id, windows)
                    .err()
                    .map(|_| "双窗打开失败，请选择两个未最小化、非全屏的窗口".into())
            };
            vec![ControlMessage::WindowPairResult {
                request_id,
                opened: error.is_none(),
                error,
            }]
        }
        ControlMessage::CloseWindowPair { request_id } => {
            let error = daemon
                .close_window_pair(controller_id, request_id)
                .err()
                .map(|_| "未能恢复单窗，请重新连接".into());
            let mut replies = vec![ControlMessage::WindowPairResult {
                request_id,
                opened: false,
                error,
            }];
            replies.push(window_list_response(
                daemon.list_windows_for_controller(controller_id),
            ));
            replies
        }
        ControlMessage::PairInput {
            request_id,
            window_id,
            action,
        } => {
            if daemon
                .handle_pair_input(controller_id, request_id, window_id, &action)
                .is_err()
            {
                vec![ControlMessage::PairInputRejected {
                    request_id,
                    window_id,
                }]
            } else {
                Vec::new()
            }
        }
        ControlMessage::RequestApps { request_id } => {
            app_list_responses(request_id, daemon.list_apps_for_controller(controller_id))
        }
        ControlMessage::LaunchApp { request_id, app_id } => {
            let result = daemon.launch_app_for_controller(controller_id, &app_id);
            let (pid, error) = match result {
                Ok(pid) => (Some(pid), None),
                Err(_) => (None, Some("无法启动应用".into())),
            };
            vec![ControlMessage::AppLaunchResult {
                request_id,
                app_id,
                pid,
                error,
            }]
        }
        ControlMessage::RequestWindows => vec![window_list_response(
            daemon.list_windows_for_controller(controller_id),
        )],
        _ => Vec::new(),
    }
}

struct OfferContext {
    daemon: Arc<Mutex<HostDaemon>>,
    bridge: Arc<dyn crate::SystemBridge>,
    media_rx: broadcast::Receiver<MediaEvent>,
    host_id: String,
    device_id: String,
    out_tx: mpsc::Sender<String>,
    peer_alive: Arc<AtomicBool>,
    peer_generation: u64,
    audio_enabled: Arc<AtomicBool>,
    telemetry: Arc<MediaTelemetry>,
}

/// Returns the peer, its control channel once that opens, and the handshake that the offer carried, which is being taken.
async fn accept_webrtc_offer(
    offer_sdp: String,
    ice_servers: Vec<RTCIceServer>,
    ctx: OfferContext,
) -> anyhow::Result<(
    Arc<RTCPeerConnection>,
    Arc<Mutex<Option<Arc<webrtc::data_channel::RTCDataChannel>>>>,
    Option<Arc<Early>>,
)> {
    let OfferContext {
        daemon,
        bridge,
        mut media_rx,
        host_id,
        device_id,
        out_tx,
        peer_alive,
        peer_generation,
        audio_enabled,
        telemetry,
    } = ctx;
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
            capability: h264_codec.clone(),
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
            capability: opus_codec.clone(),
            payload_type: 111,
            ..Default::default()
        },
        RTPCodecType::Audio,
    )?;

    engine.register_header_extension(
        RTCRtpHeaderExtensionCapability {
            uri: play_at_once().uri().into_owned(),
        },
        RTPCodecType::Video,
        None,
    )?;

    let registry = register_default_interceptors(Registry::new(), &mut engine)?;
    let (settings, identity) = {
        let daemon = daemon.lock().unwrap();
        ((daemon.peer_settings)(), daemon.identity.clone())
    };
    let api = APIBuilder::new()
        .with_setting_engine(settings)
        .with_media_engine(engine)
        .with_interceptor_registry(registry)
        .build();
    let pc = Arc::new(
        api.new_peer_connection(RTCConfiguration {
            ice_servers,
            ice_transport_policy: RTCIceTransportPolicy::All,
            ..Default::default()
        })
        .await?,
    );

    let early = early::in_offer(&offer_sdp, &device_id).map(Early::new);
    let offer = RTCSessionDescription::offer(offer_sdp.clone())?;
    let remote = offer.unmarshal()?;
    let bundle = remote
        .attribute("group")
        .and_then(|group| group.strip_prefix("BUNDLE "));
    let pair_offered = remote
        .media_descriptions
        .iter()
        .filter(|m| {
            let bundled = m.attribute("bundle-only").is_some()
                && m.attribute("mid").flatten().is_some_and(|id| {
                    bundle.is_some_and(|ids| ids.split_whitespace().any(|mid| mid == id))
                });
            m.media_name.media == "video"
                && (m.media_name.port.value > 0 || bundled)
                && m.attribute("sendonly").is_none()
                && m.attribute("inactive").is_none()
        })
        .nth(1)
        .is_some();
    // All pictures of a session share what the link carries.
    let rate = Arc::new(Mutex::new(RateControl::new(Instant::now())));
    let screen = Arc::new(ScreenLink::default());
    let (mut video, video_sender) = VideoRtp::add(
        &pc,
        h264_codec.clone(),
        "video",
        "openuu",
        Arc::clone(&rate),
    )
    .await?;

    let audio_track = Arc::new(TrackLocalStaticRTP::new(
        opus_codec,
        "audio".into(),
        "openuu".into(),
    ));
    let _audio_sender = pc.add_track(Arc::clone(&audio_track) as _).await?;

    let (mut secondary, secondary_sender) = if pair_offered {
        let (id, stream) = ("video-secondary", "openuu-secondary");
        Some(VideoRtp::add(&pc, h264_codec, id, stream, Arc::clone(&rate)).await?)
    } else {
        None
    }
    .unzip();

    // Held until the answer is queued: a controller drops any candidate that arrives first.
    let (candidate_tx, mut candidates) = mpsc::unbounded_channel::<String>();
    let ice_host = host_id.clone();
    let ice_dev = device_id.clone();
    let ice_alive = Arc::clone(&peer_alive);
    pc.on_ice_candidate(Box::new(move |cand| {
        let tx = candidate_tx.clone();
        let h = ice_host.clone();
        let d = ice_dev.clone();
        let alive = Arc::clone(&ice_alive);
        Box::pin(async move {
            if !alive.load(Ordering::Acquire) {
                return;
            }
            if let Some(c) = cand
                && let Ok(json_cand) = c.to_json()
            {
                let msg = SignalMessage::IceCandidate {
                    host_id: h,
                    device_id: d,
                    candidate: json_cand.candidate,
                    sdp_mid: json_cand.sdp_mid,
                    sdp_mline_index: json_cand.sdp_mline_index,
                };
                if let Ok(s) = serde_json::to_string(&msg) {
                    let _ = tx.send(s);
                }
            }
        })
    }));

    pc.set_remote_description(offer).await?;
    let answer = pc.create_answer(None).await?;
    // A second m-line alone does not mean two H.264 senders were negotiated.
    let local = answer.unmarshal()?;
    let pair_supported = pair_offered
        && ["openuu video", "openuu-secondary video-secondary"]
            .iter()
            .all(|msid| {
                local.media_descriptions.iter().any(|m| {
                    m.media_name.media == "video"
                        && m.media_name.port.value > 0
                        && m.attribute("msid").flatten() == Some(*msid)
                        && (m.attribute("sendonly").is_some() || m.attribute("sendrecv").is_some())
                        && m.attributes.iter().any(|a| {
                            a.key == "rtpmap"
                                && a.value
                                    .as_deref()
                                    .is_some_and(|v| v.to_ascii_lowercase().contains(" h264/"))
                        })
                })
            });

    let ctrl_dc_slot: Arc<Mutex<Option<Arc<webrtc::data_channel::RTCDataChannel>>>> =
        Arc::new(Mutex::new(None));
    let ctrl_dc_register = Arc::clone(&ctrl_dc_slot);
    let daemon_dc = Arc::clone(&daemon);
    let alive_dc = Arc::clone(&peer_alive);
    let authenticated_dev = device_id.clone();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let shutdown_dc = shutdown_tx.clone();
    let bridge_dc = Arc::clone(&bridge);
    let screen_dc = Arc::clone(&screen);
    let early_dc = early.clone();
    // Set while an unlock from this controller is under way.
    let unlocking = Arc::new(AtomicBool::new(false));
    let unlocking_dc = Arc::clone(&unlocking);

    pc.on_data_channel(Box::new(move |dc| {
        let bridge = Arc::clone(&bridge_dc);
        let screen = Arc::clone(&screen_dc);
        let early = early_dc.clone();
        let daemon = Arc::clone(&daemon_dc);
        let alive = Arc::clone(&alive_dc);
        let ctrl_dc_register = Arc::clone(&ctrl_dc_register);
        let expected_dev = authenticated_dev.clone();
        let shutdown = shutdown_dc.clone();
        let unlocking = Arc::clone(&unlocking_dc);
        Box::pin(async move {
            let label = dc.label().to_string();
            if label == "screen" {
                screen
                    .attach(Arc::clone(&dc), Arc::clone(&bridge), Arc::clone(&alive))
                    .await;
            }
            if label == openuu_core::clipboard::CHANNEL {
                let gone = shutdown.subscribe();
                crate::clipboard::serve(dc, daemon, expected_dev, peer_generation, alive, gone);
                return;
            }
            if label == "control" {
                *ctrl_dc_register.lock().unwrap() = Some(Arc::clone(&dc));
                // Left, or SCTP died on a failed send: unlike a silent path, neither comes back.
                let (daemon, alive) = (Arc::clone(&daemon), Arc::clone(&alive));
                dc.on_close(Box::new(move || {
                    end_peer(&daemon, &alive, &shutdown, peer_generation);
                    Box::pin(async {})
                }));
            }
            // The channel keeps this handler: a strong link to either in it would keep both alive for ever.
            let screen = Arc::downgrade(&screen);
            let dc_reply = Arc::downgrade(&dc);
            dc.on_message(Box::new(move |msg| {
                let bridge = Arc::clone(&bridge);
                let daemon = Arc::clone(&daemon);
                let alive = Arc::clone(&alive);
                let dc_reply = dc_reply.upgrade();
                let expected_dev = expected_dev.clone();
                let label = label.clone();
                let screen = screen.clone();
                let early = early.clone();
                let unlocking = Arc::clone(&unlocking);
                Box::pin(async move {
                    let Some(dc_reply) = dc_reply else { return };
                    if !alive.load(Ordering::Acquire) {
                        return;
                    }
                    if label == "control" || label == "screen" {
                        if let Ok(ctrl) = ControlMessage::decode_checked(&msg.data) {
                            let received = matches!(
                                ctrl,
                                ControlMessage::ScreenAck { .. }
                                    | ControlMessage::ScreenResend { .. }
                                    | ControlMessage::ScreenRestart
                            );
                            // The controller opens "screen" for these alone, unordered: a lost one
                            // then holds back no key or click.
                            if label == "screen" && !received {
                                return;
                            }
                            if received || matches!(ctrl, ControlMessage::ScreenCodec { .. }) {
                                let current = {
                                    let d = daemon.lock().unwrap();
                                    alive.load(Ordering::Acquire)
                                        && d.is_current_peer(peer_generation)
                                        && d.active_controller_id.as_deref() == Some(expected_dev.as_str())
                                };
                                let result = match ctrl {
                                    _ if !current => Ok(()),
                                    ControlMessage::ScreenCodec { version } => {
                                        // Answered with the way the stream is read, and not at all when it is not.
                                        let Some(screen) = screen.upgrade() else {
                                            return;
                                        };
                                        let way = screen.agree(version);
                                        let result = bridge.set_screen_codec(way != Way::Video);
                                        if let Some(answer) = way.answer()
                                            && result.is_ok()
                                            && let Ok(json) = serde_json::to_vec(&ControlMessage::ScreenCodec { version: answer })
                                        {
                                            let _ = dc_reply.send(&json.into()).await;
                                        }
                                        result
                                    }
                                    ControlMessage::ScreenAck { seq } => bridge.screen_ack(seq),
                                    ControlMessage::ScreenResend { first, last } => bridge.screen_resend(first, last),
                                    ControlMessage::ScreenRestart => bridge.screen_restart(),
                                    _ => Ok(()),
                                };
                                if let Err(err) = result {
                                    eprintln!("[openuu-hostd] screen stream: {err}");
                                }
                                return;
                            }
                            if let ControlMessage::Unlock { password } = ctrl {
                                // A second unlock while one is under way is dropped.
                                if !unlocking.swap(true, Ordering::SeqCst) {
                                    let worker_daemon = Arc::clone(&daemon);
                                    let worker_alive = Arc::clone(&alive);
                                    let worker_device = expected_dev.clone();
                                    let worker_reply = Arc::clone(&dc_reply);
                                    let worker_unlocking = Arc::clone(&unlocking);
                                    tokio::spawn(async move {
                                        let entered = unlock_lock_screen(
                                            &worker_daemon,
                                            &worker_alive,
                                            peer_generation,
                                            &worker_device,
                                            &password.0,
                                            &worker_reply,
                                        )
                                        .await;
                                        worker_unlocking.store(false, Ordering::SeqCst);
                                        let answer = ControlMessage::UnlockTried { entered };
                                        send_heard(&worker_reply, Some(answer)).await;
                                    });
                                }
                                return;
                            }
                            if let ControlMessage::PrivacyScreen { enabled, .. } = ctrl {
                                let worker_daemon = Arc::clone(&daemon);
                                let worker_device = expected_dev.clone();
                                let worker_alive = Arc::clone(&alive);
                                // The bridge redraws the screens before it answers.
                                let reply = tokio::task::spawn_blocking(move || {
                                    let mut d = worker_daemon.lock().unwrap();
                                    (worker_alive.load(Ordering::Acquire) && d.is_current_peer(peer_generation))
                                        .then(|| d.set_privacy_screen(&worker_device, enabled))
                                        .flatten()
                                })
                                .await
                                .ok()
                                .flatten();
                                if let Some(reply) = reply
                                    && alive.load(Ordering::Acquire)
                                    && let Ok(json) = serde_json::to_vec(&reply)
                                {
                                    let _ = dc_reply.send(&json.into()).await;
                                }
                                return;
                            }
                            if matches!(
                                &ctrl,
                                ControlMessage::RequestApps { .. }
                                    | ControlMessage::LaunchApp { .. }
                                    | ControlMessage::RequestWindows
                                    | ControlMessage::OpenWindowPair { .. }
                                    | ControlMessage::CloseWindowPair { .. }
                                    | ControlMessage::PairInput { .. }
                            ) {
                                let worker_daemon = Arc::clone(&daemon);
                                let worker_device = expected_dev.clone();
                                let worker_alive = Arc::clone(&alive);
                                let responses = tokio::task::spawn_blocking(move || {
                                    let mut d = worker_daemon.lock().unwrap();
                                    if !worker_alive.load(Ordering::Acquire) || !d.is_current_peer(peer_generation) {
                                        return Vec::new();
                                    }
                                    process_app_control(&mut d, &worker_device, ctrl, pair_supported)
                                })
                                .await
                                .unwrap_or_default();
                                for response in responses {
                                    if !alive.load(Ordering::Acquire) {
                                        return;
                                    }
                                    let check_daemon = Arc::clone(&daemon);
                                    let check_device = expected_dev.clone();
                                    let authorized = tokio::task::spawn_blocking(move || {
                                        let d = check_daemon.lock().unwrap();
                                        d.is_current_peer(peer_generation)
                                            && d.require_current_controller(&check_device).is_ok()
                                    })
                                    .await
                                    .unwrap_or(false);
                                    if !authorized || !alive.load(Ordering::Acquire) {
                                        return;
                                    }
                                    if let Ok(json) = serde_json::to_vec(&response)
                                        && dc_reply.send(&json.into()).await.is_err()
                                    {
                                        return;
                                    }
                                }
                                return;
                            }
                            // The offer may have taken this handshake already: then the session is not started again.
                            let taken = match (&ctrl, &early) {
                                (ControlMessage::Handshake { .. }, Some(early)) => {
                                    early.outcome_for(&ctrl).await
                                }
                                _ => None,
                            };
                            let (reply_windows, replies) = {
                                let mut d = daemon.lock().unwrap();
                                if !alive.load(Ordering::Acquire) || !d.is_current_peer(peer_generation) {
                                    return;
                                }
                                match ctrl {
                                    ControlMessage::Handshake { device_id, platform, viewport } => {
                                        if device_id == expected_dev {
                                            let now = now_millis();
                                            let started = match taken {
                                                Some(Taken::Session) => Some(Ok(())),
                                                Some(Taken::Locked) => Some(Err(DaemonError::SessionLocked)),
                                                Some(Taken::Refused | Taken::Skipped) => None,
                                                None => Some(
                                                    d.handle_handshake(device_id, platform, viewport, now, true)
                                                        .map(|_| ()),
                                                ),
                                            };
                                            match started {
                                                Some(Ok(())) => {
                                                    let replies = d.on_peer_ready(now);
                                                    (d.visible_windows(), replies)
                                                }
                                                Some(Err(DaemonError::SessionLocked)) => {
                                                    (None, vec![ControlMessage::SessionLocked { locked: true, controllable: false }])
                                                }
                                                Some(Err(e)) => {
                                                    eprintln!("[openuu-hostd] handle_handshake failed: {e}");
                                                    (None, Vec::new())
                                                }
                                                None => (None, Vec::new()),
                                            }
                                        } else {
                                            (None, Vec::new())
                                        }
                                    }
                                    other => {
                                        if d.active_controller_id.as_deref() != Some(expected_dev.as_str()) {
                                            (None, Vec::new())
                                        } else {
                                            let result = d.handle_control_message(&other);
                                            // Refused as locked, it names no windows: the session state may not know yet.
                                            let names_windows = matches!(other, ControlMessage::SwitchWindow { .. } | ControlMessage::RestorePhysicalDisplay { .. })
                                                && !matches!(result, Err(DaemonError::SessionLocked));
                                            (names_windows.then(|| d.visible_windows()).flatten(), Vec::new())
                                        }
                                    }
                                }
                            };
                            // What the Mac is like comes before the list: a controller picks what to
                            // show from the list, and a locked Mac refuses that.
                            for reply in replies {
                                if let Ok(json) = serde_json::to_vec(&reply) {
                                    let _ = dc_reply.send(&json.into()).await;
                                }
                            }
                            if let Some(windows) = reply_windows
                                && let Ok(json) = serde_json::to_vec(&ControlMessage::WindowList {
                                    windows,
                                    error: None,
                                })
                            {
                                let _ = dc_reply.send(&json.into()).await;
                            }
                        }
                    } else if label == "pointer"
                        && let Ok(ptr_msg) = PointerMessage::decode_checked(&msg.data)
                    {
                        let mut d = daemon.lock().unwrap();
                        if alive.load(Ordering::Acquire)
                            && d.is_current_peer(peer_generation)
                            && d.active_controller_id.as_deref() == Some(expected_dev.as_str())
                        {
                            let _ = d.handle_pointer_message(&ptr_msg);
                        }
                    }
                })
            }));
        })
    }));

    let shutdown_early = shutdown_tx.clone();
    let daemon_early = Arc::clone(&daemon);
    let daemon_state = Arc::clone(&daemon);
    let alive_state = Arc::clone(&peer_alive);
    let bridge_state = Arc::clone(&bridge);
    // A first connection starts from a keyframe as an interrupted one does: nothing was shown yet.
    let interrupted = Arc::new(AtomicBool::new(true));
    pc.on_peer_connection_state_change(Box::new(move |state| {
        let daemon = Arc::clone(&daemon_state);
        let alive = Arc::clone(&alive_state);
        let bridge = Arc::clone(&bridge_state);
        let interrupted = Arc::clone(&interrupted);
        let shutdown_tx = shutdown_tx.clone();
        Box::pin(async move {
            match state {
                // ICE often recovers by itself: keep the peer and media, release what was held.
                RTCPeerConnectionState::Disconnected => {
                    interrupted.store(true, Ordering::SeqCst);
                    daemon
                        .lock()
                        .unwrap()
                        .release_held_input_for(peer_generation);
                }
                RTCPeerConnectionState::Connected => {
                    if interrupted.swap(false, Ordering::SeqCst) && alive.load(Ordering::SeqCst) {
                        // The picture lost frames that later ones build on.
                        tokio::task::spawn_blocking(move || bridge.request_keyframe());
                    }
                }
                RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                    end_peer(&daemon, &alive, &shutdown_tx, peer_generation);
                }
                _ => {}
            }
        })
    }));

    let alive_media = Arc::clone(&peer_alive);
    let media_control = Arc::clone(&ctrl_dc_slot);
    let media_bridge = Arc::clone(&bridge);
    let media_screen = Arc::clone(&screen);
    // The session's screen frames are sent in order by a task of their own, which ends with the session.
    let (screen_frames, screen_taken) = mpsc::unbounded_channel();
    tokio::spawn(screen_link::send_frames(
        Arc::clone(&screen),
        screen_taken,
        Arc::clone(&bridge),
        Arc::clone(&peer_alive),
        shutdown_rx.clone(),
        screen_link::Counts {
            telemetry: Arc::clone(&telemetry),
            rate: Arc::clone(&video.rate),
            ssrc: video.ssrc,
        },
    ));
    let mut media_ended = shutdown_rx.clone();
    tokio::spawn(async move {
        let mut opus = OpusPayloader;
        let mut a_seq = rand::random::<u16>();
        let mut last_a_pts: Option<i64> = None;
        let mut a_ts = 0u32;

        loop {
            if !alive_media.load(Ordering::Relaxed) {
                break;
            }
            let ev = tokio::select! {
                ev = media_rx.recv() => ev,
                _ = media_ended.wait_for(|done| *done) => break,
            };
            let ev = match ev {
                Ok(ev) => ev,
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    // The controller cannot notice frames dropped here, and later ones build on them.
                    let bridge = Arc::clone(&media_bridge);
                    tokio::task::spawn_blocking(move || bridge.request_keyframe());
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            };
            if !alive_media.load(Ordering::Relaxed) {
                break;
            }
            match ev {
                MediaEvent::VideoH264 { pts_us, annex_b } => {
                    video.write_frame(pts_us, annex_b, &telemetry).await;
                }
                MediaEvent::SecondaryH264 { pts_us, annex_b } => {
                    if let Some(track) = &mut secondary {
                        track.write_frame(pts_us, annex_b, &telemetry).await;
                    }
                }
                MediaEvent::Screen { pts_us, frame } => match media_screen.way() {
                    Way::Video => {}
                    Way::Track => video.write_screen(pts_us, frame, &telemetry).await,
                    // Taken by the screen task beside this loop, which must go on with the video and the audio meanwhile.
                    Way::Channel => screen_link::enqueue(&media_screen, &screen_frames, frame),
                },
                MediaEvent::AudioOpus {
                    pts_us,
                    opus: opus_pkt,
                } => {
                    if !audio_enabled.load(Ordering::Relaxed) {
                        continue;
                    }
                    let step = match last_a_pts {
                        Some(prev) => {
                            (((pts_us - prev).max(0) as u128 * 48_000) / 1_000_000) as u32
                        }
                        None => 960,
                    };
                    last_a_pts = Some(pts_us);
                    a_ts = a_ts.wrapping_add(step.max(1));
                    if let Ok(chunks) = opus.payload(1200, &opus_pkt.into()) {
                        for payload in chunks {
                            a_seq = a_seq.wrapping_add(1);
                            let pkt = Packet {
                                header: Header {
                                    version: 2,
                                    marker: true,
                                    payload_type: 111,
                                    sequence_number: a_seq,
                                    timestamp: a_ts,
                                    ssrc: 0x5253_0002,
                                    ..Default::default()
                                },
                                payload,
                            };
                            let _ = audio_track.write_rtp(&pkt).await;
                        }
                    }
                }
                MediaEvent::Error(_) => {
                    // A closed source window can terminate ScreenCaptureKit even
                    // while the control connection remains healthy.
                    let request = {
                        let mut d = daemon.lock().unwrap();
                        d.window_pair
                            .as_mut()
                            .filter(|p| p.generation == peer_generation)
                            .map(|p| {
                                p.focused = None;
                                ControlMessage::PairCaptureStopped {
                                    request_id: p.request_id,
                                }
                            })
                    };
                    let channel = media_control.lock().unwrap().clone();
                    if let (Some(request), Some(dc)) = (request, channel)
                        && let Ok(json) = serde_json::to_vec(&request)
                    {
                        let _ = dc.send(&json.into()).await;
                    }
                }
            }
        }
    });

    pc.set_local_description(answer).await?;
    // The capture may still hold what the last session ended with, and what was chosen in it.
    let fresh = Arc::clone(&bridge);
    let _ = tokio::task::spawn_blocking(move || {
        if let Err(err) = fresh.reset_video() {
            eprintln!("[openuu-hostd] reset_video failed: {err}");
        }
    })
    .await;
    let start = rate.lock().unwrap().bitrate();
    let _ = send_bitrate(&bridge, start).await;
    for sender in std::iter::once(video_sender).chain(secondary_sender) {
        spawn_video_rtcp_loop(
            sender,
            Arc::clone(&bridge),
            Arc::clone(&peer_alive),
            shutdown_rx.clone(),
            KEYFRAME_REQUEST_MIN_INTERVAL,
            Arc::clone(&rate),
        );
    }
    // The offer's handshake starts the capture now: the answer is not waited for, and candidates
    // follow the answer as they are found.
    if let Some(early) = &early {
        early::take_in_background(
            Arc::clone(early),
            early::Peer {
                daemon: daemon_early,
                generation: peer_generation,
                alive: Arc::clone(&peer_alive),
                shutdown: shutdown_early,
                pc: Arc::clone(&pc),
            },
        );
    }
    let sdp = pc
        .local_description()
        .await
        .map(|d| d.sdp)
        .unwrap_or_default();
    let sig = identity.sign_answer(&host_id, &device_id, &offer_sdp, &sdp);
    let answer = SignalMessage::Answer {
        host_id,
        device_id,
        sdp,
        answer_sig_b64: Some(STANDARD.encode(sig)),
    };
    let _ = out_tx.send(serde_json::to_string(&answer)?).await;
    tokio::spawn(async move {
        while let Some(candidate) = candidates.recv().await {
            if !peer_alive.load(Ordering::Acquire) || out_tx.send(candidate).await.is_err() {
                break;
            }
        }
    });
    Ok((pc, ctrl_dc_slot, early))
}

/// Ends a peer for good: its media stops and its session waits out the grace period.
fn end_peer(
    daemon: &Mutex<HostDaemon>,
    alive: &AtomicBool,
    shutdown: &watch::Sender<bool>,
    generation: u64,
) {
    let _ = shutdown.send(true);
    if alive.swap(false, Ordering::SeqCst) {
        let _ = daemon
            .lock()
            .unwrap()
            .on_peer_disconnected_for(generation, now_millis());
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::atomic::{AtomicI64, AtomicUsize};
    use webrtc::api::setting_engine::SettingEngine;
    use webrtc::ice::mdns::MulticastDnsMode;
    use webrtc::ice::network_type::NetworkType;

    use openuu_core::input::{DisplayRect, InjectedAction};
    use openuu_core::ledger::{LedgerStore, PlacedWindowRecord, SavedDisplayModeRecord};
    use openuu_core::virtual_display::DisplayModePlan;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
    use webrtc::rtcp::payload_feedbacks::full_intra_request::FirEntry;
    use webrtc::rtcp::receiver_report::ReceiverReport;
    use webrtc::rtcp::reception_report::ReceptionReport;
    use webrtc::rtcp::transport_feedbacks::transport_layer_nack::TransportLayerNack;
    use webrtc::rtp::extension::abs_send_time_extension::unix2ntp;
    use webrtc::rtp_transceiver::RTCRtpTransceiverInit;
    use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;

    use super::*;
    use crate::{BridgePermissions, SystemBridge, WindowSnapshot};
    use openuu_core::clipboard::{self, Clip};
    use std::path::Path;

    type StatusGate = (
        usize,
        std::sync::mpsc::Sender<()>,
        std::sync::mpsc::Receiver<()>,
    );

    struct PliTestBridge {
        keyframe_attempts: AtomicUsize,
        keyframe_requests: AtomicUsize,
        failures_remaining: AtomicUsize,
        status_checks: AtomicUsize,
        status_gate: Mutex<Option<StatusGate>>,
        /// How many of the next status checks report that the capture has stopped.
        stopped_answers: AtomicUsize,
        commits: Mutex<Vec<(u32, String)>>,
        injected: Mutex<Vec<InjectedAction>>,
        /// When each of them came, and whether it was for the lock screen alone.
        injected_at: Mutex<Vec<(Instant, bool)>>,
        bitrates: Mutex<Vec<u32>>,
        screen_codec: Mutex<Vec<bool>>,
        screen_acks: Mutex<Vec<u32>>,
        screen_resends: Mutex<Vec<(u32, u32)>>,
        screen_restarts: AtomicUsize,
        /// The frames the encoder keeps for sending again, as `openuu_screen` keeps them.
        kept_screen: Mutex<openuu_screen::Sent>,
        /// How long starting the capture takes, and when each start completed.
        start_delay: Mutex<Duration>,
        starts: Mutex<Vec<Instant>>,
        /// Holds the next start of the capture until the other end goes away, for half a minute at most: when tasks
        /// wait for it on every thread, a test has no clock left that would end it.
        start_gate: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        /// The lock screen cannot be shown: a locked Mac is then refused.
        no_lock_screen: AtomicBool,
        /// How long a status check takes, and how many times the capture was stopped.
        status_delay: Mutex<Duration>,
        /// Holds the next keyframe request until the other end sends or goes away.
        keyframe_gate: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        stops: AtomicUsize,
        resets: AtomicUsize,
        keep_awake: Mutex<Vec<bool>>,
        renewals: AtomicUsize,
        media_tx: Option<broadcast::Sender<MediaEvent>>,
        pts_us: Arc<AtomicI64>,
        locked: AtomicBool,
        clipboard: TextBoard,
    }

    impl PliTestBridge {
        /// The encoder makes `frame` and it is sent: it is kept for sending again.
        fn emit_screen(&self, frame: Vec<u8>) {
            self.kept_screen.lock().unwrap().keep(&frame);
            if let Some(tx) = &self.media_tx {
                let pts_us = self.pts_us.fetch_add(16_666, Ordering::Relaxed);
                let _ = tx.send(MediaEvent::Screen { pts_us, frame });
            }
        }

        fn new(media_tx: Option<broadcast::Sender<MediaEvent>>, pts_us: Arc<AtomicI64>) -> Self {
            Self {
                clipboard: TextBoard::default(),
                screen_codec: Mutex::new(Vec::new()),
                screen_acks: Mutex::new(Vec::new()),
                screen_resends: Mutex::new(Vec::new()),
                kept_screen: Mutex::new(openuu_screen::Sent::default()),
                start_delay: Mutex::new(Duration::ZERO),
                starts: Mutex::new(Vec::new()),
                start_gate: Mutex::new(None),
                no_lock_screen: AtomicBool::new(false),
                status_delay: Mutex::new(Duration::ZERO),
                keyframe_gate: Mutex::new(None),
                stops: AtomicUsize::new(0),
                screen_restarts: AtomicUsize::new(0),
                keyframe_attempts: AtomicUsize::new(0),
                keyframe_requests: AtomicUsize::new(0),
                failures_remaining: AtomicUsize::new(0),
                status_checks: AtomicUsize::new(0),
                status_gate: Mutex::new(None),
                stopped_answers: AtomicUsize::new(0),
                commits: Mutex::new(Vec::new()),
                injected: Mutex::default(),
                injected_at: Mutex::default(),
                bitrates: Mutex::new(Vec::new()),
                resets: AtomicUsize::new(0),
                keep_awake: Mutex::default(),
                renewals: AtomicUsize::new(0),
                media_tx,
                pts_us,
                locked: AtomicBool::new(false),
            }
        }
    }

    impl SystemBridge for PliTestBridge {
        fn check_permissions(&self) -> Result<BridgePermissions, DaemonError> {
            Ok(BridgePermissions {
                screen_recording: true,
                accessibility: true,
                screen_locked: self.locked.load(Ordering::SeqCst),
            })
        }
        fn shows_lock_screen(&self) -> bool {
            !self.no_lock_screen.load(Ordering::SeqCst)
        }
        fn syncs_clipboard(&self) -> bool {
            true
        }
        fn clipboard_count(&self) -> Result<i64, DaemonError> {
            Ok(self.clipboard.count())
        }
        fn clipboard_read(&self, directory: &Path) -> Result<Option<Clip>, DaemonError> {
            self.clipboard.read(directory).map_err(DaemonError::Bridge)
        }
        fn clipboard_write(&self, clip: &Clip, count: i64) -> Result<Option<i64>, DaemonError> {
            self.clipboard
                .write(clip, count)
                .map_err(DaemonError::Bridge)
        }
        fn set_privacy_screen(&self, enabled: bool) -> Result<bool, DaemonError> {
            Ok(enabled)
        }
        fn check_session_status(&self) -> Result<(BridgePermissions, Option<bool>), DaemonError> {
            let count = self.status_checks.fetch_add(1, Ordering::SeqCst) + 1;
            std::thread::sleep(*self.status_delay.lock().unwrap());
            let gate = {
                let mut gate = self.status_gate.lock().unwrap();
                if gate.as_ref().is_some_and(|(at, _, _)| *at == count) {
                    gate.take()
                } else {
                    None
                }
            };
            if let Some((_, started, release)) = gate {
                let _ = started.send(());
                let _ = release.recv_timeout(Duration::from_secs(5));
            }
            let stopped = self
                .stopped_answers
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok();
            Ok((self.check_permissions()?, Some(!stopped)))
        }
        fn list_display_modes(&self) -> Result<Vec<SavedDisplayModeRecord>, DaemonError> {
            Ok(vec![])
        }
        fn list_apps(&self) -> Result<Vec<crate::AppSummary>, DaemonError> {
            Ok(vec![])
        }
        fn launch_app(&self, _: &str) -> Result<i32, DaemonError> {
            Ok(1)
        }
        fn list_windows(&self, _: Option<u32>) -> Result<Vec<WindowSnapshot>, DaemonError> {
            Ok([11, 12]
                .map(|window_id| WindowSnapshot {
                    window_id,
                    pid: 77,
                    app_name: "Editor".into(),
                    title: window_id.to_string(),
                    x: 0.0,
                    y: 0.0,
                    width: 800.0,
                    height: 600.0,
                    was_fullscreen: false,
                    was_minimized: false,
                    is_on_virtual_display: false,
                })
                .into())
        }
        fn start_window_pair(&self, _: u32, _: &[crate::PairWindow; 2]) -> Result<(), DaemonError> {
            Ok(())
        }
        fn pair_input(
            &self,
            target: &crate::PairWindow,
            action: &crate::PairAction,
        ) -> Result<(), DaemonError> {
            if let crate::PairAction::Text { text } = action {
                self.commits
                    .lock()
                    .unwrap()
                    .push((target.window_id, text.clone()));
            }
            Ok(())
        }
        fn display_bounds(&self, _: u32) -> Result<DisplayRect, DaemonError> {
            Ok(DisplayRect {
                x: 0.0,
                y: 0.0,
                width: 1920.0,
                height: 1080.0,
            })
        }
        fn create_virtual_display(&self, _: &DisplayModePlan, _: &str) -> Result<u32, DaemonError> {
            Ok(1)
        }
        fn reshape_virtual_display(&self, _: u32, _: &DisplayModePlan) -> Result<(), DaemonError> {
            Ok(())
        }
        fn move_window(&self, _: i32, _: u32, _: u32, _: f64, _: i32) -> Result<bool, DaemonError> {
            Ok(true)
        }
        fn undo_font(&self, _: i32, _: u32, _: i32) -> Result<(), DaemonError> {
            Ok(())
        }
        fn restore_window(&self, _: &PlacedWindowRecord) -> Result<bool, DaemonError> {
            Ok(true)
        }
        fn restore_display_mode(&self, _: &SavedDisplayModeRecord) -> Result<bool, DaemonError> {
            Ok(true)
        }
        fn retire_virtual_display(&self, _: u32) -> Result<bool, DaemonError> {
            Ok(true)
        }
        fn inject_action(&self, action: &InjectedAction) -> Result<(), DaemonError> {
            self.injected.lock().unwrap().push(action.clone());
            self.injected_at
                .lock()
                .unwrap()
                .push((Instant::now(), false));
            Ok(())
        }
        fn inject_at_lock_screen(&self, action: &InjectedAction) -> Result<(), DaemonError> {
            self.injected.lock().unwrap().push(action.clone());
            self.injected_at
                .lock()
                .unwrap()
                .push((Instant::now(), true));
            Ok(())
        }
        fn start_media(&self, _: u32, _: u32, _: u32) -> Result<(), DaemonError> {
            let gate = self.start_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                let _ = gate.recv_timeout(Duration::from_secs(30));
            }
            let delay = *self.start_delay.lock().unwrap();
            std::thread::sleep(delay);
            self.starts.lock().unwrap().push(Instant::now());
            Ok(())
        }
        fn reconfigure_media(&self, _: u32, _: u32, _: u32) -> Result<(), DaemonError> {
            Ok(())
        }
        fn stop_media(&self) -> Result<(), DaemonError> {
            self.stops.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn request_keyframe(&self) -> Result<(), DaemonError> {
            self.keyframe_attempts.fetch_add(1, Ordering::SeqCst);
            let gate = self.keyframe_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                let _ = gate.recv();
            }
            if self
                .failures_remaining
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok()
            {
                return Err(DaemonError::Bridge("injected keyframe failure".into()));
            }
            self.keyframe_requests.fetch_add(1, Ordering::SeqCst);
            if let Some(tx) = &self.media_tx {
                let pts_us = self.pts_us.fetch_add(16_666, Ordering::Relaxed);
                // Minimal Annex-B IDR prefixed with SPS (0x67) + PPS (0x68).
                let annex_b = vec![
                    0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1f, 0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80, 0, 0,
                    0, 1, 0x65, 0x88, 0x84,
                ];
                let _ = tx.send(MediaEvent::VideoH264 { pts_us, annex_b });
            }
            Ok(())
        }
        fn set_clipboard(&self, _: &str) -> Result<(), DaemonError> {
            Ok(())
        }
        fn release_stuck_inputs_on_recovery(&self) -> Result<(), DaemonError> {
            Ok(())
        }
        fn reset_video(&self) -> Result<(), DaemonError> {
            self.resets.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn set_screen_codec(&self, enabled: bool) -> Result<(), DaemonError> {
            self.screen_codec.lock().unwrap().push(enabled);
            Ok(())
        }
        fn screen_ack(&self, seq: u32) -> Result<(), DaemonError> {
            self.screen_acks.lock().unwrap().push(seq);
            Ok(())
        }
        fn screen_resend(&self, first: u32, last: u32) -> Result<(), DaemonError> {
            self.screen_resends.lock().unwrap().push((first, last));
            // The encoder sends again what it kept of the range, as the bridge does.
            if let Some(tx) = &self.media_tx {
                let frames: Vec<Vec<u8>> = self
                    .kept_screen
                    .lock()
                    .unwrap()
                    .again(first, last)
                    .unwrap_or_default()
                    .into_iter()
                    .map(<[u8]>::to_vec)
                    .collect();
                for frame in frames {
                    let pts_us = self.pts_us.fetch_add(16_666, Ordering::Relaxed);
                    let _ = tx.send(MediaEvent::Screen { pts_us, frame });
                }
            }
            Ok(())
        }
        fn screen_restart(&self) -> Result<(), DaemonError> {
            self.screen_restarts.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn set_bitrate(&self, bits_per_second: u32) -> Result<(), DaemonError> {
            self.bitrates.lock().unwrap().push(bits_per_second);
            Ok(())
        }
        fn set_keep_awake(&self, enabled: bool) -> Result<(), DaemonError> {
            self.keep_awake.lock().unwrap().push(enabled);
            Ok(())
        }
        fn renew_keep_awake(&self) -> Result<(), DaemonError> {
            self.renewals.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn rtcp_requests_keyframe_matches_pli_and_fir_only() {
        let mut last_fir_seq = None;
        let pli: Vec<Box<dyn webrtc::rtcp::packet::Packet + Send + Sync>> =
            vec![Box::new(PictureLossIndication {
                sender_ssrc: 1,
                media_ssrc: 2,
            })];
        assert!(rtcp_requests_keyframe(&pli, Some(2), &last_fir_seq).0);
        // PLI targeting a different stream (e.g. audio in a compound RTCP
        // datagram) must not trigger a video keyframe.
        assert!(!rtcp_requests_keyframe(&pli, Some(99), &last_fir_seq).0);

        let fir_seq1: Vec<Box<dyn webrtc::rtcp::packet::Packet + Send + Sync>> =
            vec![Box::new(FullIntraRequest {
                sender_ssrc: 1,
                media_ssrc: 0,
                fir: vec![FirEntry {
                    ssrc: 2,
                    sequence_number: 1,
                }],
            })];
        assert_eq!(
            rtcp_requests_keyframe(&fir_seq1, Some(2), &last_fir_seq),
            (true, Some(1))
        );
        // Parsing must not consume the sequence: the caller commits it only
        // after the bridge acknowledges the request.
        assert_eq!(
            rtcp_requests_keyframe(&fir_seq1, Some(2), &last_fir_seq),
            (true, Some(1))
        );
        last_fir_seq = Some(1);
        // Duplicate RFC 5104 FIR sequence number must be deduplicated.
        assert_eq!(
            rtcp_requests_keyframe(&fir_seq1, Some(2), &last_fir_seq),
            (false, None)
        );
        // Wrong SSRC FIR entry must be ignored.
        assert_eq!(
            rtcp_requests_keyframe(&fir_seq1, Some(99), &last_fir_seq),
            (false, None)
        );

        let fir_seq2: Vec<Box<dyn webrtc::rtcp::packet::Packet + Send + Sync>> =
            vec![Box::new(FullIntraRequest {
                sender_ssrc: 1,
                media_ssrc: 0,
                fir: vec![FirEntry {
                    ssrc: 2,
                    sequence_number: 2,
                }],
            })];
        assert_eq!(
            rtcp_requests_keyframe(&fir_seq2, Some(2), &last_fir_seq),
            (true, Some(2))
        );

        let empty_fir: Vec<Box<dyn webrtc::rtcp::packet::Packet + Send + Sync>> =
            vec![Box::new(FullIntraRequest {
                sender_ssrc: 1,
                media_ssrc: 0,
                fir: vec![],
            })];
        assert_eq!(
            rtcp_requests_keyframe(&empty_fir, Some(2), &last_fir_seq),
            (false, None)
        );

        let other: Vec<Box<dyn webrtc::rtcp::packet::Packet + Send + Sync>> = vec![
            Box::new(ReceiverReport::default()),
            Box::new(TransportLayerNack::default()),
        ];
        assert_eq!(
            rtcp_requests_keyframe(&other, Some(2), &last_fir_seq),
            (false, None)
        );

        assert!(is_transient_rtcp_read_error(&webrtc::Error::Util(
            webrtc::util::Error::ErrBufferShort
        )));
        assert!(is_transient_rtcp_read_error(&webrtc::Error::Interceptor(
            webrtc::interceptor::Error::ErrShortBuffer
        )));
        // This is the conversion SrtpWriterFuture actually produces: webrtc
        // error -> interceptor error -> Util(Std(webrtc error)).
        let wrapped = webrtc::Error::from(webrtc::util::Error::ErrBufferShort);
        assert!(is_transient_rtcp_read_error(&webrtc::Error::from(
            webrtc::interceptor::Error::from(wrapped)
        )));
        let fatal = webrtc::Error::ErrClosedPipe;
        assert!(!is_transient_rtcp_read_error(&webrtc::Error::from(
            webrtc::interceptor::Error::from(fatal)
        )));
        assert!(!is_transient_rtcp_read_error(&webrtc::Error::ErrClosedPipe));
    }

    #[test]
    fn next_video_rtp_timestamp_stays_strictly_monotonic() {
        let mut last = None;
        let ts0 = next_video_rtp_timestamp(&mut last, 0, 100_000);
        assert_eq!(ts0, 0);
        let ts1 = next_video_rtp_timestamp(&mut last, ts0, 116_666);
        assert_eq!(ts1, 1_499);
        // Backward PTS (e.g. stream restart or live capture racing refeed) must
        // advance by at least 1 tick AND re-anchor so subsequent frames resume
        // normal pacing instead of sticking at 1 tick/frame.
        let ts2 = next_video_rtp_timestamp(&mut last, ts1, 10_000);
        assert_eq!(ts2, 1_500);
        assert_eq!(last, Some(10_000));
        // Duplicate PTS also advances by 1 tick.
        let ts3 = next_video_rtp_timestamp(&mut last, ts2, 10_000);
        assert_eq!(ts3, 1_501);
        // Next frame after re-anchor restores normal 16.666 ms (~1499 ticks) step.
        let ts4 = next_video_rtp_timestamp(&mut last, ts3, 26_666);
        assert_eq!(ts4, 1_501 + 1_499);
    }

    struct MediaPeers {
        host_pc: Arc<RTCPeerConnection>,
        host_ctrl: Arc<Mutex<Option<Arc<RTCDataChannel>>>>,
        client_pc: Arc<RTCPeerConnection>,
        peer_alive: Arc<AtomicBool>,
        bridge: Arc<PliTestBridge>,
        media_tx: broadcast::Sender<MediaEvent>,
        track_rx: mpsc::UnboundedReceiver<Arc<webrtc::track::track_remote::TrackRemote>>,
        daemon: Arc<Mutex<HostDaemon>>,
        ctrl_dc: Arc<webrtc::data_channel::RTCDataChannel>,
        replies:
            mpsc::UnboundedReceiver<Result<ControlMessage, openuu_core::protocol::ProtocolError>>,
        /// Taken already when a window pair was opened while connecting.
        opened: Option<tokio::sync::oneshot::Receiver<()>>,
        path: Option<FlakyPath>,
        telemetry: Arc<MediaTelemetry>,
        /// When the offer was made, and when the answer reached the controller.
        offered: Instant,
        answer_after: Duration,
        /// Whether the capture had started while the controller still held the answer.
        captured_before_answer: bool,
    }

    impl MediaPeers {
        /// The desktop handshake, after which this controller's input is accepted.
        async fn start_session(&mut self) -> anyhow::Result<()> {
            let alive = Arc::clone(&self.peer_alive);
            let alive = move || alive.load(Ordering::SeqCst);
            timeout(Duration::from_secs(30), self.opened.take().unwrap())
                .await
                .unwrap_or_else(|_| {
                    panic!("the control channel did not open (alive: {})", alive())
                })?;
            self.ctrl_dc.send_text(json!({"type":"handshake", "device_id":"dev-test", "platform":"mac_os",
                "viewport":{"width":1920, "height":1080, "scale":1, "orientation":"landscape", "virtual_display":false}
            }).to_string()).await?;
            let mut reply = timeout(Duration::from_secs(30), self.replies.recv())
                .await
                .unwrap_or_else(|_| panic!("no reply to the handshake (alive: {})", alive()));
            // A Mac that can be typed at on its lock screen says so before the list.
            if matches!(reply, Some(Ok(ControlMessage::TakesUnlock))) {
                reply = timeout(Duration::from_secs(30), self.replies.recv())
                    .await
                    .unwrap_or_else(|_| panic!("no reply to the handshake (alive: {})", alive()));
            }
            assert!(matches!(reply, Some(Ok(ControlMessage::WindowList { .. }))));
            Ok(())
        }

        async fn send(&self, message: ControlMessage) -> anyhow::Result<()> {
            self.ctrl_dc
                .send(&serde_json::to_vec(&message)?.into())
                .await?;
            Ok(())
        }

        async fn close(self) -> anyhow::Result<()> {
            self.peer_alive.store(false, Ordering::SeqCst);
            self.host_pc.close().await?;
            self.client_pc.close().await?;
            Ok(())
        }
    }

    async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
        timeout(Duration::from_secs(15), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
    }

    /// The only way between two peers: every packet passes here, and can be swallowed.
    struct FlakyPath {
        down: Arc<AtomicBool>,
        /// Where the host sends to reach the client, and the other way round.
        client_for_host: std::net::SocketAddr,
        host_for_client: std::net::SocketAddr,
    }

    impl FlakyPath {
        async fn between(
            host: std::net::SocketAddr,
            client: std::net::SocketAddr,
        ) -> anyhow::Result<Self> {
            let near_host = Arc::new(tokio::net::UdpSocket::bind("0.0.0.0:0").await?);
            let near_client = Arc::new(tokio::net::UdpSocket::bind("0.0.0.0:0").await?);
            let down = Arc::new(AtomicBool::new(false));
            let path = Self {
                down: Arc::clone(&down),
                client_for_host: (host.ip(), near_host.local_addr()?.port()).into(),
                host_for_client: (client.ip(), near_client.local_addr()?.port()).into(),
            };
            for (from, out, only, to) in [
                (
                    Arc::clone(&near_host),
                    Arc::clone(&near_client),
                    host,
                    client,
                ),
                (near_client, near_host, client, host),
            ] {
                let down = Arc::clone(&down);
                tokio::spawn(async move {
                    let mut buffer = vec![0u8; 65536];
                    while let Ok((len, source)) = from.recv_from(&mut buffer).await {
                        if source == only && !down.load(Ordering::SeqCst) {
                            let _ = out.send_to(&buffer[..len], to).await;
                        }
                    }
                });
            }
            Ok(path)
        }
    }

    /// A candidate whose source address survives: build machines can masquerade bridge interfaces.
    async fn direct_host_candidate(sdp: &str) -> anyhow::Result<std::net::SocketAddr> {
        let candidates = sdp
            .lines()
            .filter_map(|line| line.strip_prefix("a=candidate:"))
            .filter_map(|line| {
                let field: Vec<_> = line.split_whitespace().collect();
                (field[2].eq_ignore_ascii_case("udp") && field[7] == "host")
                    .then(|| format!("{}:{}", field[4], field[5]).parse().ok())?
            })
            .filter(std::net::SocketAddr::is_ipv4);
        for candidate in candidates {
            let from = tokio::net::UdpSocket::bind((candidate.ip(), 0)).await?;
            let into = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
            from.send_to(&[0], (candidate.ip(), into.local_addr()?.port()))
                .await?;
            let sent_from = from.local_addr()?;
            let seen = timeout(Duration::from_secs(1), into.recv_from(&mut [0])).await;
            if seen.is_ok_and(|seen| seen.is_ok_and(|(_, source)| source == sent_from)) {
                return Ok(candidate);
            }
        }
        anyhow::bail!("no IPv4 host candidate keeps its source address")
    }

    fn without_candidates(sdp: &str) -> String {
        sdp.split_inclusive('\n')
            .filter(|line| {
                !line.starts_with("a=candidate:") && !line.starts_with("a=end-of-candidates")
            })
            .collect()
    }

    fn only_candidate(addr: std::net::SocketAddr) -> RTCIceCandidateInit {
        RTCIceCandidateInit {
            candidate: format!(
                "candidate:1 1 udp 2130706431 {} {} typ host",
                addr.ip(),
                addr.port()
            ),
            sdp_mid: Some("0".into()),
            sdp_mline_index: Some(0),
            username_fragment: None,
        }
    }

    /// How a test controller connects to the host.
    #[derive(Default)]
    struct Connect {
        pair: bool,
        flaky: bool,
        /// The handshake the offer carries (contract C1).
        handshake: Option<ControlMessage>,
        /// Time spent on the signaling link, each way.
        link: Duration,
        /// Time the controller holds the answer before it applies it.
        hold_answer: Duration,
        /// The controller never applies the answer: it does not connect.
        no_answer: bool,
        /// The controller sends its handshake once its control channel opens, as the Mac does.
        shake: bool,
        /// The Mac is locked and its lock screen cannot be shown.
        locked: bool,
        /// The ICE servers the host is given.
        ice: Vec<RTCIceServer>,
        /// Time the capture takes to start.
        capture: Duration,
        /// The peers gather on loopback only, the host too, so that they touch no network of the machine.
        loopback: bool,
    }

    /// Loopback only, over IPv4 UDP and without multicast DNS, as the clipboard tests use: the peer gathers no address
    /// of the machine, and the host asks no router for a port.
    fn loopback_settings() -> SettingEngine {
        let mut settings = SettingEngine::default();
        settings.set_ice_multicast_dns_mode(MulticastDnsMode::Disabled);
        settings.set_include_loopback_candidate(true);
        settings.set_ip_filter(Box::new(|ip| ip == IpAddr::V4(Ipv4Addr::LOCALHOST)));
        settings.set_network_types(vec![NetworkType::Udp4]);
        settings
    }

    fn client_api(loopback: bool) -> anyhow::Result<webrtc::api::API> {
        // Build a client PeerConnection matching openuu-nsh-ext's H.264/Opus offer.
        let mut engine = MediaEngine::default();
        engine.register_codec(
            RTCRtpCodecParameters {
                capability: RTCRtpCodecCapability {
                    mime_type: "video/H264".into(),
                    clock_rate: 90_000,
                    sdp_fmtp_line:
                        "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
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
                },
                payload_type: 102,
                ..Default::default()
            },
            RTPCodecType::Video,
        )?;
        engine.register_codec(
            RTCRtpCodecParameters {
                capability: RTCRtpCodecCapability {
                    mime_type: "audio/opus".into(),
                    clock_rate: 48_000,
                    channels: 2,
                    sdp_fmtp_line: "minptime=10;useinbandfec=1".into(),
                    ..Default::default()
                },
                payload_type: 111,
                ..Default::default()
            },
            RTPCodecType::Audio,
        )?;
        engine.register_header_extension(
            RTCRtpHeaderExtensionCapability {
                uri: play_at_once().uri().into_owned(),
            },
            RTPCodecType::Video,
            None,
        )?;
        let registry = register_default_interceptors(Registry::new(), &mut engine)?;
        let settings = if loopback {
            loopback_settings()
        } else {
            SettingEngine::default()
        };
        Ok(APIBuilder::new()
            .with_setting_engine(settings)
            .with_media_engine(engine)
            .with_interceptor_registry(registry)
            .build())
    }

    /// The offer with the handshake in it, written as the Mac controller writes it (contract C1).
    fn with_handshake(sdp: &str, handshake: &ControlMessage) -> String {
        let line = format!(
            "a=openuu-handshake:{}\r\n",
            STANDARD.encode(serde_json::to_vec(handshake).unwrap())
        );
        sdp.split_inclusive('\n')
            .flat_map(|at| {
                let after = at.starts_with("t=").then(|| line.clone());
                std::iter::once(at.to_string()).chain(after)
            })
            .collect()
    }

    async fn connect_media_peers(pair: bool) -> anyhow::Result<MediaPeers> {
        connect_media_peers_over(pair, false).await
    }

    async fn connect_media_peers_over(pair: bool, flaky: bool) -> anyhow::Result<MediaPeers> {
        connect_with(Connect {
            pair,
            flaky,
            ..Default::default()
        })
        .await
    }

    /// The controller's side of a test connection, up to the answer it applies.
    struct ClientSide {
        pc: Arc<RTCPeerConnection>,
        ctrl_dc: Arc<webrtc::data_channel::RTCDataChannel>,
        opened: Option<tokio::sync::oneshot::Receiver<()>>,
        replies:
            mpsc::UnboundedReceiver<Result<ControlMessage, openuu_core::protocol::ProtocolError>>,
        track_rx: mpsc::UnboundedReceiver<Arc<webrtc::track::track_remote::TrackRemote>>,
    }

    /// The host's capture stub, which takes `capture` to start, and the daemon it serves.
    fn host_state(
        media_tx: &broadcast::Sender<MediaEvent>,
        capture: Duration,
        locked: bool,
    ) -> anyhow::Result<(Arc<PliTestBridge>, Arc<Mutex<HostDaemon>>)> {
        let pts_us = Arc::new(AtomicI64::new(10_000));
        let bridge = Arc::new(PliTestBridge::new(Some(media_tx.clone()), pts_us));
        *bridge.start_delay.lock().unwrap() = capture;
        bridge.locked.store(locked, Ordering::SeqCst);
        bridge.no_lock_screen.store(locked, Ordering::SeqCst);
        let daemon = Arc::new(Mutex::new(HostDaemon::new(
            LedgerStore::open_in_memory()?,
            HostIdentity::from_seed([7u8; 32]),
            Arc::clone(&bridge) as Arc<dyn SystemBridge>,
        )));
        Ok((bridge, daemon))
    }

    /// The controller's offer, with the handshake in it when one is given (contract C1). With
    /// `shake`, the controller sends its handshake once its control channel opens.
    async fn client_offer(
        pair: bool,
        shake: bool,
        handshake: Option<&ControlMessage>,
        loopback: bool,
    ) -> anyhow::Result<(String, ClientSide)> {
        let pc = Arc::new(
            client_api(loopback)?
                .new_peer_connection(RTCConfiguration::default())
                .await?,
        );
        for kind in [RTPCodecType::Video, RTPCodecType::Audio]
            .into_iter()
            .chain(pair.then_some(RTPCodecType::Video))
        {
            pc.add_transceiver_from_kind(
                kind,
                Some(RTCRtpTransceiverInit {
                    direction: RTCRtpTransceiverDirection::Recvonly,
                    send_encodings: Vec::new(),
                }),
            )
            .await?;
        }
        let ctrl_dc = pc.create_data_channel("control", None).await?;
        let (open_tx, opened) = tokio::sync::oneshot::channel();
        ctrl_dc.on_open(Box::new(move || {
            Box::pin(async move {
                let _ = open_tx.send(());
            })
        }));
        let (tx, replies) = mpsc::unbounded_channel();
        ctrl_dc.on_message(Box::new(move |msg| {
            let _ = tx.send(ControlMessage::decode_checked(&msg.data));
            Box::pin(async {})
        }));
        let (track_tx, track_rx) = mpsc::unbounded_channel();
        pc.on_track(Box::new(move |remote, _, _| {
            let tx = track_tx.clone();
            Box::pin(async move {
                if remote.kind() == RTPCodecType::Video {
                    let _ = tx.send(remote);
                }
            })
        }));

        let offer = pc.create_offer(None).await?;
        let mut client_gather = pc.gathering_complete_promise().await;
        pc.set_local_description(offer).await?;
        let _ = timeout(Duration::from_secs(8), client_gather.recv()).await;
        let offer_sdp = pc.local_description().await.unwrap().sdp;
        let sdp = match handshake {
            Some(handshake) => with_handshake(&offer_sdp, handshake),
            None => offer_sdp,
        };
        let opened = if shake {
            let channel = Arc::clone(&ctrl_dc);
            tokio::spawn(async move {
                let _ = opened.await;
                let hello = json!({"type":"handshake", "device_id":"dev-test", "platform":"mac_os",
                    "viewport":{"width":1920, "height":1080, "scale":1, "orientation":"landscape", "virtual_display":false}
                });
                let _ = channel.send_text(hello.to_string()).await;
            });
            None
        } else {
            Some(opened)
        };
        Ok((
            sdp,
            ClientSide {
                pc,
                ctrl_dc,
                opened,
                replies,
                track_rx,
            },
        ))
    }

    /// The host's answer, as it comes back on the signaling channel: signed for the `offer` that it took.
    async fn expect_answer(
        out_rx: &mut mpsc::Receiver<String>,
        host: &openuu_core::auth::PinnedHost,
        offer: &str,
    ) -> anyhow::Result<String> {
        let first = out_rx.recv().await.unwrap();
        let SignalMessage::Answer {
            host_id,
            device_id,
            sdp,
            answer_sig_b64: Some(sig),
        } = serde_json::from_str(&first)?
        else {
            panic!("expected a signed answer, got {first}");
        };
        host.verify_answer(&host_id, &device_id, offer, &sdp, &STANDARD.decode(sig)?)?;
        Ok(sdp)
    }

    /// The controller holds the answer for `hold` before it applies it; whether a capture had
    /// started by then is returned.
    async fn hold_the_answer(bridge: &PliTestBridge, hold: Duration, link: Duration) -> bool {
        let answered = Instant::now();
        let captured = timeout(hold, async {
            while bridge.starts.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .is_ok();
        tokio::time::sleep(hold.saturating_sub(answered.elapsed())).await;
        tokio::time::sleep(link).await;
        captured
    }

    /// The controller applies the answer, and the candidates of the path between the two when
    /// there is one. Otherwise the host's candidates follow the answer as they are found.
    async fn apply_answer(
        host_pc: &Arc<RTCPeerConnection>,
        client_pc: &Arc<RTCPeerConnection>,
        answer_sdp: String,
        client_addr: Option<std::net::SocketAddr>,
        pair: bool,
        mut out_rx: mpsc::Receiver<String>,
    ) -> anyhow::Result<Option<FlakyPath>> {
        let (answer_sdp, path) = match client_addr {
            Some(client_addr) => {
                let host_addr = direct_host_candidate(&answer_sdp).await?;
                let path = FlakyPath::between(host_addr, client_addr).await?;
                (without_candidates(&answer_sdp), Some(path))
            }
            None => (answer_sdp, None),
        };
        let answer = RTCSessionDescription::answer(answer_sdp)?;
        let sdp = answer.unmarshal()?;
        let videos: Vec<_> = sdp
            .media_descriptions
            .iter()
            .filter(|m| m.media_name.media == "video")
            .collect();
        assert_eq!(videos.len(), if pair { 2 } else { 1 });
        assert!(videos.iter().all(|m| m.attribute("sendonly").is_some()));
        assert_eq!(videos[0].attribute("msid"), Some(Some("openuu video")));
        if pair {
            assert_eq!(
                videos[1].attribute("msid"),
                Some(Some("openuu-secondary video-secondary"))
            );
        }
        client_pc.set_remote_description(answer).await?;
        if path.is_none() {
            // The controller adds the host's candidates as they follow the answer.
            let client = Arc::clone(client_pc);
            tokio::spawn(async move {
                while let Some(message) = out_rx.recv().await {
                    if let Ok(SignalMessage::IceCandidate {
                        candidate,
                        sdp_mid,
                        sdp_mline_index,
                        ..
                    }) = serde_json::from_str(&message)
                    {
                        let _ = client
                            .add_ice_candidate(RTCIceCandidateInit {
                                candidate,
                                sdp_mid,
                                sdp_mline_index,
                                username_fragment: None,
                            })
                            .await;
                    }
                }
            });
        }
        if let Some(path) = &path {
            host_pc
                .add_ice_candidate(only_candidate(path.client_for_host))
                .await?;
            client_pc
                .add_ice_candidate(only_candidate(path.host_for_client))
                .await?;
        }
        Ok(path)
    }

    /// The iPad's wire shape, over the actual ordered channel: a window pair opened, and input
    /// typed into it. Both windows belong to the same PID, so PID-only routing would fail.
    async fn pair_windows(client: &mut ClientSide, bridge: &PliTestBridge) -> anyhow::Result<()> {
        let opened = client.opened.take().unwrap();
        let (ctrl_dc, replies) = (&client.ctrl_dc, &mut client.replies);
        timeout(Duration::from_secs(8), async {
            opened.await?;
            ctrl_dc.send_text(json!({"type":"handshake", "device_id":"dev-test", "platform":"ipad_os",
                "viewport":{"width":2388, "height":1668, "scale":2, "orientation":"landscape", "virtual_display":true}
            }).to_string()).await?;
            assert!(matches!(replies.recv().await, Some(Ok(ControlMessage::TakesUnlock))));
            assert!(matches!(replies.recv().await, Some(Ok(ControlMessage::WindowList { .. }))));
            let windows = [11, 12].map(|id| json!({"pid":77, "window_id":id, "width":590, "height":740}));
            ctrl_dc.send_text(json!({"type":"open_window_pair", "request_id":9, "windows":windows}).to_string()).await?;
            let reply = replies.recv().await.unwrap()?;
            assert_eq!(reply, ControlMessage::WindowPairResult { request_id:9, opened:true, error:None });
            let tap = json!({"type":"tap", "x":0.5, "y":0.5, "button":"left"});
            let text = json!({"type":"text", "text":"你好"});
            for (id, action) in [(11, &tap), (11, &text), (12, &tap), (11, &text)] {
                ctrl_dc.send_text(json!({"type":"pair_input", "request_id":9, "window_id":id, "action":action}).to_string()).await?;
            }
            assert_eq!(replies.recv().await.unwrap()?, ControlMessage::PairInputRejected {request_id:9, window_id:11});
            assert_eq!(*bridge.commits.lock().unwrap(), [(11,"你好".to_owned())]);
            Ok::<(),anyhow::Error>(())
        }).await??;
        Ok(())
    }

    async fn connect_with(options: Connect) -> anyhow::Result<MediaPeers> {
        let Connect {
            pair,
            flaky,
            handshake,
            link,
            hold_answer,
            no_answer,
            shake,
            locked,
            ice,
            capture,
            loopback,
        } = options;
        let (media_tx, _) = broadcast::channel::<MediaEvent>(64);
        let (bridge, daemon) = host_state(&media_tx, capture, locked)?;
        if loopback {
            daemon.lock().unwrap().peer_settings = loopback_settings;
        }
        let (out_tx, mut out_rx) = mpsc::channel::<String>(32);
        let peer_alive = Arc::new(AtomicBool::new(true));
        let audio_enabled = Arc::new(AtomicBool::new(false));
        let telemetry = Arc::new(MediaTelemetry::default());

        let (offer_sdp, mut client) =
            client_offer(pair, shake, handshake.as_ref(), loopback).await?;
        let client_addr = match flaky {
            true => Some(direct_host_candidate(&offer_sdp).await?),
            false => None,
        };
        // Without candidates when the path is flaky: they come once it stands between the two.
        let offer_sdp = match flaky {
            true => without_candidates(&offer_sdp),
            false => offer_sdp,
        };
        let identity = daemon.lock().unwrap().identity.pinned();
        let offered = Instant::now();
        tokio::time::sleep(link).await;
        let (host_pc, host_ctrl, _) = accept_webrtc_offer(
            offer_sdp.clone(),
            ice,
            OfferContext {
                daemon: Arc::clone(&daemon),
                peer_generation: 0,
                bridge: Arc::clone(&bridge) as Arc<dyn SystemBridge>,
                media_rx: media_tx.subscribe(),
                host_id: "host-test".into(),
                device_id: "dev-test".into(),
                out_tx,
                peer_alive: Arc::clone(&peer_alive),
                audio_enabled,
                telemetry: Arc::clone(&telemetry),
            },
        )
        .await?;
        let answer_sdp = expect_answer(&mut out_rx, &identity, &offer_sdp).await?;
        let captured_before_answer = hold_the_answer(&bridge, hold_answer, link).await;
        let answer_after = offered.elapsed();
        let path = match no_answer {
            // The controller never applies the answer, so nothing of its connection is made.
            true => None,
            false => {
                let path =
                    apply_answer(&host_pc, &client.pc, answer_sdp, client_addr, pair, out_rx)
                        .await?;
                if pair {
                    pair_windows(&mut client, &bridge).await?;
                }
                path
            }
        };
        Ok(MediaPeers {
            host_pc,
            host_ctrl,
            client_pc: client.pc,
            peer_alive,
            bridge,
            media_tx,
            track_rx: client.track_rx,
            daemon,
            ctrl_dc: client.ctrl_dc,
            replies: client.replies,
            opened: client.opened,
            path,
            telemetry,
            offered,
            answer_after,
            captured_before_answer,
        })
    }

    #[tokio::test]
    async fn the_screen_stream_reaches_a_controller_that_reads_it_and_its_acks_return()
    -> anyhow::Result<()> {
        let mut peers = connect_media_peers(false).await?;
        peers.start_session().await?;
        let codec = ControlMessage::ScreenCodec {
            version: openuu_screen::EXCHANGE,
        };
        peers.send(codec.clone()).await?;
        let bridge = Arc::clone(&peers.bridge);
        eventually("the bridge sends the screen stream", || {
            bridge.screen_codec.lock().unwrap().as_slice() == [true]
        })
        .await;
        // The controller may count on lost frames being sent again.
        let answer = timeout(Duration::from_secs(15), peers.replies.recv()).await?;
        assert_eq!(answer, Some(Ok(codec)));

        let mut encoder = openuu_screen::Encoder::new(96, 64);
        let picture: Vec<u8> = (0..96 * 64 * 4u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        let frame = encoder
            .encode(&picture, 96 * 4, usize::MAX)
            .expect("a frame")
            .data
            .to_vec();
        // The track is announced with its first packet, so frames go out until it is.
        let remote = timeout(Duration::from_secs(15), async {
            loop {
                let pts_us = peers.bridge.pts_us.fetch_add(16_666, Ordering::Relaxed);
                let _ = peers.media_tx.send(MediaEvent::Screen {
                    pts_us,
                    frame: frame.clone(),
                });
                tokio::select! {
                    Some(track) = peers.track_rx.recv() => break track,
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            }
        })
        .await?;
        let received = timeout(Duration::from_secs(10), async {
            let mut pieces: Vec<bytes::Bytes> = Vec::new();
            let mut timestamp = None;
            loop {
                let (packet, _) = remote.read_rtp().await?;
                if !openuu_screen::rtp::is_screen(&packet.payload) {
                    continue;
                }
                if timestamp != Some(packet.header.timestamp) {
                    pieces.clear();
                    timestamp = Some(packet.header.timestamp);
                }
                pieces.push(packet.payload);
                if packet.header.marker
                    && let Some(frame) = openuu_screen::rtp::assemble(&pieces)
                {
                    break Ok::<_, webrtc::Error>(frame);
                }
            }
        })
        .await??;
        assert_eq!(received, frame);
        let mut decoder = openuu_screen::Decoder::default();
        let shown = decoder.decode(&received).expect("decodes");
        assert!(shown.complete);
        peers
            .send(ControlMessage::ScreenAck { seq: shown.seq })
            .await?;
        eventually("the bridge hears the acknowledgement", || {
            bridge.screen_acks.lock().unwrap().contains(&shown.seq)
        })
        .await;
        peers.close().await
    }

    #[tokio::test]
    async fn a_controller_that_does_not_ask_again_for_lost_frames_gets_video_only()
    -> anyhow::Result<()> {
        let mut peers = connect_media_peers(false).await?;
        peers.start_session().await?;
        peers
            .send(ControlMessage::ScreenCodec {
                version: openuu_screen::VERSION,
            })
            .await?;
        // Messages are taken in order: were the first answered, that would come before the list.
        peers.send(ControlMessage::RequestWindows).await?;
        let answer = timeout(Duration::from_secs(15), peers.replies.recv()).await?;
        assert!(
            matches!(answer, Some(Ok(ControlMessage::WindowList { .. }))),
            "{answer:?}"
        );
        assert_eq!(*peers.bridge.screen_codec.lock().unwrap(), [false]);
        peers.close().await
    }

    #[tokio::test]
    async fn what_a_controller_lacks_of_the_screen_stream_is_asked_of_the_bridge()
    -> anyhow::Result<()> {
        let mut peers = connect_media_peers(false).await?;
        peers.start_session().await?;
        let bridge = Arc::clone(&peers.bridge);
        let resend = ControlMessage::ScreenResend { first: 7, last: 9 };
        peers.send(resend.clone()).await?;
        peers.send(ControlMessage::ScreenRestart).await?;
        eventually("the bridge starts the stream over", || {
            bridge.screen_restarts.load(Ordering::SeqCst) == 1
        })
        .await;
        assert_eq!(*bridge.screen_resends.lock().unwrap(), [(7, 9)]);

        // Another peer took over: the stream is its own now.
        peers.daemon.lock().unwrap().begin_peer()?;
        peers.send(resend).await?;
        peers.send(ControlMessage::ScreenRestart).await?;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(*bridge.screen_resends.lock().unwrap(), [(7, 9)]);
        assert_eq!(bridge.screen_restarts.load(Ordering::SeqCst), 1);
        peers.close().await
    }

    #[tokio::test]
    async fn the_screen_channel_takes_what_was_received_and_nothing_else() -> anyhow::Result<()> {
        let mut peers = connect_media_peers(false).await?;
        peers.start_session().await?;
        let channel = peers
            .client_pc
            .create_data_channel(
                "screen",
                Some(RTCDataChannelInit {
                    ordered: Some(false),
                    ..Default::default()
                }),
            )
            .await?;
        let (open_tx, opened) = tokio::sync::oneshot::channel();
        channel.on_open(Box::new(move || {
            Box::pin(async move {
                let _ = open_tx.send(());
            })
        }));
        timeout(Duration::from_secs(30), opened).await??;
        for message in [
            ControlMessage::ScreenCodec {
                version: openuu_screen::EXCHANGE,
            },
            ControlMessage::TextCommit { text: "pw".into() },
            ControlMessage::ScreenAck { seq: 5 },
            ControlMessage::ScreenResend { first: 7, last: 9 },
            ControlMessage::ScreenRestart,
        ] {
            channel.send(&serde_json::to_vec(&message)?.into()).await?;
        }
        let bridge = Arc::clone(&peers.bridge);
        eventually("the bridge hears what was received", || {
            *bridge.screen_acks.lock().unwrap() == [5]
                && *bridge.screen_resends.lock().unwrap() == [(7, 9)]
                && bridge.screen_restarts.load(Ordering::SeqCst) == 1
        })
        .await;
        assert!(bridge.screen_codec.lock().unwrap().is_empty());
        assert!(bridge.injected.lock().unwrap().is_empty());
        peers.close().await
    }

    #[tokio::test]
    async fn accept_webrtc_offer_forwards_pli_to_bridge_emits_idr_and_throttles()
    -> anyhow::Result<()> {
        let MediaPeers {
            host_pc,
            client_pc,
            peer_alive,
            bridge,
            media_tx,
            mut track_rx,
            ..
        } = connect_media_peers(false).await?;
        let pts_us = &bridge.pts_us;

        // Drive initial P-frames until the client learns the remote video track and SSRC.
        let remote_video = timeout(Duration::from_secs(15), async {
            loop {
                let frame_pts = pts_us.fetch_add(16_666, Ordering::Relaxed);
                let _ = media_tx.send(MediaEvent::VideoH264 {
                    pts_us: frame_pts,
                    annex_b: vec![0, 0, 0, 1, 0x61, 1, 2, 3],
                });
                tokio::select! {
                    Some(track) = track_rx.recv() => break track,
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            }
        })
        .await?;

        let media_ssrc = remote_video.ssrc();
        // The connection's own keyframe is counted, and drained: the IDR read after the PLI must be
        // the answer to that PLI, not the keyframe the connection began with.
        let asked = first_keyframe_requests(&bridge).await;
        while timeout(Duration::from_millis(300), remote_video.read_rtp())
            .await
            .is_ok_and(|read| read.is_ok())
        {}
        // Send PLI from the client over the live WebRTC connection.
        let first_pli_sent = Instant::now();
        client_pc
            .write_rtcp(&[Box::new(PictureLossIndication {
                sender_ssrc: 42,
                media_ssrc,
            })])
            .await?;

        // Client must receive the IDR NAL (SPS=7 or IDR=5) emitted in response
        // to PLI, with a strictly advancing RTP timestamp relative to prior P-frames.
        let mut last_p_ts: Option<u32> = None;
        let idr_ts = timeout(Duration::from_secs(10), async {
            loop {
                let (pkt, _) = remote_video.read_rtp().await?;
                if let Some(&first) = pkt.payload.first() {
                    let nal_type = first & 0x1F;
                    if nal_type == 7 || nal_type == 5 {
                        break Ok::<u32, webrtc::Error>(pkt.header.timestamp);
                    }
                    if nal_type == 1 {
                        last_p_ts = Some(pkt.header.timestamp);
                    }
                }
            }
        })
        .await??;
        if let Some(prev_ts) = last_p_ts {
            assert_ne!(idr_ts, prev_ts, "IDR must not reuse prior P-frame RTP ts");
        }
        assert_eq!(bridge.keyframe_requests.load(Ordering::SeqCst), asked + 1);

        // A burst of PLIs within KEYFRAME_REQUEST_MIN_INTERVAL must be throttled.
        for _ in 0..4 {
            client_pc
                .write_rtcp(&[Box::new(PictureLossIndication {
                    sender_ssrc: 42,
                    media_ssrc,
                })])
                .await?;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
        let burst_count = bridge.keyframe_requests.load(Ordering::SeqCst);
        if first_pli_sent.elapsed() < KEYFRAME_REQUEST_MIN_INTERVAL {
            assert_eq!(burst_count, asked + 1);
        } else {
            assert!(
                burst_count < asked + 5,
                "4-PLI burst must be throttled, got {} more",
                burst_count - asked
            );
        }

        // Once the throttle window passes, another PLI must go through.
        tokio::time::sleep(KEYFRAME_REQUEST_MIN_INTERVAL + Duration::from_millis(20)).await;
        let before_followup = bridge.keyframe_requests.load(Ordering::SeqCst);
        client_pc
            .write_rtcp(&[Box::new(PictureLossIndication {
                sender_ssrc: 42,
                media_ssrc,
            })])
            .await?;
        timeout(Duration::from_secs(5), async {
            while bridge.keyframe_requests.load(Ordering::SeqCst) <= before_followup {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        assert_eq!(
            bridge.keyframe_requests.load(Ordering::SeqCst),
            before_followup + 1
        );

        peer_alive.store(false, Ordering::SeqCst);
        host_pc.close().await?;
        client_pc.close().await?;
        Ok(())
    }

    /// Sends pictures until the controller has its video track.
    /// Waits until the connection has asked for its first keyframe, and returns how many keyframe
    /// requests there were by then.
    async fn first_keyframe_requests(bridge: &PliTestBridge) -> usize {
        eventually("the connection asks for its first keyframe", || {
            bridge.keyframe_requests.load(Ordering::SeqCst) >= 1
        })
        .await;
        bridge.keyframe_requests.load(Ordering::SeqCst)
    }

    /// The next packet of the picture `[0x61, tag]` on a track: a keyframe of the connection may
    /// come before it.
    async fn next_picture(
        track: &webrtc::track::track_remote::TrackRemote,
        tag: u8,
    ) -> anyhow::Result<Packet> {
        loop {
            let (packet, _) = track.read_rtp().await?;
            if packet.payload.as_ref() == [0x61, tag] {
                return Ok(packet);
            }
        }
    }

    /// Sends pictures until the controller has its video track.
    async fn first_video_track(
        peers: &mut MediaPeers,
    ) -> anyhow::Result<Arc<webrtc::track::track_remote::TrackRemote>> {
        let track = timeout(Duration::from_secs(15), async {
            loop {
                let _ = peers.media_tx.send(MediaEvent::VideoH264 {
                    pts_us: peers.bridge.pts_us.fetch_add(16_666, Ordering::Relaxed),
                    annex_b: vec![0, 0, 0, 1, 0x61, 1, 2, 3],
                });
                tokio::select! {
                    Some(track) = peers.track_rx.recv() => break track,
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            }
        })
        .await?;
        Ok(track)
    }

    #[tokio::test]
    async fn pictures_ask_to_be_played_at_once() -> anyhow::Result<()> {
        let mut peers = connect_media_peers(false).await?;
        let video = first_video_track(&mut peers).await?;
        let (packet, _) = timeout(Duration::from_secs(5), video.read_rtp()).await??;
        let delays = &packet.header.extensions;
        assert!(
            delays.iter().any(|e| e.payload.as_ref() == [0, 0, 0]),
            "no playout delay of zero in {delays:?}"
        );
        peers.peer_alive.store(false, Ordering::SeqCst);
        peers.host_pc.close().await?;
        peers.client_pc.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_session_starts_at_its_own_bitrate() -> anyhow::Result<()> {
        let peers = connect_media_peers(false).await?;
        // Whatever the capture was last told, and whatever the last controller chose.
        assert_eq!(peers.bridge.resets.load(Ordering::SeqCst), 1);
        assert_eq!(*peers.bridge.bitrates.lock().unwrap(), [800_000]);
        peers.peer_alive.store(false, Ordering::SeqCst);
        peers.host_pc.close().await?;
        peers.client_pc.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn the_bitrate_follows_the_controllers_reports() -> anyhow::Result<()> {
        let mut peers = connect_media_peers(false).await?;
        let video = first_video_track(&mut peers).await?;
        let media_ssrc = video.ssrc();
        let drain = tokio::spawn(async move { while video.read_rtp().await.is_ok() {} });

        // A screen in motion: without that, reports say nothing about the link.
        let moving = || {
            let pts_us = peers.bridge.pts_us.fetch_add(16_666, Ordering::Relaxed);
            let mut annex_b = vec![0, 0, 0, 1, 0x61];
            annex_b.resize(10_000, 0xaa);
            peers
                .media_tx
                .send(MediaEvent::VideoH264 { pts_us, annex_b })
        };
        for _ in 0..30 {
            moving()?;
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        peers
            .client_pc
            .write_rtcp(&[Box::new(ReceiverReport {
                ssrc: 42,
                reports: vec![ReceptionReport {
                    ssrc: media_ssrc,
                    fraction_lost: 128,
                    ..Default::default()
                }],
                ..Default::default()
            })])
            .await?;
        // Half of the packets lost takes a quarter off, however far the rate had climbed.
        timeout(Duration::from_secs(5), async {
            let cut = |rates: &[u32]| rates.windows(2).any(|pair| pair[1] < pair[0]);
            while !cut(&peers.bridge.bitrates.lock().unwrap()) {
                moving()?;
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            Ok::<(), anyhow::Error>(())
        })
        .await??;

        drain.abort();
        peers.peer_alive.store(false, Ordering::SeqCst);
        peers.host_pc.close().await?;
        peers.client_pc.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn loss_cuts_the_bitrate_only_when_pictures_that_follow_it_went_out() {
        for (lossless, expected) in [(false, Some(600_000)), (true, None)] {
            let start = Instant::now() - Duration::from_secs(1);
            let rate = Arc::new(Mutex::new(RateControl::new(start)));
            let track = TrackLocalStaticRTP::new(Default::default(), "id".into(), "stream".into());
            let mut video = VideoRtp {
                track: Arc::new(track),
                payloader: H264Payloader::default(),
                seq: 0,
                timestamp: 0,
                last_pts_us: None,
                ssrc: 7,
                rate: Arc::clone(&rate),
            };
            let mut data = vec![0, 0, 0, 1, 0x61];
            data.resize(250_000, 0xaa);
            let telemetry = MediaTelemetry::default();
            if lossless {
                video.write_screen(0, data, &telemetry).await;
            } else {
                video.write_frame(0, data, &telemetry).await;
            }
            let half_lost: [Box<dyn webrtc::rtcp::packet::Packet + Send + Sync>; 1] =
                [Box::new(ReceiverReport {
                    reports: vec![ReceptionReport {
                        ssrc: 7,
                        fraction_lost: 128,
                        ..Default::default()
                    }],
                    ..Default::default()
                })];
            let changed = rate.lock().unwrap().receive(&half_lost, Some(7));
            assert_eq!(changed, expected, "lossless: {lossless}");
        }
    }

    #[tokio::test]
    async fn a_keyframe_on_its_way_is_not_asked_for_again() -> anyhow::Result<()> {
        let mut peers = connect_media_peers(false).await?;
        let video = first_video_track(&mut peers).await?;
        let media_ssrc = video.ssrc();
        let pli = || -> Box<dyn webrtc::rtcp::packet::Packet + Send + Sync> {
            Box::new(PictureLossIndication {
                sender_ssrc: 42,
                media_ssrc,
            })
        };
        // 60 kB take 0.6 s at the starting bitrate.
        let mut annex_b = vec![
            0, 0, 0, 1, 0x67, 0x42, 0, 0x1f, 0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80,
        ];
        annex_b.extend([0, 0, 0, 1, 0x65]);
        annex_b.resize(60_000, 0xaa);
        let pts_us = peers.bridge.pts_us.fetch_add(16_666, Ordering::Relaxed);
        peers
            .media_tx
            .send(MediaEvent::VideoH264 { pts_us, annex_b })?;
        timeout(Duration::from_secs(5), async {
            while video.read_rtp().await?.0.payload.len() < 1_000 {}
            Ok::<(), webrtc::Error>(())
        })
        .await??;
        let arriving = Instant::now();
        let drain = tokio::spawn(async move { while video.read_rtp().await.is_ok() {} });

        let asked = first_keyframe_requests(&peers.bridge).await;
        peers.client_pc.write_rtcp(&[pli()]).await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(peers.bridge.keyframe_requests.load(Ordering::SeqCst), asked);

        // Once it can have arrived, a request means it did not.
        tokio::time::sleep_until((arriving + Duration::from_secs(1)).into()).await;
        peers.client_pc.write_rtcp(&[pli()]).await?;
        timeout(Duration::from_secs(5), async {
            while peers.bridge.keyframe_requests.load(Ordering::SeqCst) == asked {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;

        drain.abort();
        peers.peer_alive.store(false, Ordering::SeqCst);
        peers.host_pc.close().await?;
        peers.client_pc.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_screen_stream_that_starts_over_does_not_stand_for_a_keyframe() -> anyhow::Result<()>
    {
        let mut peers = connect_media_peers(false).await?;
        let video = first_video_track(&mut peers).await?;
        let media_ssrc = video.ssrc();
        // The screen stream is read only once the controller has asked for it.
        peers.start_session().await?;
        peers
            .send(ControlMessage::ScreenCodec {
                version: openuu_screen::EXCHANGE,
            })
            .await?;
        timeout(Duration::from_secs(15), peers.replies.recv()).await?;
        // 200 kB take two seconds at the starting bitrate, longer than the request is on its way.
        let mut frame = openuu_screen::Encoder::new(16, 16)
            .encode(&[0xaa; 16 * 16 * 4], 16 * 4, usize::MAX)
            .expect("a frame")
            .data
            .to_vec();
        assert!(openuu_screen::is_refresh(&frame));
        frame.resize(200_000, 0xaa);
        let pts_us = peers.bridge.pts_us.fetch_add(16_666, Ordering::Relaxed);
        peers.media_tx.send(MediaEvent::Screen { pts_us, frame })?;
        timeout(Duration::from_secs(5), async {
            while !openuu_screen::rtp::is_screen(&video.read_rtp().await?.0.payload) {}
            Ok::<(), webrtc::Error>(())
        })
        .await??;
        let drain = tokio::spawn(async move { while video.read_rtp().await.is_ok() {} });

        // Asked for once more: held back, it would never reach the bridge.
        let bridge = Arc::clone(&peers.bridge);
        let asked = first_keyframe_requests(&bridge).await;
        peers
            .client_pc
            .write_rtcp(&[Box::new(PictureLossIndication {
                sender_ssrc: 42,
                media_ssrc,
            })])
            .await?;
        eventually("the bridge is asked for a keyframe", || {
            bridge.keyframe_requests.load(Ordering::SeqCst) == asked + 1
        })
        .await;

        drain.abort();
        peers.close().await
    }

    #[tokio::test]
    async fn accept_webrtc_offer_routes_two_video_tracks_and_forwards_pli() -> anyhow::Result<()> {
        let mut peers = connect_media_peers(true).await?;
        let mut tracks = HashMap::new();
        timeout(Duration::from_secs(15), async {
            let mut n = 0;
            loop {
                // Distinct NALs and frame periods make crossed payloads or shared clocks visible.
                peers.media_tx.send(MediaEvent::VideoH264 {
                    pts_us: n * 10_000,
                    annex_b: vec![0, 0, 0, 1, 0x61, 0x11],
                })?;
                peers.media_tx.send(MediaEvent::SecondaryH264 {
                    pts_us: n * 20_000,
                    annex_b: vec![0, 0, 0, 1, 0x61, 0x22],
                })?;
                n += 1;
                // Send one more pair after both callbacks so each track has two packets.
                if tracks.len() == 2 {
                    break;
                }
                tokio::select! {
                    Some(track) = peers.track_rx.recv() => { tracks.insert(track.id(), track); }
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            }
            assert_ne!(tracks["video"].ssrc(), tracks["video-secondary"].ssrc());
            for (id, tag, step) in [("video", 0x11, 900), ("video-secondary", 0x22, 1800)] {
                let track = &tracks[id];
                let first = next_picture(track, tag).await?;
                let second = next_picture(track, tag).await?;
                for pkt in [&first, &second] {
                    assert_eq!(pkt.header.ssrc, track.ssrc());
                }
                // Later, not next: a keyframe of the connection may take a number in between.
                assert!(
                    second
                        .header
                        .sequence_number
                        .wrapping_sub(first.header.sequence_number)
                        >= 1
                );
                assert_eq!(
                    second.header.timestamp,
                    first.header.timestamp.wrapping_add(step)
                );
                peers
                    .client_pc
                    .write_rtcp(&[Box::new(PictureLossIndication {
                        sender_ssrc: 42,
                        media_ssrc: track.ssrc(),
                    })])
                    .await?;
            }
            while peers.bridge.keyframe_requests.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Ok::<(), anyhow::Error>(())
        })
        .await??;
        peers.peer_alive.store(false, Ordering::SeqCst);
        peers.host_pc.close().await?;
        peers.client_pc.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_slow_offer_permission_check_does_not_block_input() {
        let bridge = Arc::new(PliTestBridge::new(None, Arc::new(AtomicI64::new(0))));
        let daemon = Arc::new(Mutex::new(HostDaemon::new(
            LedgerStore::open_in_memory().unwrap(),
            HostIdentity::from_seed([7u8; 32]),
            Arc::clone(&bridge) as Arc<dyn SystemBridge>,
        )));
        for new_peer in [false, true] {
            bridge.status_checks.store(0, Ordering::SeqCst);
            let (started_tx, started_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            *bridge.status_gate.lock().unwrap() = Some((1, started_tx, release_rx));
            let check = tokio::spawn(check_offer_readiness(Arc::clone(&daemon)));
            let started = tokio::task::spawn_blocking(move || {
                started_rx.recv_timeout(Duration::from_secs(3))
            })
            .await
            .unwrap();
            let input_lock_available = if let Ok(mut d) = daemon.try_lock() {
                if new_peer {
                    d.begin_peer().unwrap();
                }
                true
            } else {
                false
            };
            let _ = release_tx.send(());
            let result = timeout(Duration::from_secs(5), check)
                .await
                .unwrap()
                .unwrap();
            assert!(started.is_ok(), "the permission check did not start");
            assert!(input_lock_available, "the permission check blocked input");
            if new_peer {
                assert!(matches!(result, Err(DaemonError::Auth(_))));
            } else {
                assert!(result.is_ok());
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slow_capture_recheck_does_not_block_input() {
        use openuu_core::protocol::{DevicePlatform, Orientation, ViewportSpec};
        let bridge = Arc::new(PliTestBridge::new(None, Arc::new(AtomicI64::new(0))));
        let daemon = Arc::new(Mutex::new(HostDaemon::new(
            LedgerStore::open_in_memory().unwrap(),
            HostIdentity::from_seed([7u8; 32]),
            Arc::clone(&bridge) as Arc<dyn SystemBridge>,
        )));
        {
            let mut d = daemon.lock().unwrap();
            d.handle_handshake(
                "mac".into(),
                DevicePlatform::MacOs,
                ViewportSpec {
                    width: 1920,
                    height: 1080,
                    scale: 1.0,
                    orientation: Orientation::Landscape,
                    virtual_display: false,
                },
                1_000,
                true,
            )
            .unwrap();
            d.session.on_ice_state(false, 1_100, true, false, true);
        }
        bridge.status_checks.store(0, Ordering::SeqCst);
        bridge.stopped_answers.store(1, Ordering::SeqCst);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *bridge.status_gate.lock().unwrap() = Some((2, started_tx, release_rx));
        let check_daemon = Arc::clone(&daemon);
        let check = tokio::spawn(async move { crate::poll_lock_state(&check_daemon).await });
        let started =
            tokio::task::spawn_blocking(move || started_rx.recv_timeout(Duration::from_secs(3)))
                .await
                .unwrap();
        let input_lock_available = daemon.try_lock().is_ok();
        let _ = release_tx.send(());
        let result = timeout(Duration::from_secs(5), check)
            .await
            .unwrap()
            .unwrap();
        assert!(started.is_ok(), "the capture recheck did not start");
        assert!(input_lock_available, "the capture recheck blocked input");
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn a_session_ends_only_if_capture_is_still_stopped_when_asked_once_more() {
        use openuu_core::protocol::{DevicePlatform, Orientation, ViewportSpec};
        let bridge = Arc::new(PliTestBridge::new(None, Arc::new(AtomicI64::new(0))));
        let daemon = Mutex::new(HostDaemon::new(
            LedgerStore::open_in_memory().unwrap(),
            HostIdentity::from_seed([7u8; 32]),
            Arc::clone(&bridge) as Arc<dyn SystemBridge>,
        ));
        let viewport = ViewportSpec {
            width: 1920,
            height: 1080,
            scale: 1.0,
            orientation: Orientation::Landscape,
            virtual_display: false,
        };
        {
            let mut d = daemon.lock().unwrap();
            d.handle_handshake("mac".into(), DevicePlatform::MacOs, viewport, 1_000, true)
                .unwrap();
            d.session.on_ice_state(false, 1_100, true, false, true);
        }
        for (stopped_answers, checks, ends) in [(0, 1, false), (1, 2, false), (usize::MAX, 2, true)]
        {
            bridge
                .stopped_answers
                .store(stopped_answers, Ordering::SeqCst);
            bridge.status_checks.store(0, Ordering::SeqCst);
            let state = crate::poll_lock_state(&daemon).await;
            assert_eq!(matches!(state, Err(DaemonError::CaptureStopped)), ends);
            assert_eq!(bridge.status_checks.load(Ordering::SeqCst), checks);
        }
    }

    /// A send that waits for room on a path that is gone does not hold up the close of its peer: the close ends
    /// the association within a few seconds, and the send with it.
    #[tokio::test]
    async fn a_peer_whose_send_waits_for_a_dead_path_is_closed_in_a_few_seconds()
    -> anyhow::Result<()> {
        let mut peers = connect_with(Connect {
            flaky: true,
            ..Default::default()
        })
        .await?;
        timeout(Duration::from_secs(30), peers.opened.take().unwrap()).await??;
        peers
            .path
            .as_ref()
            .expect("a path that can be cut")
            .down
            .store(true, Ordering::SeqCst);
        let ctrl = Arc::clone(&peers.ctrl_dc);
        let parked = tokio::spawn(async move {
            for _ in 0..256 {
                ctrl.send(&vec![0u8; 16 * 1024].into()).await?;
            }
            anyhow::Ok(())
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!parked.is_finished(), "the send did not wait for room");

        let closing = close_peer(Arc::clone(&peers.client_pc));
        let outcome = timeout(Duration::from_secs(4), parked)
            .await
            .expect("the send still waits after the peer was closed")?;
        assert!(outcome.is_err(), "a send that waited was reported as sent");
        timeout(Duration::from_secs(4), closing)
            .await
            .expect("the close did not end")?;
        eventually("the peer is closed", || {
            peers.client_pc.connection_state() == RTCPeerConnectionState::Closed
        })
        .await;
        Ok(())
    }

    /// A locked Mac that has been connected and handshaken, with the replies to the handshake read.
    async fn locked_mac_handshaken() -> anyhow::Result<MediaPeers> {
        let mut peers = connect_media_peers(false).await?;
        peers.bridge.locked.store(true, Ordering::SeqCst);
        check_offer_readiness(Arc::clone(&peers.daemon)).await?;
        timeout(Duration::from_secs(30), peers.opened.take().unwrap()).await??;
        peers.ctrl_dc.send_text(json!({"type":"handshake", "device_id":"dev-test", "platform":"mac_os",
            "viewport":{"width":1920, "height":1080, "scale":1, "orientation":"landscape", "virtual_display":false}
        }).to_string()).await?;
        loop {
            match timeout(Duration::from_secs(30), peers.replies.recv()).await? {
                Some(Ok(ControlMessage::WindowList { .. })) => return Ok(peers),
                Some(_) => {}
                None => anyhow::bail!("the control channel closed"),
            }
        }
    }

    async fn send_unlock(peers: &MediaPeers, password: &str) -> anyhow::Result<()> {
        let unlock = ControlMessage::Unlock {
            password: openuu_core::protocol::Password(password.into()),
        };
        peers
            .ctrl_dc
            .send(&serde_json::to_vec(&unlock)?.into())
            .await?;
        Ok(())
    }

    /// The Return key, down or up, as the lock screen takes it.
    fn return_key(down: bool) -> InjectedAction {
        InjectedAction::Key {
            key_code: 0x24,
            modifiers: 0,
            down,
            text: None,
        }
    }

    /// What the controller hears of the lock until the answer to its password, which is the last.
    async fn heard_of_the_unlock(peers: &mut MediaPeers) -> anyhow::Result<Vec<ControlMessage>> {
        let mut heard = Vec::new();
        timeout(Duration::from_secs(30), async {
            loop {
                match peers.replies.recv().await {
                    Some(Ok(answer @ ControlMessage::UnlockTried { .. })) => {
                        heard.push(answer);
                        return Ok(heard);
                    }
                    Some(Ok(lock @ ControlMessage::SessionLocked { .. })) => heard.push(lock),
                    Some(_) => {}
                    None => anyhow::bail!("the control channel closed"),
                }
            }
        })
        .await?
    }

    #[tokio::test]
    async fn a_password_is_typed_at_a_locked_mac_and_return_is_pressed_after_a_wait()
    -> anyhow::Result<()> {
        let mut peers = locked_mac_handshaken().await?;
        send_unlock(&peers, "hunter2").await?;
        assert_eq!(
            heard_of_the_unlock(&mut peers).await?,
            [ControlMessage::UnlockTried { entered: true }]
        );
        assert_eq!(
            *peers.bridge.injected.lock().unwrap(),
            [
                InjectedAction::UnicodeText("hunter2".into()),
                return_key(true),
                return_key(false),
            ]
        );
        let at = peers.bridge.injected_at.lock().unwrap().clone();
        assert!(at[1].0 - at[0].0 >= UNLOCK_WAIT, "{at:?}");
        assert!(
            at.iter().all(|(_, at_lock_screen)| *at_lock_screen),
            "it could be typed on a desktop"
        );
        peers.close().await
    }

    #[tokio::test]
    async fn a_second_password_while_one_is_under_way_is_dropped() -> anyhow::Result<()> {
        let mut peers = locked_mac_handshaken().await?;
        send_unlock(&peers, "hunter2").await?;
        send_unlock(&peers, "hunter2").await?;
        heard_of_the_unlock(&mut peers).await?;
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(
            *peers.bridge.injected.lock().unwrap(),
            [
                InjectedAction::UnicodeText("hunter2".into()),
                return_key(true),
                return_key(false),
            ]
        );
        peers.close().await
    }

    #[tokio::test]
    async fn a_mac_unlocked_since_its_last_look_types_nothing_and_the_controller_hears_it_at_once()
    -> anyhow::Result<()> {
        let mut peers = locked_mac_handshaken().await?;
        peers.bridge.locked.store(false, Ordering::SeqCst);
        send_unlock(&peers, "hunter2").await?;
        // First that the Mac is open, then that nothing was typed.
        assert_eq!(
            heard_of_the_unlock(&mut peers).await?,
            [
                ControlMessage::SessionLocked {
                    locked: false,
                    controllable: false
                },
                ControlMessage::UnlockTried { entered: false },
            ]
        );
        assert!(
            peers.bridge.injected.lock().unwrap().is_empty(),
            "a password was typed at an open desktop"
        );
        peers.close().await
    }

    #[tokio::test]
    async fn a_password_from_a_controller_that_lost_the_session_types_nothing() -> anyhow::Result<()>
    {
        let peers = locked_mac_handshaken().await?;
        // Another controller's offer begins a new peer, and the session goes to it.
        peers
            .daemon
            .lock()
            .unwrap()
            .begin_peer()
            .expect("a new peer");
        send_unlock(&peers, "hunter2").await?;
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(
            peers.bridge.injected.lock().unwrap().is_empty(),
            "a controller that lost the session typed"
        );
        peers.close().await
    }

    #[test]
    fn an_unlock_does_not_show_its_password_in_debug_output() {
        let unlock = ControlMessage::Unlock {
            password: openuu_core::protocol::Password("hunter2".into()),
        };
        assert!(!format!("{unlock:?}").contains("hunter2"));
    }

    #[tokio::test]
    async fn a_locked_mac_may_be_connected_to_and_typed_at() -> anyhow::Result<()> {
        let mut peers = connect_media_peers(false).await?;
        peers.bridge.locked.store(true, Ordering::SeqCst);
        check_offer_readiness(Arc::clone(&peers.daemon)).await?;
        timeout(Duration::from_secs(30), peers.opened.take().unwrap()).await??;
        peers.ctrl_dc.send_text(json!({"type":"handshake", "device_id":"dev-test", "platform":"mac_os",
            "viewport":{"width":1920, "height":1080, "scale":1, "orientation":"landscape", "virtual_display":false}
        }).to_string()).await?;
        let mut reply = async || -> anyhow::Result<ControlMessage> {
            Ok(timeout(Duration::from_secs(30), peers.replies.recv())
                .await?
                .expect("the control channel closed")?)
        };
        // Said first: a controller picks what to show from the list, which a locked Mac refuses.
        assert_eq!(
            reply().await?,
            ControlMessage::SessionLocked {
                locked: true,
                controllable: true
            }
        );
        // The Mac says that it can be typed at on its lock screen, and the list says nothing of the windows behind
        // the lock.
        assert_eq!(reply().await?, ControlMessage::TakesUnlock);
        assert_eq!(
            reply().await?,
            ControlMessage::WindowList {
                windows: Vec::new(),
                error: None
            }
        );
        // Messages are taken in order: the second answer says the text before it was.
        for message in [
            ControlMessage::PrivacyScreen {
                enabled: true,
                at_the_mac: false,
            },
            ControlMessage::TextCommit { text: "pw".into() },
            ControlMessage::PrivacyScreen {
                enabled: false,
                at_the_mac: false,
            },
        ] {
            peers
                .ctrl_dc
                .send(&serde_json::to_vec(&message)?.into())
                .await?;
        }
        for enabled in [true, false] {
            assert_eq!(
                reply().await?,
                ControlMessage::PrivacyScreen {
                    enabled,
                    at_the_mac: false
                }
            );
        }
        assert_eq!(
            *peers.bridge.injected.lock().unwrap(),
            [InjectedAction::UnicodeText("pw".into())]
        );
        peers.close().await
    }

    /// A clipboard holding one text.
    #[derive(Default)]
    struct TextBoard(Mutex<(i64, String)>);

    impl TextBoard {
        fn copy(&self, text: &str) -> i64 {
            let mut board = self.0.lock().unwrap();
            *board = (board.0 + 1, text.into());
            board.0
        }
        fn text(&self) -> String {
            self.0.lock().unwrap().1.clone()
        }
        fn count(&self) -> i64 {
            self.0.lock().unwrap().0
        }
        fn read(&self, directory: &Path) -> Result<Option<Clip>, String> {
            std::fs::create_dir_all(directory).map_err(|e| e.to_string())?;
            let path = directory.join("text");
            std::fs::write(&path, self.text()).map_err(|e| e.to_string())?;
            let reps = vec![clipboard::Rep {
                uti: "public.utf8-plain-text".into(),
                path,
            }];
            Ok(Some(Clip {
                reps,
                ..Clip::default()
            }))
        }
        fn write(&self, clip: &Clip, count: i64) -> Result<Option<i64>, String> {
            if self.count() != count {
                return Ok(None);
            }
            let text = std::fs::read_to_string(&clip.reps[0].path).map_err(|e| e.to_string())?;
            Ok(Some(self.copy(&text)))
        }
    }

    struct ControllerBoard(Arc<TextBoard>);

    impl clipboard::Pasteboard for ControllerBoard {
        fn change_count(&self) -> clipboard::Count {
            clipboard::Count::Open(self.0.count())
        }
        fn asks(&self) -> bool {
            false
        }
        fn read(&self, directory: &Path) -> Result<Option<Clip>, String> {
            self.0.read(directory)
        }
        fn write(&self, clip: &Clip, count: i64) -> Result<Option<i64>, String> {
            self.0.write(clip, count)
        }
    }

    #[tokio::test]
    async fn the_clipboard_is_carried_both_ways_for_the_controller_of_the_session()
    -> anyhow::Result<()> {
        let mut peers = connect_media_peers(false).await?;
        let scratch =
            std::env::temp_dir().join(format!("openuu-peer-clip-{:016x}", rand::random::<u64>()));
        peers.daemon.lock().unwrap().clipboard_dir = scratch.join("host");
        check_offer_readiness(Arc::clone(&peers.daemon)).await?;
        timeout(Duration::from_secs(30), peers.opened.take().unwrap()).await??;
        peers.ctrl_dc.send_text(json!({"type":"handshake", "device_id":"dev-test", "platform":"mac_os",
            "viewport":{"width":1920, "height":1080, "scale":1, "orientation":"landscape", "virtual_display":false}
        }).to_string()).await?;
        timeout(Duration::from_secs(30), peers.replies.recv()).await?;

        let dc = peers
            .client_pc
            .create_data_channel(clipboard::CHANNEL, None)
            .await?;
        let (frames_tx, frames) = mpsc::channel::<Vec<u8>>(256);
        dc.on_message(Box::new(move |msg| {
            let tx = frames_tx.clone();
            Box::pin(async move {
                let _ = tx.send(msg.data.to_vec()).await;
            })
        }));
        let board = Arc::new(TextBoard::default());
        let config = clipboard::Config {
            role: clipboard::Role::Controller,
            dir: scratch.join("controller"),
            poll: Duration::from_millis(20),
            window: clipboard::window(dc.protocol()),
        };
        let (_switch, enabled) = tokio::sync::watch::channel(true);
        let send_dc = Arc::clone(&dc);
        let (available_tx, mut available) = mpsc::unbounded_channel();
        let controller = tokio::spawn(clipboard::sync(
            config,
            Arc::new(ControllerBoard(Arc::clone(&board))),
            frames,
            enabled,
            move |frame| {
                let dc = Arc::clone(&send_dc);
                async move { dc.send(&frame.into()).await.is_ok() }
            },
            move |event| {
                if event == clipboard::Event::Available {
                    let _ = available_tx.send(());
                }
            },
        ));
        // The host says that it syncs.
        timeout(Duration::from_secs(30), available.recv()).await?;

        peers.bridge.clipboard.copy("copied on the host");
        eventually("the host's text on the controller", || {
            board.text() == "copied on the host"
        })
        .await;
        board.copy("copied on the controller");
        eventually("the controller's text on the host", || {
            peers.bridge.clipboard.text() == "copied on the controller"
        })
        .await;

        // The session is being ended: the channel is still up, and nothing more goes either way.
        peers.peer_alive.store(false, Ordering::SeqCst);
        board.copy("copied on the controller as sharing ended");
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(peers.bridge.clipboard.text(), "copied on the controller");
        peers.bridge.clipboard.copy("copied on the host after that");
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(board.text(), "copied on the controller as sharing ended");

        controller.abort();
        let _ = std::fs::remove_dir_all(scratch);
        peers.close().await
    }

    #[tokio::test]
    async fn a_switch_refused_as_locked_names_no_windows() -> anyhow::Result<()> {
        let mut peers = connect_media_peers(false).await?;
        check_offer_readiness(Arc::clone(&peers.daemon)).await?;
        timeout(Duration::from_secs(30), peers.opened.take().unwrap()).await??;
        peers.ctrl_dc.send_text(json!({"type":"handshake", "device_id":"dev-test", "platform":"mac_os",
            "viewport":{"width":1920, "height":1080, "scale":1, "orientation":"landscape", "virtual_display":false}
        }).to_string()).await?;
        let mut reply = async || -> anyhow::Result<ControlMessage> {
            Ok(timeout(Duration::from_secs(30), peers.replies.recv())
                .await?
                .expect("the control channel closed")?)
        };
        assert_eq!(reply().await?, ControlMessage::TakesUnlock);
        assert!(matches!(reply().await?, ControlMessage::WindowList { .. }));
        // It locks, and the switch is asked for before a status check saw that.
        peers.bridge.locked.store(true, Ordering::SeqCst);
        for message in [
            ControlMessage::SwitchWindow {
                window_id: 1,
                font_delta: 0,
            },
            ControlMessage::PrivacyScreen {
                enabled: false,
                at_the_mac: false,
            },
        ] {
            peers
                .ctrl_dc
                .send(&serde_json::to_vec(&message)?.into())
                .await?;
        }
        assert_eq!(
            reply().await?,
            ControlMessage::PrivacyScreen {
                enabled: false,
                at_the_mac: false
            }
        );
        peers.close().await
    }

    #[tokio::test]
    async fn dropped_frames_are_followed_by_a_keyframe() -> anyhow::Result<()> {
        let peers = connect_media_peers(false).await?;
        // The connection's own keyframe comes first: the drops below must be followed by one more.
        let asked = first_keyframe_requests(&peers.bridge).await;
        // Nothing reads the channel until the first await, so the oldest frames are lost.
        for n in 0..100 {
            peers.media_tx.send(MediaEvent::VideoH264 {
                pts_us: n * 10_000,
                annex_b: vec![0, 0, 0, 1, 0x61, 0x11],
            })?;
        }
        timeout(Duration::from_secs(5), async {
            while peers.bridge.keyframe_requests.load(Ordering::SeqCst) == asked {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        peers.peer_alive.store(false, Ordering::SeqCst);
        peers.host_pc.close().await?;
        peers.client_pc.close().await?;
        Ok(())
    }

    /// Two connected peers with one video track between them: the peers, the sender of the track, and
    /// the SSRC the receiver knows it by.
    async fn one_video_track()
    -> anyhow::Result<(RTCPeerConnection, RTCPeerConnection, Arc<RTCRtpSender>, u32)> {
        let mut engine = MediaEngine::default();
        engine.register_default_codecs()?;
        let registry = register_default_interceptors(Registry::new(), &mut engine)?;
        let api = APIBuilder::new()
            .with_media_engine(engine)
            .with_interceptor_registry(registry)
            .build();
        let sender_pc = api.new_peer_connection(RTCConfiguration::default()).await?;
        let receiver_pc = api.new_peer_connection(RTCConfiguration::default()).await?;

        let track = Arc::new(TrackLocalStaticRTP::new(
            RTCRtpCodecCapability {
                mime_type: "video/H264".into(),
                ..Default::default()
            },
            "video".into(),
            "test".into(),
        ));
        let sender = sender_pc.add_track(Arc::clone(&track) as _).await?;
        let (ssrc_tx, mut ssrc_rx) = mpsc::unbounded_channel();
        receiver_pc.on_track(Box::new(move |remote, _, _| {
            let tx = ssrc_tx.clone();
            Box::pin(async move {
                let _ = tx.send(remote.ssrc());
            })
        }));

        let offer = sender_pc.create_offer(None).await?;
        let mut g = sender_pc.gathering_complete_promise().await;
        sender_pc.set_local_description(offer).await?;
        let _ = timeout(Duration::from_secs(8), g.recv()).await;
        receiver_pc
            .set_remote_description(sender_pc.local_description().await.unwrap())
            .await?;
        let answer = receiver_pc.create_answer(None).await?;
        let mut g = receiver_pc.gathering_complete_promise().await;
        receiver_pc.set_local_description(answer).await?;
        let _ = timeout(Duration::from_secs(8), g.recv()).await;
        sender_pc
            .set_remote_description(receiver_pc.local_description().await.unwrap())
            .await?;

        let media_ssrc = timeout(Duration::from_secs(10), async {
            let mut seq = 0u16;
            loop {
                let _ = track
                    .write_rtp(&Packet {
                        header: Header {
                            version: 2,
                            sequence_number: seq,
                            timestamp: 100,
                            marker: true,
                            ..Default::default()
                        },
                        payload: vec![0x65, 1, 2, 3].into(),
                    })
                    .await;
                seq = seq.wrapping_add(1);
                tokio::select! {
                    Some(ssrc) = ssrc_rx.recv() => break ssrc,
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            }
        })
        .await?;
        Ok((sender_pc, receiver_pc, sender, media_ssrc))
    }

    #[tokio::test]
    async fn reports_are_read_while_the_bridge_is_asked_for_a_keyframe() -> anyhow::Result<()> {
        let (_sender_pc, receiver_pc, sender, media_ssrc) = one_video_track().await?;
        let bridge = Arc::new(PliTestBridge::new(None, Arc::new(AtomicI64::new(10_000))));
        let (release, gate) = std::sync::mpsc::channel();
        *bridge.keyframe_gate.lock().unwrap() = Some(gate);
        let rate = Arc::new(Mutex::new(RateControl::new(Instant::now())));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        spawn_video_rtcp_loop(
            sender,
            Arc::clone(&bridge) as Arc<dyn SystemBridge>,
            Arc::new(AtomicBool::new(true)),
            shutdown_rx,
            Duration::from_millis(100),
            Arc::clone(&rate),
        );
        receiver_pc
            .write_rtcp(&[Box::new(PictureLossIndication {
                sender_ssrc: 42,
                media_ssrc,
            })])
            .await?;
        eventually("the bridge is asked", || {
            bridge.keyframe_attempts.load(Ordering::SeqCst) == 1
        })
        .await;

        // The bridge is still at it. A report that waited for it would show a round trip as long.
        receiver_pc
            .write_rtcp(&[Box::new(ReceiverReport {
                ssrc: 42,
                reports: vec![ReceptionReport {
                    ssrc: media_ssrc,
                    last_sender_report: (unix2ntp(SystemTime::now()) >> 16) as u32,
                    ..Default::default()
                }],
                ..Default::default()
            })])
            .await?;
        eventually("the report is read", || {
            rate.lock().unwrap().rtt().is_some()
        })
        .await;
        assert_eq!(bridge.keyframe_requests.load(Ordering::SeqCst), 0);
        release.send(())?;
        eventually("the keyframe is asked for", || {
            bridge.keyframe_requests.load(Ordering::SeqCst) == 1
        })
        .await;
        Ok(())
    }

    #[tokio::test]
    async fn video_rtcp_loop_handles_fir_and_exits_on_shutdown() -> anyhow::Result<()> {
        let (sender_pc, receiver_pc, sender, media_ssrc) = one_video_track().await?;
        let bridge = Arc::new(PliTestBridge::new(None, Arc::new(AtomicI64::new(10_000))));
        let alive = Arc::new(AtomicBool::new(true));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = spawn_video_rtcp_loop(
            sender,
            Arc::clone(&bridge) as Arc<dyn SystemBridge>,
            Arc::clone(&alive),
            shutdown_rx,
            Duration::from_millis(100),
            Arc::new(Mutex::new(RateControl::new(Instant::now()))),
        );

        receiver_pc
            .write_rtcp(&[Box::new(FullIntraRequest {
                sender_ssrc: 7,
                media_ssrc: 0,
                fir: vec![FirEntry {
                    ssrc: media_ssrc,
                    sequence_number: 1,
                }],
            })])
            .await?;

        timeout(Duration::from_secs(5), async {
            while bridge.keyframe_requests.load(Ordering::SeqCst) < 1 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        assert_eq!(bridge.keyframe_requests.load(Ordering::SeqCst), 1);

        // Retransmitted FIR with the same sequence number must be deduplicated
        // even after the throttle interval passes; incremented seq goes through.
        // Wait for a successful attempt before each duplicate check so a
        // scheduling delay cannot consume the 100 ms throttle needed by the
        // next distinct sequence.
        tokio::time::sleep(Duration::from_millis(150)).await;
        receiver_pc
            .write_rtcp(&[Box::new(FullIntraRequest {
                sender_ssrc: 7,
                media_ssrc: 0,
                fir: vec![FirEntry {
                    ssrc: media_ssrc,
                    sequence_number: 1,
                }],
            })])
            .await?;
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(bridge.keyframe_requests.load(Ordering::SeqCst), 1);

        // Let the attempt throttle elapse before sending the next FIR.
        tokio::time::sleep(Duration::from_millis(150)).await;
        receiver_pc
            .write_rtcp(&[Box::new(FullIntraRequest {
                sender_ssrc: 7,
                media_ssrc: 0,
                fir: vec![FirEntry {
                    ssrc: media_ssrc,
                    sequence_number: 2,
                }],
            })])
            .await?;
        timeout(Duration::from_secs(5), async {
            while bridge.keyframe_requests.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        assert_eq!(bridge.keyframe_requests.load(Ordering::SeqCst), 2);

        // A failed FIR must remain retryable with the same sequence number.
        tokio::time::sleep(Duration::from_millis(120)).await;
        bridge.failures_remaining.store(1, Ordering::SeqCst);
        receiver_pc
            .write_rtcp(&[Box::new(FullIntraRequest {
                sender_ssrc: 7,
                media_ssrc: 0,
                fir: vec![FirEntry {
                    ssrc: media_ssrc,
                    sequence_number: 3,
                }],
            })])
            .await?;
        timeout(Duration::from_secs(5), async {
            while bridge.keyframe_attempts.load(Ordering::SeqCst) < 3 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        assert_eq!(bridge.keyframe_requests.load(Ordering::SeqCst), 2);

        // Failed attempts are throttled too; a FIR flood must not produce an
        // IPC/log flood while the bridge is unavailable.
        for _ in 0..4 {
            receiver_pc
                .write_rtcp(&[Box::new(FullIntraRequest {
                    sender_ssrc: 7,
                    media_ssrc: 0,
                    fir: vec![FirEntry {
                        ssrc: media_ssrc,
                        sequence_number: 3,
                    }],
                })])
                .await?;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(bridge.keyframe_attempts.load(Ordering::SeqCst), 3);

        // Once the interval elapses the same sequence can finally succeed.
        tokio::time::sleep(Duration::from_millis(150)).await;
        receiver_pc
            .write_rtcp(&[Box::new(FullIntraRequest {
                sender_ssrc: 7,
                media_ssrc: 0,
                fir: vec![FirEntry {
                    ssrc: media_ssrc,
                    sequence_number: 3,
                }],
            })])
            .await?;
        timeout(Duration::from_secs(5), async {
            while bridge.keyframe_requests.load(Ordering::SeqCst) < 3 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        assert_eq!(bridge.keyframe_attempts.load(Ordering::SeqCst), 4);

        // Once delivered, that sequence is deduplicated again.
        tokio::time::sleep(Duration::from_millis(30)).await;
        receiver_pc
            .write_rtcp(&[Box::new(FullIntraRequest {
                sender_ssrc: 7,
                media_ssrc: 0,
                fir: vec![FirEntry {
                    ssrc: media_ssrc,
                    sequence_number: 3,
                }],
            })])
            .await?;
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(bridge.keyframe_attempts.load(Ordering::SeqCst), 4);

        // Shutdown signal must wake and terminate the RTCP task promptly even
        // before `sender_pc.close()` runs (e.g. pre-handshake peer disconnect).
        let _ = shutdown_tx.send(true);
        timeout(Duration::from_secs(2), handle).await??;

        sender_pc.close().await?;
        receiver_pc.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_path_blip_releases_held_input_and_keeps_the_session() -> anyhow::Result<()> {
        use openuu_core::protocol::KeyAction;
        let mut peers = connect_media_peers_over(false, true).await?;
        peers.start_session().await?;
        let asked = first_keyframe_requests(&peers.bridge).await;
        let alive = Arc::clone(&peers.peer_alive);
        let remote = timeout(Duration::from_secs(30), async {
            let mut pts_us = 0;
            loop {
                peers.media_tx.send(MediaEvent::VideoH264 {
                    pts_us,
                    annex_b: vec![0, 0, 0, 1, 0x61, 0x11],
                })?;
                pts_us += 16_666;
                tokio::select! {
                    Some(track) = peers.track_rx.recv() => break anyhow::Ok(track),
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "no video before the blip (alive: {})",
                alive.load(Ordering::SeqCst)
            )
        })?;
        // The keyframe the connection began with is drained: the IDR read after the blip must be
        // the one the host asks for then.
        while timeout(Duration::from_millis(300), remote.read_rtp())
            .await
            .is_ok_and(|read| read.is_ok())
        {}
        let bridge = Arc::clone(&peers.bridge);
        let injected = move || bridge.injected.lock().unwrap().clone();
        let command = |action| ControlMessage::KeyEvent {
            key_code: 55,
            modifiers: 0x10_0000,
            action,
            text: None,
        };
        let press = br#"{"type":"mouse_button","x":0.5,"y":0.5,"button":"left","action":"down"}"#;
        peers.send(ControlMessage::decode_checked(press)?).await?;
        peers.send(command(KeyAction::Down)).await?;
        eventually("the key and button are down", || injected().len() == 2).await;

        let down = Arc::clone(&peers.path.as_ref().unwrap().down);
        down.store(true, Ordering::SeqCst);
        eventually("the host sees the path drop", || {
            peers.host_pc.connection_state() == RTCPeerConnectionState::Disconnected
        })
        .await;
        eventually("nothing is left held down", || injected().len() == 4).await;
        assert!(matches!(
            injected()[2..],
            [
                InjectedAction::Button { pressed: false, .. },
                InjectedAction::Key {
                    key_code: 55,
                    down: false,
                    ..
                }
            ]
        ));
        assert!(
            peers.peer_alive.load(Ordering::SeqCst),
            "a blip ended the peer"
        );
        assert!(peers.daemon.lock().unwrap().session.can_inject_input());
        assert_eq!(peers.bridge.keyframe_requests.load(Ordering::SeqCst), asked);

        down.store(false, Ordering::SeqCst);
        // The host asks for a keyframe itself, and its IDR reaches the controller.
        timeout(Duration::from_secs(15), async {
            loop {
                let (packet, _) = remote.read_rtp().await?;
                if packet.payload.first().is_some_and(|byte| byte & 0x1f == 5) {
                    break anyhow::Ok(());
                }
            }
        })
        .await
        .expect("no keyframe after the path came back")?;
        assert_eq!(
            peers.bridge.keyframe_requests.load(Ordering::SeqCst),
            asked + 1
        );
        peers.send(command(KeyAction::Down)).await?;
        eventually("input works again", || injected().len() == 5).await;
        peers.close().await
    }

    #[tokio::test]
    async fn a_controller_that_closes_the_control_channel_ends_the_peer_at_once()
    -> anyhow::Result<()> {
        let mut peers = connect_media_peers(false).await?;
        peers.start_session().await?;
        peers.client_pc.close().await?;
        // Far sooner than ICE, which needs 30 seconds to give a silent peer up.
        timeout(Duration::from_secs(3), async {
            while peers.peer_alive.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        assert!(matches!(
            peers.daemon.lock().unwrap().session.state(),
            openuu_core::session::SessionState::GracePeriod { .. }
        ));
        peers.host_pc.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn the_answer_leads_and_does_not_wait_for_a_silent_stun_server() -> anyhow::Result<()> {
        // Takes STUN requests and never replies, like a server the network cannot reach.
        let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
        let mut engine = MediaEngine::default();
        engine.register_default_codecs()?;
        let api = APIBuilder::new()
            .with_setting_engine(loopback_settings())
            .with_media_engine(engine)
            .build();
        let client = api.new_peer_connection(RTCConfiguration::default()).await?;
        client
            .add_transceiver_from_kind(RTPCodecType::Video, None)
            .await?;
        client.create_data_channel("control", None).await?;
        let offer = client.create_offer(None).await?;
        client.set_local_description(offer.clone()).await?;

        let (media_tx, _) = broadcast::channel(4);
        let (out_tx, mut out_rx) = mpsc::channel::<String>(128);
        let bridge = Arc::new(PliTestBridge::new(None, Arc::new(AtomicI64::new(0))));
        let daemon = Arc::new(Mutex::new(HostDaemon::new(
            LedgerStore::open_in_memory()?,
            HostIdentity::from_seed([7u8; 32]),
            Arc::clone(&bridge) as Arc<dyn SystemBridge>,
        )));
        daemon.lock().unwrap().peer_settings = loopback_settings;
        let started = Instant::now();
        let (host, ..) = accept_webrtc_offer(
            offer.sdp,
            vec![RTCIceServer {
                urls: vec![format!("stun:{}", silent.local_addr()?)],
                ..Default::default()
            }],
            OfferContext {
                daemon,
                bridge: bridge as Arc<dyn SystemBridge>,
                media_rx: media_tx.subscribe(),
                host_id: "host-test".into(),
                device_id: "dev-test".into(),
                out_tx,
                peer_alive: Arc::new(AtomicBool::new(true)),
                peer_generation: 0,
                audio_enabled: Arc::new(AtomicBool::new(false)),
                telemetry: Arc::new(MediaTelemetry::default()),
            },
        )
        .await?;
        let took = started.elapsed();
        assert!(took < Duration::from_secs(1), "the answer waited {took:?}");

        let next = |raw: Option<String>| serde_json::from_str::<SignalMessage>(&raw.unwrap());
        assert!(matches!(
            next(out_rx.recv().await)?,
            SignalMessage::Answer { .. }
        ));
        // The candidates follow the answer as they are found (contract C2).
        let trickled = timeout(Duration::from_secs(2), out_rx.recv()).await?;
        assert!(matches!(
            next(trickled)?,
            SignalMessage::IceCandidate { .. }
        ));
        host.close().await?;
        client.close().await?;
        Ok(())
    }

    /// A signaling loop for a host with no account, pointed at a bare WebSocket server.
    async fn signaling_against(
        listener: &tokio::net::TcpListener,
    ) -> anyhow::Result<tokio::task::JoinHandle<anyhow::Result<()>>> {
        let daemon = Arc::new(Mutex::new(HostDaemon::new(
            LedgerStore::open_in_memory()?,
            HostIdentity::from_seed([7u8; 32]),
            Arc::new(PliTestBridge::new(None, Arc::new(AtomicI64::new(0)))),
        )));
        let config = HostDaemonConfig {
            data_dir: std::env::temp_dir().join(format!("ou-ws-{}", rand::random::<u64>())),
            signal_url: format!("ws://{}/ws", listener.local_addr()?),
            host_id: "host-test".into(),
            host_name: "Test Mac".into(),
            bridge_bin: Default::default(),
            helper_bin: Default::default(),
        };
        let media_tx = broadcast::channel(4).0;
        Ok(tokio::spawn(run_signaling_loop(daemon, config, media_tx)))
    }

    /// The signaling service as the host sees it: one WebSocket, and an answer without ICE servers to every request.
    async fn bare_service(
        listener: tokio::net::TcpListener,
    ) -> anyhow::Result<tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>> {
        let (ws_tx, ws_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let mut ws_tx = Some(ws_tx);
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut start = [0u8; 7];
                while stream.peek(&mut start).await.is_ok_and(|n| n < 7) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                if &start == b"GET /ws"
                    && let Some(tx) = ws_tx.take()
                {
                    let _ = tx.send(stream);
                    continue;
                }
                let mut request = [0u8; 4096];
                let _ = stream.read(&mut request).await;
                let body = r#"{"stun":[],"turn":[]}"#;
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            }
        });
        Ok(tokio_tungstenite::accept_async(ws_rx.await?).await?)
    }

    /// The daemon's lock is held while the capture of an offer's session starts. The candidates that connect the peer
    /// come and go through the signaling loop meanwhile, so the loop must not wait for that lock.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn signaling_goes_on_while_the_capture_of_an_offer_starts() -> anyhow::Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let controller = openuu_core::auth::MasterIdentity::generate();
        let mut ledger = LedgerStore::open_in_memory()?;
        ledger.upsert_trusted_device(&TrustedDeviceRecord {
            device_id: "dev-test".into(),
            name: "Mac".into(),
            platform: openuu_core::protocol::DevicePlatform::MacOs,
            pubkey_pem: controller.public_key_bytes().to_vec(),
            created_at: 1,
            last_seen_at: 1,
            revoked: false,
        })?;
        let bridge = Arc::new(PliTestBridge::new(None, Arc::new(AtomicI64::new(0))));
        let (_open, gate) = std::sync::mpsc::channel();
        *bridge.start_gate.lock().unwrap() = Some(gate);
        let daemon = Arc::new(Mutex::new(HostDaemon::new(
            ledger,
            HostIdentity::from_seed([7u8; 32]),
            Arc::clone(&bridge) as Arc<dyn SystemBridge>,
        )));
        let config = HostDaemonConfig {
            data_dir: std::env::temp_dir().join(format!("ou-ws-{}", rand::random::<u64>())),
            signal_url: format!("ws://{}/ws", listener.local_addr()?),
            host_id: "host-test".into(),
            host_name: "Test Mac".into(),
            bridge_bin: Default::default(),
            helper_bin: Default::default(),
        };
        // Made first: the host gives up a service that answers no ping for a while, and this can take long.
        let (sdp, client) = client_offer(false, false, Some(&viewport_handshake()), false).await?;
        let host = tokio::spawn(run_signaling_loop(daemon, config, broadcast::channel(4).0));
        let mut ws = timeout(Duration::from_secs(10), bare_service(listener)).await??;
        let text =
            |signal: &SignalMessage| Message::Text(serde_json::to_string(signal).unwrap().into());

        ws.send(text(&SignalMessage::ConnectHello {
            host_id: "host-test".into(),
            device_id: "dev-test".into(),
            device_cert_json: None,
            known_revocation_seq: None,
            resume: false,
        }))
        .await?;
        let nonce_b64 = loop {
            let heard = timeout(Duration::from_secs(10), ws.next())
                .await?
                .unwrap()?;
            if let Message::Text(json) = heard
                && let Ok(SignalMessage::ConnectChallenge { nonce_b64, .. }) =
                    serde_json::from_str(&json)
            {
                break nonce_b64;
            }
        };
        let nonce: [u8; 32] = STANDARD.decode(&nonce_b64)?.try_into().unwrap();
        let transcript = openuu_core::auth::device_auth_transcript("dev-test", &nonce);
        ws.send(text(&SignalMessage::ConnectResponse {
            host_id: "host-test".into(),
            device_id: "dev-test".into(),
            nonce_b64,
            device_sig_b64: STANDARD.encode(controller.sign(&transcript)),
        }))
        .await?;
        ws.send(text(&SignalMessage::Offer {
            host_id: "host-test".into(),
            device_id: "dev-test".into(),
            sdp,
        }))
        .await?;

        // The capture starts with the answer, and does not get far here. The loop goes on for longer than its periodic
        // look at the session after that.
        let mut until = None;
        let gives_up = Instant::now() + Duration::from_secs(60);
        while until.unwrap_or(gives_up) > Instant::now() {
            let asked = Instant::now();
            ws.send(Message::Ping(Vec::new().into())).await?;
            loop {
                match timeout(Duration::from_secs(60), ws.next())
                    .await?
                    .unwrap()?
                {
                    Message::Pong(_) => break,
                    Message::Text(json) => {
                        if let Ok(SignalMessage::Answer { .. }) = serde_json::from_str(&json) {
                            until.get_or_insert(Instant::now() + Duration::from_millis(1_500));
                        }
                    }
                    _ => {}
                }
            }
            let took = asked.elapsed();
            assert!(
                took < Duration::from_secs(10),
                "the loop stood still for {took:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(until.is_some(), "the offer was not answered");
        assert!(
            bridge.start_gate.lock().unwrap().is_none() && bridge.starts.lock().unwrap().is_empty(),
            "the capture was not starting, so nothing held the lock"
        );
        client.pc.close().await?;
        host.abort();
        Ok(())
    }

    #[tokio::test]
    async fn a_shared_mac_is_kept_awake_until_sharing_is_switched_off() -> anyhow::Result<()> {
        let data_dir = std::env::temp_dir().join(format!("ou-awake-{}", rand::random::<u64>()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let server = format!("http://{}", listener.local_addr()?);
        let set_sharing = |sharing| {
            ServiceSettings::update(&data_dir, |_| {
                let mut settings = ServiceSettings::new(&server, &"k".repeat(32))?;
                settings.sharing = sharing;
                Ok(settings)
            })
        };
        let bridge = Arc::new(PliTestBridge::new(None, Arc::new(AtomicI64::new(0))));
        let daemon = Arc::new(Mutex::new(HostDaemon::new(
            LedgerStore::open_in_memory()?,
            HostIdentity::from_seed([7u8; 32]),
            Arc::clone(&bridge) as Arc<dyn SystemBridge>,
        )));
        let config = HostDaemonConfig {
            data_dir: data_dir.clone(),
            signal_url: "ws://127.0.0.1:1/ws".into(),
            host_id: "host-test".into(),
            host_name: "Test Mac".into(),
            bridge_bin: Default::default(),
            helper_bin: Default::default(),
        };
        let media_tx = broadcast::channel(4).0;
        set_sharing(true).map_err(anyhow::Error::msg)?;
        let serving = tokio::spawn(run_signaling_loop(
            Arc::clone(&daemon),
            config.clone(),
            media_tx.clone(),
        ));
        let (stream, _) = listener.accept().await?;
        let mut socket = tokio_tungstenite::accept_async(stream).await?;
        let answering = tokio::spawn(async move { while socket.next().await.is_some() {} });
        eventually("a connected Mac keeps renewing that", || {
            bridge.renewals.load(Ordering::SeqCst) >= 3
        })
        .await;
        // The service goes away. A renewal is still what replaces a bridge that ended meanwhile.
        answering.abort();
        drop(listener);
        let renewed = bridge.renewals.load(Ordering::SeqCst);
        eventually("an outage does not stop the renewals", || {
            bridge.renewals.load(Ordering::SeqCst) >= renewed + 5
        })
        .await;
        serving.abort();
        let _ = serving.await;
        assert_eq!(*bridge.keep_awake.lock().unwrap(), [true]);

        // With sharing off the loop only waits to be told of a change.
        set_sharing(false).map_err(anyhow::Error::msg)?;
        let idle = tokio::spawn(run_signaling_loop(Arc::clone(&daemon), config, media_tx));
        eventually("sharing off lets the Mac sleep", || {
            *bridge.keep_awake.lock().unwrap() == [true, false]
        })
        .await;
        daemon
            .lock()
            .unwrap()
            .account_reload_notify
            .notify_waiters();
        timeout(Duration::from_secs(5), idle).await???;
        std::fs::remove_dir_all(&data_dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn a_signaling_socket_that_stops_answering_is_replaced() -> anyhow::Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let signaling = signaling_against(&listener).await?;
        let (stream, _) = listener.accept().await?;
        // Open and never read, so no ping is ever answered.
        let _held = tokio_tungstenite::accept_async(stream).await?;
        let (stream, _) = timeout(Duration::from_secs(20), listener.accept()).await??;
        let mut socket = tokio_tungstenite::accept_async(stream).await?;
        let hello = timeout(Duration::from_secs(5), socket.next())
            .await?
            .unwrap()?;
        assert!(matches!(
            serde_json::from_str(hello.to_text()?)?,
            SignalMessage::RegisterHost { .. }
        ));
        signaling.abort();
        Ok(())
    }

    /// The handshake a Mac controller sends, as the given device.
    fn handshake_as(device: &str) -> ControlMessage {
        serde_json::from_value(json!({
            "type": "handshake",
            "device_id": device,
            "platform": "mac_os",
            "viewport": {"width": 1920, "height": 1080, "scale": 1, "orientation": "landscape", "virtual_display": false}
        }))
        .unwrap()
    }

    fn viewport_handshake() -> ControlMessage {
        handshake_as("dev-test")
    }

    /// A frame of the lossless stream, made from a picture of noise: several messages long.
    fn encoded_picture() -> Vec<u8> {
        // A xorshift sequence: noise that does not compress, so the frame is several messages long.
        let mut state = 0x9e37_79b9u32;
        let picture: Vec<u8> = (0..256 * 160 * 4)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect();
        openuu_screen::Encoder::new(256, 160)
            .encode(&picture, 256 * 4, usize::MAX)
            .expect("a frame")
            .data
            .to_vec()
    }

    /// A controller's "screen" channel, opened as the Mac controller opens it: unordered. Its
    /// frames are put together from the messages that come over it.
    async fn open_screen_channel(
        pc: &RTCPeerConnection,
    ) -> anyhow::Result<mpsc::UnboundedReceiver<Vec<u8>>> {
        let channel = pc
            .create_data_channel(
                "screen",
                Some(RTCDataChannelInit {
                    ordered: Some(false),
                    ..Default::default()
                }),
            )
            .await?;
        let (open_tx, opened) = tokio::sync::oneshot::channel();
        channel.on_open(Box::new(move || {
            Box::pin(async move {
                let _ = open_tx.send(());
            })
        }));
        let (frames_tx, frames) = mpsc::unbounded_channel();
        let mut reassembly = openuu_screen::channel::Reassembly::default();
        channel.on_message(Box::new(move |msg| {
            if let Some(frame) = reassembly.push(&msg.data) {
                let _ = frames_tx.send(frame);
            }
            Box::pin(async {})
        }));
        timeout(Duration::from_secs(30), opened).await??;
        Ok(frames)
    }

    #[tokio::test]
    async fn a_controller_that_names_the_channel_exchange_reads_the_screen_stream_over_its_channel()
    -> anyhow::Result<()> {
        let mut peers = connect_media_peers(false).await?;
        peers.start_session().await?;
        peers
            .send(ControlMessage::ScreenCodec {
                version: openuu_screen::CHANNEL_EXCHANGE,
            })
            .await?;
        // Answered with the exchange the host uses (contract C3).
        let answer = timeout(Duration::from_secs(15), peers.replies.recv()).await?;
        assert_eq!(
            answer,
            Some(Ok(ControlMessage::ScreenCodec {
                version: openuu_screen::CHANNEL_EXCHANGE
            }))
        );
        assert_eq!(*peers.bridge.screen_codec.lock().unwrap(), [true]);

        // The keyframe the connection began with is a picture too: it is counted before the frame.
        let telemetry = Arc::clone(&peers.telemetry);
        eventually("the connection's keyframe is counted", || {
            telemetry.video_frames.load(Ordering::Relaxed) == 1
        })
        .await;
        let bytes_before = telemetry.video_bytes.load(Ordering::Relaxed);

        let mut frames = open_screen_channel(&peers.client_pc).await?;
        let frame = encoded_picture();
        let messages = openuu_screen::channel::messages(&frame, openuu_screen::channel::CHUNK);
        assert!(messages.len() > 1);
        peers.bridge.emit_screen(frame.clone());
        let received = timeout(Duration::from_secs(10), frames.recv()).await?;
        assert_eq!(received, Some(frame.clone()));
        // Counted like the frames on the video track, once they are sent.
        eventually("the frame is counted", || {
            telemetry.video_frames.load(Ordering::Relaxed) == 2
        })
        .await;
        assert_eq!(
            telemetry.video_bytes.load(Ordering::Relaxed),
            bytes_before + messages.iter().map(Vec::len).sum::<usize>() as u64
        );
        peers.close().await
    }

    /// The bridge sends again all at once what a controller lacks, and the controller puts only a few frames together at
    /// a time.
    #[tokio::test]
    async fn screen_frames_sent_at_once_arrive_whole() -> anyhow::Result<()> {
        let mut peers = connect_media_peers(false).await?;
        peers.start_session().await?;
        peers
            .send(ControlMessage::ScreenCodec {
                version: openuu_screen::CHANNEL_EXCHANGE,
            })
            .await?;
        timeout(Duration::from_secs(15), peers.replies.recv()).await?;
        let mut frames = open_screen_channel(&peers.client_pc).await?;
        let mut frame = encoded_picture();
        frame[2..6].copy_from_slice(&1u32.to_le_bytes());
        peers.bridge.emit_screen(frame.clone());
        timeout(Duration::from_secs(10), frames.recv()).await?;
        // The first one may have been made before the host had the channel.
        peers.bridge.screen_resends.lock().unwrap().clear();
        // More frames than the controller puts together at a time, each of several messages and all
        // of them within what may wait here.
        const FRAMES: u32 = 20;
        frame.truncate(3 * openuu_screen::channel::CHUNK - 1_000);
        assert!(frame.len() * (FRAMES as usize) < screen_link::BACKLOG);
        // None that starts the stream over, which would stand for those before it.
        frame[1] = 0;
        let mut missing: HashSet<u32> = (2..2 + FRAMES).collect();
        for seq in 2..2 + FRAMES {
            frame[2..6].copy_from_slice(&seq.to_le_bytes());
            peers.bridge.emit_screen(frame.clone());
        }
        let _ = timeout(Duration::from_secs(10), async {
            while !missing.is_empty()
                && let Some(frame) = frames.recv().await
            {
                missing.remove(&openuu_screen::seq_of(&frame).unwrap());
            }
        })
        .await;
        assert_eq!(missing, HashSet::new(), "frames that never came");
        assert_eq!(*peers.bridge.screen_resends.lock().unwrap(), []);
        peers.close().await
    }

    /// A large frame takes seconds on a slow link. What the rate and the person are told is what went out so far.
    #[tokio::test]
    async fn a_screen_frame_that_waits_for_the_link_counts_as_far_as_it_went() -> anyhow::Result<()>
    {
        let mut peers = connect_with(Connect {
            flaky: true,
            ..Default::default()
        })
        .await?;
        peers.start_session().await?;
        peers
            .send(ControlMessage::ScreenCodec {
                version: openuu_screen::CHANNEL_EXCHANGE,
            })
            .await?;
        timeout(Duration::from_secs(15), peers.replies.recv()).await?;
        let mut frames = open_screen_channel(&peers.client_pc).await?;
        let mut frame = encoded_picture();
        frame[2..6].copy_from_slice(&1u32.to_le_bytes());
        peers.bridge.emit_screen(frame.clone());
        timeout(Duration::from_secs(10), frames.recv()).await?;
        let telemetry = Arc::clone(&peers.telemetry);
        let sent = || telemetry.video_bytes.load(Ordering::Relaxed);
        let whole = frame.len() as u64;
        eventually("the first frame is counted", || sent() >= whole).await;

        let before = sent();
        let down = Arc::clone(&peers.path.as_ref().unwrap().down);
        down.store(true, Ordering::SeqCst);
        // Several times what fits into the channel while nothing leaves it.
        frame.resize(2 * screen_link::BACKLOG, 0);
        frame[2..6].copy_from_slice(&2u32.to_le_bytes());
        let whole = frame.len() as u64;
        peers.bridge.emit_screen(frame);
        eventually("the part that went counts", || sent() > before).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(sent() < before + whole, "all of it counts");
        down.store(false, Ordering::SeqCst);
        peers.close().await
    }

    /// The frames that found too many waiting are asked for once those have gone, also when nothing follows them: the
    /// screen may stand still from then on.
    #[tokio::test]
    async fn screen_frames_refused_in_a_burst_are_asked_for_once_it_has_gone() -> anyhow::Result<()>
    {
        let mut peers = connect_with(Connect {
            flaky: true,
            ..Default::default()
        })
        .await?;
        peers.start_session().await?;
        peers
            .send(ControlMessage::ScreenCodec {
                version: openuu_screen::CHANNEL_EXCHANGE,
            })
            .await?;
        timeout(Duration::from_secs(15), peers.replies.recv()).await?;
        let mut frames = open_screen_channel(&peers.client_pc).await?;
        let mut frame = encoded_picture();
        frame[2..6].copy_from_slice(&1u32.to_le_bytes());
        peers.bridge.emit_screen(frame.clone());
        timeout(Duration::from_secs(10), frames.recv()).await?;
        let asked = &peers.bridge.screen_resends;
        asked.lock().unwrap().clear();

        let down = Arc::clone(&peers.path.as_ref().unwrap().down);
        down.store(true, Ordering::SeqCst);
        let last = 4 + (screen_link::BACKLOG / frame.len()) as u32;
        for seq in 2..=last {
            frame[2..6].copy_from_slice(&seq.to_le_bytes());
            peers.bridge.emit_screen(frame.clone());
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            *asked.lock().unwrap(),
            [],
            "asked for while the link is choked"
        );
        down.store(false, Ordering::SeqCst);
        eventually("the refused frames are asked for", || {
            !asked.lock().unwrap().is_empty()
        })
        .await;
        let (from, to) = asked.lock().unwrap()[0];
        assert!(from > 2 && to == last, "{from}..={to} of 2..={last}");
        peers.close().await
    }

    /// A host runs for weeks and sees many sessions: one that has ended leaves nothing behind.
    #[tokio::test]
    async fn what_a_session_held_is_free_once_it_has_ended() -> anyhow::Result<()> {
        let mut peers = connect_media_peers(false).await?;
        peers.start_session().await?;
        peers
            .send(ControlMessage::ScreenCodec {
                version: openuu_screen::CHANNEL_EXCHANGE,
            })
            .await?;
        timeout(Duration::from_secs(15), peers.replies.recv()).await?;
        let mut frames = open_screen_channel(&peers.client_pc).await?;
        peers.bridge.emit_screen(encoded_picture());
        timeout(Duration::from_secs(10), frames.recv()).await?;

        let MediaPeers {
            host_pc,
            client_pc,
            host_ctrl,
            media_tx,
            bridge,
            ..
        } = peers;
        let control = Arc::downgrade(host_ctrl.lock().unwrap().as_ref().unwrap());
        let peer = Arc::downgrade(&host_pc);
        drop(host_ctrl);
        close_peer(host_pc).await?;
        client_pc.close().await?;
        eventually("the peer is free", || peer.strong_count() == 0).await;
        eventually("its control channel is free", || {
            control.strong_count() == 0
        })
        .await;
        drop((media_tx, bridge));
        Ok(())
    }

    /// A screen link is not kept alive by the channel it hands its frames to.
    #[tokio::test]
    async fn a_screen_link_is_not_kept_alive_by_its_own_channel() -> anyhow::Result<()> {
        let api = webrtc::api::APIBuilder::new().build();
        let pc = api.new_peer_connection(RTCConfiguration::default()).await?;
        let channel = pc.create_data_channel("screen", None).await?;
        let bridge: Arc<dyn SystemBridge> =
            Arc::new(PliTestBridge::new(None, Arc::new(AtomicI64::new(0))));
        let link = Arc::new(ScreenLink::default());
        let gone = Arc::downgrade(&link);
        link.attach(channel, bridge, Arc::new(AtomicBool::new(true)))
            .await;
        drop(link);
        let kept = gone.upgrade().is_some();
        pc.close().await?;
        assert!(!kept, "the link is kept alive by its own channel");
        Ok(())
    }

    /// Frames made in one burst reach the controller in the order they were made, on a runtime with threads to spare.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn screen_frames_made_in_one_burst_arrive_in_order() -> anyhow::Result<()> {
        let mut peers = connect_media_peers(false).await?;
        peers.start_session().await?;
        peers
            .send(ControlMessage::ScreenCodec {
                version: openuu_screen::CHANNEL_EXCHANGE,
            })
            .await?;
        timeout(Duration::from_secs(15), peers.replies.recv()).await?;
        let mut frames = open_screen_channel(&peers.client_pc).await?;
        let mut frame = encoded_picture();
        frame[2..6].copy_from_slice(&1u32.to_le_bytes());
        peers.bridge.emit_screen(frame.clone());
        timeout(Duration::from_secs(10), frames.recv()).await?;
        // The first one may have been made before the host had the channel.
        peers.bridge.screen_resends.lock().unwrap().clear();
        const FRAMES: u32 = 12;
        frame.truncate(3 * openuu_screen::channel::CHUNK - 1_000);
        // None that starts the stream over, which would stand for those before it.
        frame[1] = 0;
        for seq in 2..2 + FRAMES {
            frame[2..6].copy_from_slice(&seq.to_le_bytes());
            peers.bridge.emit_screen(frame.clone());
        }
        let mut arrived = Vec::new();
        let _ = timeout(Duration::from_secs(10), async {
            while arrived.len() < FRAMES as usize
                && let Some(frame) = frames.recv().await
            {
                arrived.push(openuu_screen::seq_of(&frame).unwrap());
            }
        })
        .await;
        assert_eq!(
            arrived,
            (2..2 + FRAMES).collect::<Vec<_>>(),
            "frames out of order, or missing"
        );
        assert_eq!(*peers.bridge.screen_resends.lock().unwrap(), []);
        peers.close().await
    }

    /// The video does not give way to a link that the lossless stream fills: that has its own pacer.
    #[tokio::test]
    async fn loss_beside_the_screen_channel_leaves_the_bitrate_alone() -> anyhow::Result<()> {
        let mut peers = connect_media_peers(false).await?;
        peers.start_session().await?;
        peers
            .send(ControlMessage::ScreenCodec {
                version: openuu_screen::CHANNEL_EXCHANGE,
            })
            .await?;
        timeout(Duration::from_secs(15), peers.replies.recv()).await?;
        let mut frames = open_screen_channel(&peers.client_pc).await?;
        let video = first_video_track(&mut peers).await?;
        let media_ssrc = video.ssrc();
        let drain = tokio::spawn(async move {
            loop {
                tokio::select! {
                    read = video.read_rtp() => if read.is_err() { break },
                    _ = frames.recv() => {}
                }
            }
        });
        let mut frame = encoded_picture();
        for seq in 1..=60u32 {
            let pts_us = peers.bridge.pts_us.fetch_add(16_666, Ordering::Relaxed);
            let mut annex_b = vec![0, 0, 0, 1, 0x61];
            annex_b.resize(3_000, 0xaa);
            peers
                .media_tx
                .send(MediaEvent::VideoH264 { pts_us, annex_b })?;
            if seq % 5 == 0 {
                frame[2..6].copy_from_slice(&(seq / 5).to_le_bytes());
                peers.bridge.emit_screen(frame.clone());
            }
            if seq % 10 == 0 {
                peers
                    .client_pc
                    .write_rtcp(&[Box::new(ReceiverReport {
                        ssrc: 42,
                        reports: vec![ReceptionReport {
                            ssrc: media_ssrc,
                            fraction_lost: 128,
                            ..Default::default()
                        }],
                        ..Default::default()
                    })])
                    .await?;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let bitrates = peers.bridge.bitrates.lock().unwrap().clone();
        assert!(
            bitrates.windows(2).all(|pair| pair[1] >= pair[0]),
            "cut: {bitrates:?}"
        );
        drain.abort();
        peers.close().await
    }

    #[tokio::test]
    async fn version_zero_ends_the_screen_stream_on_the_channel_and_on_the_track()
    -> anyhow::Result<()> {
        let mut peers = connect_media_peers(false).await?;
        peers.start_session().await?;
        peers
            .send(ControlMessage::ScreenCodec {
                version: openuu_screen::CHANNEL_EXCHANGE,
            })
            .await?;
        timeout(Duration::from_secs(15), peers.replies.recv()).await?;
        let mut frames = open_screen_channel(&peers.client_pc).await?;
        peers.bridge.emit_screen(encoded_picture());
        timeout(Duration::from_secs(10), frames.recv()).await?;

        peers
            .send(ControlMessage::ScreenCodec { version: 0 })
            .await?;
        let bridge = Arc::clone(&peers.bridge);
        eventually("the bridge stops the stream", || {
            *bridge.screen_codec.lock().unwrap() == [true, false]
        })
        .await;
        let telemetry = Arc::clone(&peers.telemetry);
        // The connection's keyframe and the frame sent above are both counted.
        eventually("the frames sent so far are counted", || {
            telemetry.video_frames.load(Ordering::Relaxed) == 2
        })
        .await;
        let sent = telemetry.video_frames.load(Ordering::Relaxed);
        peers.bridge.emit_screen(encoded_picture());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(telemetry.video_frames.load(Ordering::Relaxed), sent);
        assert!(frames.try_recv().is_err(), "a frame came after the end");
        peers.close().await
    }

    #[tokio::test]
    async fn a_frame_made_before_the_screen_channel_opens_is_recovered_once_it_is_open()
    -> anyhow::Result<()> {
        let mut peers = connect_media_peers(false).await?;
        peers.start_session().await?;
        peers
            .send(ControlMessage::ScreenCodec {
                version: openuu_screen::CHANNEL_EXCHANGE,
            })
            .await?;
        timeout(Duration::from_secs(15), peers.replies.recv()).await?;
        // The first picture is made before the controller has its channel.
        let frame = encoded_picture();
        let seq = openuu_screen::seq_of(&frame).expect("a frame has a number");
        peers.bridge.emit_screen(frame.clone());
        tokio::time::sleep(Duration::from_millis(200)).await;
        // Open, the host asks the bridge for what the controller lacks, and the frame comes.
        let mut frames = open_screen_channel(&peers.client_pc).await?;
        let received = timeout(Duration::from_secs(15), frames.recv()).await?;
        assert_eq!(received, Some(frame));
        assert_eq!(*peers.bridge.screen_resends.lock().unwrap(), [(seq, seq)]);
        peers.close().await
    }

    #[tokio::test]
    async fn the_first_connection_asks_for_a_keyframe_before_any_picture_is_asked_for()
    -> anyhow::Result<()> {
        let peers = connect_media_peers(false).await?;
        let bridge = Arc::clone(&peers.bridge);
        eventually("the first connection asks for a keyframe", || {
            bridge.keyframe_requests.load(Ordering::SeqCst) == 1
        })
        .await;
        peers.close().await
    }

    #[tokio::test]
    async fn the_handshake_in_the_offer_starts_the_capture_before_the_answer_is_applied()
    -> anyhow::Result<()> {
        let peers = connect_with(Connect {
            handshake: Some(viewport_handshake()),
            hold_answer: Duration::from_secs(2),
            ..Default::default()
        })
        .await?;
        assert!(
            peers.captured_before_answer,
            "the capture waited for the control channel"
        );
        peers.close().await
    }

    #[tokio::test]
    async fn the_same_handshake_over_the_channel_is_answered_without_starting_the_capture_again()
    -> anyhow::Result<()> {
        let mut peers = connect_with(Connect {
            handshake: Some(viewport_handshake()),
            ..Default::default()
        })
        .await?;
        peers.start_session().await?;
        assert_eq!(peers.bridge.starts.lock().unwrap().len(), 1);
        peers.close().await
    }

    #[tokio::test]
    async fn a_handshake_for_another_device_is_not_taken_from_the_offer() -> anyhow::Result<()> {
        let peers = connect_with(Connect {
            handshake: Some(handshake_as("dev-other")),
            hold_answer: Duration::from_millis(500),
            ..Default::default()
        })
        .await?;
        assert!(!peers.captured_before_answer);
        assert!(peers.bridge.starts.lock().unwrap().is_empty());
        peers.close().await
    }

    #[tokio::test]
    async fn a_locked_mac_refused_on_the_offer_is_refused_on_the_channel_as_it_is_today()
    -> anyhow::Result<()> {
        let mut peers = connect_with(Connect {
            handshake: Some(viewport_handshake()),
            locked: true,
            ..Default::default()
        })
        .await?;
        timeout(Duration::from_secs(30), peers.opened.take().unwrap()).await??;
        peers.ctrl_dc.send_text(viewport_handshake_json()).await?;
        let reply = timeout(Duration::from_secs(15), peers.replies.recv()).await?;
        assert_eq!(
            reply,
            Some(Ok(ControlMessage::SessionLocked {
                locked: true,
                controllable: false
            }))
        );
        assert!(peers.bridge.starts.lock().unwrap().is_empty());
        peers.close().await
    }

    /// The handshake as the Mac controller sends it over the control channel.
    fn viewport_handshake_json() -> String {
        json!({"type":"handshake", "device_id":"dev-test", "platform":"mac_os",
            "viewport":{"width":1920, "height":1080, "scale":1, "orientation":"landscape", "virtual_display":false}
        })
        .to_string()
    }

    #[tokio::test]
    async fn a_peer_that_never_comes_up_after_an_early_handshake_is_undone_as_a_lost_peer_is()
    -> anyhow::Result<()> {
        let peers = connect_with(Connect {
            handshake: Some(viewport_handshake()),
            no_answer: true,
            ..Default::default()
        })
        .await?;
        let bridge = Arc::clone(&peers.bridge);
        eventually("the capture starts for the offer", || {
            !bridge.starts.lock().unwrap().is_empty()
        })
        .await;
        // Not up in time: the peer is given up as a lost one is, so the session waits out the grace period.
        let alive = Arc::clone(&peers.peer_alive);
        eventually("the peer is given up", || !alive.load(Ordering::SeqCst)).await;
        assert!(matches!(
            peers.daemon.lock().unwrap().session.state(),
            openuu_core::session::SessionState::GracePeriod { .. }
        ));
        // Once the grace period has run out, the capture stops and the session ends.
        let stops = bridge.stops.load(Ordering::SeqCst);
        let ended = peers
            .daemon
            .lock()
            .unwrap()
            .tick_grace(now_millis() + openuu_core::session::RECONNECT_GRACE_MS)?;
        assert!(ended);
        assert!(matches!(
            peers.daemon.lock().unwrap().session.state(),
            openuu_core::session::SessionState::Ended
        ));
        assert!(bridge.stops.load(Ordering::SeqCst) > stops);
        peers.host_pc.close().await?;
        peers.client_pc.close().await?;
        Ok(())
    }

    /// Writes what the test prints in the table of `the_first_picture_timeline`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "a measurement: run with --ignored --nocapture"]
    async fn the_first_picture_timeline_with_and_without_the_handshake_in_the_offer()
    -> anyhow::Result<()> {
        // A STUN server that never answers, as one the network cannot reach.
        let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
        let silent_stun = vec![RTCIceServer {
            urls: vec![format!("stun:{}", silent.local_addr()?)],
            ..Default::default()
        }];
        println!(
            "| ICE servers | handshake | answer after offer | first video packet after offer |"
        );
        println!("|---|---|---|---|");
        for (ice, ice_name) in [(Vec::new(), "none"), (silent_stun, "silent STUN")] {
            for in_offer in [false, true] {
                let mut peers = connect_with(Connect {
                    handshake: in_offer.then(viewport_handshake),
                    link: Duration::from_millis(25),
                    shake: true,
                    ice: ice.clone(),
                    loopback: true,
                    capture: Duration::from_millis(300),
                    ..Default::default()
                })
                .await?;
                // The picture flows from the moment the capture has started.
                let bridge = Arc::clone(&peers.bridge);
                let media_tx = peers.media_tx.clone();
                let feeder = tokio::spawn(async move {
                    let mut pts_us = 0;
                    loop {
                        if !bridge.starts.lock().unwrap().is_empty() {
                            pts_us += 16_666;
                            let _ = media_tx.send(MediaEvent::VideoH264 {
                                pts_us,
                                annex_b: vec![0, 0, 0, 1, 0x61, 0x11],
                            });
                        }
                        tokio::time::sleep(Duration::from_millis(16)).await;
                    }
                });
                // The first picture the capture made. A keyframe the connection asks for comes first
                // on the track, and it is not made by the capture.
                let track = timeout(Duration::from_secs(20), peers.track_rx.recv())
                    .await?
                    .expect("a video track");
                timeout(Duration::from_secs(20), async {
                    loop {
                        let (packet, _) = track.read_rtp().await?;
                        if packet.payload.as_ref() == [0x61, 0x11] {
                            break Ok::<(), webrtc::Error>(());
                        }
                    }
                })
                .await??;
                let first_packet = peers.offered.elapsed();
                feeder.abort();
                println!(
                    "| {ice_name} | {} | {} ms | {} ms |",
                    if in_offer {
                        "in the offer"
                    } else {
                        "on the channel"
                    },
                    peers.answer_after.as_millis(),
                    first_packet.as_millis()
                );
                peers.close().await?;
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_readiness_checked_at_the_signature_serves_the_offer_while_it_is_fresh()
    -> anyhow::Result<()> {
        let bridge = Arc::new(PliTestBridge::new(None, Arc::new(AtomicI64::new(0))));
        let daemon = Arc::new(Mutex::new(HostDaemon::new(
            LedgerStore::open_in_memory()?,
            HostIdentity::from_seed([7u8; 32]),
            Arc::clone(&bridge) as Arc<dyn SystemBridge>,
        )));
        let prepared = offer::Readiness::start(Arc::clone(&daemon));
        let checks = Arc::clone(&bridge);
        eventually("the check at the signature is made", || {
            checks.status_checks.load(Ordering::SeqCst) == 1
        })
        .await;
        // Fresh: the offer takes the answer it already has.
        offer::offer_readiness(Some(prepared), &daemon).await?;
        assert_eq!(bridge.status_checks.load(Ordering::SeqCst), 1);
        // An answer that is more than 2 s old is not what the host says now: it is not used, and the
        // check is made again. The stale check's own result would refuse, so it shows if it is used.
        let stale = offer::Readiness {
            started: Instant::now() - Duration::from_secs(3),
            check: tokio::spawn(async { Err(DaemonError::SessionLocked) }),
        };
        offer::offer_readiness(Some(stale), &daemon).await?;
        assert_eq!(bridge.status_checks.load(Ordering::SeqCst), 2);
        Ok(())
    }

    /// A check that another controller's session overtook says nothing about this Mac.
    #[tokio::test]
    async fn a_readiness_check_overtaken_by_a_session_is_made_again() -> anyhow::Result<()> {
        let bridge = Arc::new(PliTestBridge::new(None, Arc::new(AtomicI64::new(0))));
        let daemon = Arc::new(Mutex::new(HostDaemon::new(
            LedgerStore::open_in_memory()?,
            HostIdentity::from_seed([7u8; 32]),
            Arc::clone(&bridge) as Arc<dyn SystemBridge>,
        )));
        let overtaken = offer::Readiness {
            started: Instant::now(),
            check: tokio::spawn(async { Err(DaemonError::Auth("session changed".into())) }),
        };
        offer::offer_readiness(Some(overtaken), &daemon).await?;
        assert_eq!(bridge.status_checks.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_readiness_check_and_the_ice_servers_are_fetched_in_parallel() {
        let bridge = Arc::new(PliTestBridge::new(None, Arc::new(AtomicI64::new(0))));
        *bridge.status_delay.lock().unwrap() = Duration::from_millis(300);
        let daemon = Arc::new(Mutex::new(HostDaemon::new(
            LedgerStore::open_in_memory().unwrap(),
            HostIdentity::from_seed([7u8; 32]),
            Arc::clone(&bridge) as Arc<dyn SystemBridge>,
        )));
        let started = Instant::now();
        let (ready, servers) = offer::ready_and_ice(None, true, &daemon, async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            vec![RTCIceServer::default()]
        })
        .await;
        let took = started.elapsed();
        assert!(ready.is_ok());
        assert_eq!(servers.len(), 1);
        assert!(
            took < Duration::from_millis(550),
            "took {took:?}: fetched one after the other"
        );
    }

    #[tokio::test]
    async fn an_answering_signaling_socket_is_pinged_and_kept() -> anyhow::Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let signaling = signaling_against(&listener).await?;
        let (stream, _) = listener.accept().await?;
        let mut socket = tokio_tungstenite::accept_async(stream).await?;
        let mut pings = 0;
        // Reading answers each ping. This lasts well past the silence limit.
        let _ = timeout(SIGNAL_SILENCE + Duration::from_secs(2), async {
            while let Some(Ok(message)) = socket.next().await {
                pings += usize::from(message.is_ping());
            }
        })
        .await;
        assert!(pings >= 5, "only {pings} pings");
        assert!(!signaling.is_finished(), "a live socket was dropped");
        signaling.abort();
        Ok(())
    }
}

#[cfg(test)]
mod app_catalog_tests {
    use super::*;
    use openuu_core::protocol::MAX_CONTROL_FRAME_BYTES;

    #[test]
    fn application_catalog_batches_fit_the_control_frame_limit() {
        let mut apps: Vec<_> = (0..65)
            .map(|index| AppSummary {
                app_id: format!("{index}{}", "\\".repeat(250)),
                name: "\"".repeat(MAX_APP_NAME_BYTES),
                running: false,
            })
            .collect();
        apps.push(AppSummary {
            app_id: "invalid\nidentifier".into(),
            name: "Invalid".into(),
            running: false,
        });
        let responses = app_list_responses(42, Ok(apps));
        assert_eq!(responses.len(), 3);
        let mut total = 0;
        for (index, response) in responses.iter().enumerate() {
            assert!(serde_json::to_vec(response).unwrap().len() <= MAX_CONTROL_FRAME_BYTES);
            let ControlMessage::AppList {
                request_id,
                apps,
                done,
                error,
            } = response
            else {
                panic!("unexpected catalog response");
            };
            assert_eq!(*request_id, 42);
            assert_eq!(*done, index == 2);
            assert_eq!(error.is_some(), index == 2);
            total += apps.len();
        }
        assert_eq!(total, 65);
    }

    #[test]
    fn application_catalog_hides_bridge_error_details() {
        let responses = app_list_responses(7, Err(DaemonError::Bridge("private detail".into())));
        assert!(matches!(
            &responses[..],
            [ControlMessage::AppList { request_id: 7, apps, done: true, error: Some(message) }]
                if apps.is_empty() && !message.contains("private detail")
        ));
    }

    #[test]
    fn window_listing_failure_still_answers_with_an_error_frame() {
        let failure = window_list_response(Err(DaemonError::Bridge("private detail".into())));
        assert!(matches!(
            failure,
            ControlMessage::WindowList { windows, error: Some(message) }
                if windows.is_empty() && !message.contains("private detail")
        ));

        let success = window_list_response(Ok(vec![WindowSummary {
            window_id: 42,
            pid: 1001,
            app_name: "Safari".into(),
            title: "Docs".into(),
            is_on_virtual_display: true,
        }]));
        assert!(matches!(
            success,
            ControlMessage::WindowList { error: None, .. }
        ));
    }
}
