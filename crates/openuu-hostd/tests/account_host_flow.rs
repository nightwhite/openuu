mod common;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signer as _, SigningKey};
use futures_util::{SinkExt as _, StreamExt as _};
use openuu_core::account::{
    DeviceCapabilities, DeviceCertParams, DeviceCertificate, OwnerId, RevocationEvent,
};
use openuu_core::auth::{
    DeviceSubkeyVerifyingKey, HostIdentity, MasterIdentity, device_auth_transcript,
};
use openuu_core::input::DisplayRect;
use openuu_core::ledger::{
    HostAccountBinding, LedgerStore, PlacedWindowRecord, SavedDisplayModeRecord,
};
use openuu_core::protocol::{
    AppSummary, ControlMessage, DeviceActor, DevicePlatform, EndReason, Orientation, PairWindow,
    SignalMessage, ViewportSpec,
};
use openuu_core::session::{RECONNECT_GRACE_MS, SessionState};
use openuu_core::virtual_display::DisplayModePlan;
use openuu_hostd::bridge_ipc::MediaEvent;
use openuu_hostd::webrtc_peer::run_signaling_loop;
use openuu_hostd::{
    BridgePermissions, DaemonError, HostDaemon, HostDaemonConfig, SystemBridge, WindowSnapshot,
};
use openuu_server::testsupport::TestDatabase;
use openuu_server::webauthn::WebAuthnConfig;
use openuu_server::{AppState, SignalConfig, build_router};
use serde_json::{Value, json};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message;
use webrtc::api::media_engine::MediaEngine;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::{API, APIBuilder};
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
use webrtc::ice::mdns::MulticastDnsMode;
use webrtc::ice::network_type::NetworkType;
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp_transceiver::RTCRtpTransceiverInit;
use webrtc::rtp_transceiver::rtp_codec::RTPCodecType;
use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;

struct MockBridge {
    calls: Mutex<Vec<String>>,
    capture_stopped: AtomicBool,
    capture_lost: AtomicBool,
    fail_start: AtomicBool,
    /// A window pair is being captured, so no desktop is.
    pair: AtomicBool,
    pair_stop: AtomicBool,
    /// What the last status query saw of that, which is how the real bridge learns it.
    pair_stop_seen: AtomicBool,
    stop_as_pair_starts: AtomicBool,
    status_queries: AtomicUsize,
    status_delay_ms: AtomicU64,
    windows: Vec<WindowSnapshot>,
    modes: Vec<SavedDisplayModeRecord>,
}

impl MockBridge {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            capture_stopped: AtomicBool::new(false),
            capture_lost: AtomicBool::new(false),
            fail_start: AtomicBool::new(false),
            pair: AtomicBool::new(false),
            pair_stop: AtomicBool::new(false),
            pair_stop_seen: AtomicBool::new(false),
            stop_as_pair_starts: AtomicBool::new(false),
            status_queries: AtomicUsize::new(0),
            status_delay_ms: AtomicU64::new(0),
            windows: [101, 102]
                .map(|window_id| WindowSnapshot {
                    window_id,
                    pid: 500,
                    app_name: "Safari".into(),
                    title: "Docs".into(),
                    x: 100.0,
                    y: 80.0,
                    width: 1200.0,
                    height: 800.0,
                    was_fullscreen: false,
                    was_minimized: false,
                    is_on_virtual_display: false,
                })
                .into(),
            modes: vec![SavedDisplayModeRecord {
                display_id: 1,
                mode_json: r#"{"width":2560,"height":1440}"#.into(),
                saved_at: 1000,
            }],
        }
    }

    fn log(&self, s: impl Into<String>) {
        self.calls.lock().unwrap().push(s.into());
    }
}

impl SystemBridge for MockBridge {
    fn check_permissions(&self) -> Result<BridgePermissions, DaemonError> {
        Ok(BridgePermissions {
            screen_recording: true,
            accessibility: true,
            screen_locked: false,
        })
    }

    fn check_session_status(&self) -> Result<(BridgePermissions, Option<bool>), DaemonError> {
        let stopped =
            self.capture_stopped.load(Ordering::SeqCst) || self.pair.load(Ordering::SeqCst);
        self.pair_stop_seen
            .store(self.pair_stop.load(Ordering::SeqCst), Ordering::SeqCst);
        self.status_queries.fetch_add(1, Ordering::SeqCst);
        // The answer can be on its way for a while after the bridge has looked.
        std::thread::sleep(Duration::from_millis(
            self.status_delay_ms.load(Ordering::SeqCst),
        ));
        Ok((self.check_permissions()?, stopped.then_some(false)))
    }

    fn capture_lost(&self) -> bool {
        self.capture_lost.load(Ordering::SeqCst)
    }

    fn pair_stopped_by_user(&self) -> bool {
        self.pair_stop_seen.load(Ordering::SeqCst)
    }

    fn start_window_pair(
        &self,
        _display_id: u32,
        _windows: &[PairWindow; 2],
    ) -> Result<(), DaemonError> {
        self.log("start_window_pair");
        if self.stop_as_pair_starts.load(Ordering::SeqCst) {
            self.pair_stop.store(true, Ordering::SeqCst);
            return Err(DaemonError::Bridge("the pictures were stopped".into()));
        }
        self.pair.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn set_keep_awake(&self, enabled: bool) -> Result<(), DaemonError> {
        self.log(format!("keep_awake:{enabled}"));
        Ok(())
    }

    fn list_display_modes(&self) -> Result<Vec<SavedDisplayModeRecord>, DaemonError> {
        Ok(self.modes.clone())
    }

    fn list_apps(&self) -> Result<Vec<AppSummary>, DaemonError> {
        Ok(Vec::new())
    }

    fn launch_app(&self, _app_id: &str) -> Result<i32, DaemonError> {
        Err(DaemonError::Bridge("application not found".into()))
    }

    fn list_windows(
        &self,
        _virtual_display_id: Option<u32>,
    ) -> Result<Vec<WindowSnapshot>, DaemonError> {
        Ok(self.windows.clone())
    }

    fn display_bounds(&self, _display_id: u32) -> Result<DisplayRect, DaemonError> {
        Ok(DisplayRect {
            x: 0.0,
            y: 0.0,
            width: 540.0,
            height: 1170.0,
        })
    }

    fn create_virtual_display(
        &self,
        _plan: &DisplayModePlan,
        name: &str,
    ) -> Result<u32, DaemonError> {
        self.log(format!("create_virtual_display:{name}"));
        Ok(99)
    }

    fn reshape_virtual_display(
        &self,
        display_id: u32,
        _plan: &DisplayModePlan,
    ) -> Result<(), DaemonError> {
        self.log(format!("reshape:{display_id}"));
        Ok(())
    }

    fn move_window(
        &self,
        _pid: i32,
        window_id: u32,
        display_id: u32,
        _bottom_inset: f64,
        _font_steps: i32,
    ) -> Result<bool, DaemonError> {
        self.log(format!("move_window:{window_id}->{display_id}"));
        Ok(true)
    }

    fn undo_font(&self, _pid: i32, window_id: u32, steps: i32) -> Result<(), DaemonError> {
        self.log(format!("undo_font:{window_id}:{steps}"));
        Ok(())
    }

    fn restore_window(&self, record: &PlacedWindowRecord) -> Result<bool, DaemonError> {
        self.log(format!("restore_window:{}", record.window_id));
        Ok(true)
    }

    fn restore_display_mode(&self, mode: &SavedDisplayModeRecord) -> Result<bool, DaemonError> {
        self.log(format!("restore_display_mode:{}", mode.display_id));
        Ok(true)
    }

    fn retire_virtual_display(&self, screen_id: u32) -> Result<bool, DaemonError> {
        self.log(format!("retire_virtual_display:{screen_id}"));
        Ok(true)
    }

    fn inject_action(
        &self,
        _action: &openuu_core::input::InjectedAction,
    ) -> Result<(), DaemonError> {
        Ok(())
    }

    fn start_media(&self, _display_id: u32, _width: u32, _height: u32) -> Result<(), DaemonError> {
        if self.fail_start.load(Ordering::SeqCst) {
            // A start stops the capture before it, so one that fails leaves none.
            self.capture_stopped.store(true, Ordering::SeqCst);
            return Err(DaemonError::Bridge("the capture did not start".into()));
        }
        // A new capture: what was said of a pair before it no longer holds.
        self.pair.store(false, Ordering::SeqCst);
        self.pair_stop.store(false, Ordering::SeqCst);
        self.log("start_media");
        Ok(())
    }

    fn reconfigure_media(
        &self,
        _display_id: u32,
        _width: u32,
        _height: u32,
    ) -> Result<(), DaemonError> {
        Ok(())
    }

    fn stop_media(&self) -> Result<(), DaemonError> {
        self.log("stop_media");
        Ok(())
    }

    fn request_keyframe(&self) -> Result<(), DaemonError> {
        self.log("request_keyframe");
        Ok(())
    }

    fn set_clipboard(&self, _text: &str) -> Result<(), DaemonError> {
        Ok(())
    }

    fn release_stuck_inputs_on_recovery(&self) -> Result<(), DaemonError> {
        Ok(())
    }
}

/// What a test waits for that something else is about. It takes a second, and longer on a busy machine.
const HANGS: Duration = Duration::from_secs(30);

/// Poll an async condition until it holds or the timeout elapses.
/// Storage-backed signal operations cross a real network boundary now (PostgreSQL),
/// so fixed sleeps are not a reliable synchronization mechanism on a loaded machine.
async fn wait_until<F, Fut>(timeout: Duration, mut cond: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let start = std::time::Instant::now();
    loop {
        if cond().await {
            return true;
        }
        if start.elapsed() >= timeout {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn spawn_signal() -> (
    SocketAddr,
    AppState,
    tokio::task::JoinHandle<()>,
    TestDatabase,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let test_db = TestDatabase::new().await;
    let cfg = SignalConfig {
        bind_addr: addr,
        stun_urls: Vec::new(),
        turn_urls: Vec::new(),
        turn_shared_secret: None,
        turn_ttl_secs: 600,
        database_url: test_db.database_url().to_string(),
        webauthn: WebAuthnConfig::default(),
        allow_legacy_mode: false,
        trust_proxy_headers: false,
    };
    let state = AppState::new(cfg).await.unwrap();
    let app = build_router(state.clone());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, state, task, test_db)
}

async fn recovery_login(http: &reqwest::Client, base: &str, owner: &MasterIdentity) -> String {
    let owner_pk_b64 = STANDARD.encode(owner.public_key_bytes());
    let ch: Value = http
        .post(format!("{base}/v2/auth/recovery/challenge"))
        .json(&json!({ "owner_pubkey_b64": owner_pk_b64 }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let challenge_bytes = STANDARD
        .decode(ch["challenge_b64"].as_str().unwrap())
        .unwrap();
    let sig = owner.sign(&challenge_bytes);
    let resp: Value = http
        .post(format!("{base}/v2/auth/recovery/verify"))
        .json(&json!({
            "challenge_id": ch["challenge_id"].as_str().unwrap(),
            "owner_pubkey_b64": owner_pk_b64,
            "signature_b64": STANDARD.encode(sig),
            "create_if_missing": true,
            "display_name": "测试账户",
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    resp["session_token"].as_str().unwrap().to_string()
}

async fn device_login(
    http: &reqwest::Client,
    base: &str,
    device_id: &str,
    actor: &str,
    sk: &SigningKey,
) -> String {
    let ch: Value = http
        .post(format!("{base}/v2/auth/device/challenge"))
        .json(&json!({ "device_id": device_id, "actor": actor }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let nonce = STANDARD.decode(ch["nonce_b64"].as_str().unwrap()).unwrap();
    let sig = sk.sign(&nonce);
    let resp: Value = http
        .post(format!("{base}/v2/auth/device/verify"))
        .json(&json!({
            "challenge_id": ch["challenge_id"].as_str().unwrap(),
            "device_id": device_id,
            "actor": actor,
            "signature_b64": STANDARD.encode(sig.to_bytes()),
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    resp["session_token"].as_str().unwrap().to_string()
}

struct TestRig {
    base: String,
    ws_url: String,
    http: reqwest::Client,
    owner: MasterIdentity,
    owner_tok: String,
    host_identity: HostIdentity,
    daemon: Arc<Mutex<HostDaemon>>,
    bridge: Arc<MockBridge>,
    media_tx: broadcast::Sender<MediaEvent>,
    host_cfg: HostDaemonConfig,
    signal_state: AppState,
    signal_task: tokio::task::JoinHandle<()>,
    #[allow(dead_code)]
    test_db: TestDatabase,
}

async fn setup_rig(sharing_enabled: bool) -> TestRig {
    let (addr, signal_state, signal_task, test_db) = spawn_signal().await;
    let base = format!("http://{addr}");
    let ws_url = format!("ws://{addr}/ws");
    let http = reqwest::Client::new();
    let owner = MasterIdentity::generate();
    let owner_id = OwnerId::from_owner_pubkey(&owner.public_key_bytes());
    let owner_tok = recovery_login(&http, &base, &owner).await;

    let host_identity = HostIdentity::generate();
    let mac_ctrl_sk = SigningKey::generate(&mut rand::rngs::OsRng);
    let host_cert = DeviceCertificate::sign(
        &owner,
        DeviceCertParams {
            cert_version: 1,
            device_id: "dev_mac_host".into(),
            device_pubkey: DeviceSubkeyVerifyingKey::Ed25519(
                mac_ctrl_sk.verifying_key().to_bytes(),
            ),
            host_pubkey_b64: Some(STANDARD.encode(host_identity.public_key_bytes())),
            platform: DevicePlatform::MacOs,
            capabilities: DeviceCapabilities {
                can_be_controlled: true,
                can_control: true,
            },
            issued_at_unix: 1_733_280_000,
        },
    );
    http.post(format!("{base}/v2/devices/enroll"))
        .bearer_auth(&owner_tok)
        .json(&json!({ "display_name": "Studio Mac", "device_cert": host_cert }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let mut store = LedgerStore::open_in_memory().unwrap();
    store
        .bind_host_account_clearing_legacy(&HostAccountBinding {
            owner_id: owner_id.as_str().to_string(),
            owner_pubkey_b64: STANDARD.encode(owner.public_key_bytes()),
            device_id: "dev_mac_host".into(),
            signal_url: ws_url.clone(),
            display_name: "Studio Mac".into(),
            sharing_enabled,
            device_cert_json: serde_json::to_string(&host_cert).unwrap(),
            bound_at: 1_733_280_000,
        })
        .unwrap();

    let bridge = Arc::new(MockBridge::new());
    let daemon = Arc::new(Mutex::new(HostDaemon::new(
        store,
        host_identity.clone(),
        Arc::clone(&bridge) as Arc<dyn SystemBridge>,
    )));
    let (media_tx, _) = broadcast::channel(16);
    let host_cfg = HostDaemonConfig {
        data_dir: PathBuf::from("/tmp/openuu-acct-test"),
        signal_url: ws_url.clone(),
        host_id: "dev_mac_host".into(),
        host_name: "Studio Mac".into(),
        bridge_bin: PathBuf::from("/bin/true"),
        helper_bin: PathBuf::from("/bin/true"),
    };

    TestRig {
        base,
        ws_url,
        http,
        owner,
        owner_tok,
        host_identity,
        daemon,
        bridge,
        media_tx,
        host_cfg,
        signal_state,
        signal_task,
        test_db,
    }
}

async fn enroll_controller(
    rig: &TestRig,
    device_id: &str,
) -> (SigningKey, DeviceCertificate, String) {
    let sk = SigningKey::generate(&mut rand::rngs::OsRng);
    let cert = DeviceCertificate::sign(
        &rig.owner,
        DeviceCertParams {
            cert_version: 1,
            device_id: device_id.into(),
            device_pubkey: DeviceSubkeyVerifyingKey::Ed25519(sk.verifying_key().to_bytes()),
            host_pubkey_b64: None,
            platform: DevicePlatform::Ios,
            capabilities: DeviceCapabilities {
                can_be_controlled: false,
                can_control: true,
            },
            issued_at_unix: 1_733_280_001,
        },
    );
    rig.http
        .post(format!("{}/v2/devices/enroll", rig.base))
        .bearer_auth(&rig.owner_tok)
        .json(&json!({ "display_name": device_id, "device_cert": cert }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let tok = device_login(&rig.http, &rig.base, device_id, "controller", &sk).await;
    (sk, cert, tok)
}

async fn next_non_directory_msg(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> SignalMessage {
    for _ in 0..8 {
        let txt = tokio::time::timeout(HANGS, ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap();
        let parsed: SignalMessage = serde_json::from_str(&txt).unwrap();
        if !matches!(
            parsed,
            SignalMessage::DeviceDirectorySnapshot { .. }
                | SignalMessage::DevicePresenceChanged { .. }
                | SignalMessage::DeviceRenamed { .. }
                | SignalMessage::RevocationSync { .. }
        ) {
            return parsed;
        }
    }
    panic!("did not receive expected signaling reply");
}

async fn wait_host_online(rig: &TestRig) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if let Ok(resp) = rig
            .http
            .get(format!("{}/v2/devices", rig.base))
            .bearer_auth(&rig.owner_tok)
            .send()
            .await
            && let Ok(val) = resp.json::<serde_json::Value>().await
            && let Some(devs) = val["devices"].as_array()
            && devs
                .iter()
                .any(|d| d["device_id"] == "dev_mac_host" && d["online"] == true)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("host dev_mac_host did not come online within 5s");
}

async fn wait_condition<F: Fn() -> bool>(timeout: Duration, pred: F) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if pred() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    pred()
}

#[tokio::test]
async fn account_bound_host_authenticates_autonomously_and_accepts_certified_controller_without_qr()
{
    let rig = setup_rig(true).await;
    let loop_task = tokio::spawn(run_signaling_loop(
        Arc::clone(&rig.daemon),
        rig.host_cfg.clone(),
        rig.media_tx.clone(),
    ));
    wait_host_online(&rig).await;

    // Brand-new controller with zero prior QR pairing
    let (ctrl_sk, ctrl_cert, ctrl_tok) = enroll_controller(&rig, "dev_iphone_new").await;
    let (mut ctrl_ws, _) = tokio_tungstenite::connect_async(&rig.ws_url).await.unwrap();
    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::AuthSession {
                session_token: ctrl_tok,
                device_id: "dev_iphone_new".into(),
                actor: DeviceActor::Controller,
                last_revocation_seq: 0,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let _snap = ctrl_ws.next().await.unwrap().unwrap();

    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::ConnectHello {
                host_id: "dev_mac_host".into(),
                device_id: "dev_iphone_new".into(),
                device_cert_json: Some(serde_json::to_string(&ctrl_cert).unwrap()),
                known_revocation_seq: Some(0),
                resume: false,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();

    let challenge = next_non_directory_msg(&mut ctrl_ws).await;
    let (nonce_b64, host_pubkey_b64, host_sig_b64) = match challenge {
        SignalMessage::ConnectChallenge {
            nonce_b64,
            host_pubkey_b64,
            host_sig_b64,
            ..
        } => (nonce_b64, host_pubkey_b64, host_sig_b64),
        other => panic!("expected ConnectChallenge, got {other:?}"),
    };
    let nonce_arr: [u8; 32] = STANDARD.decode(&nonce_b64).unwrap().try_into().unwrap();
    let host_pk_arr: [u8; 32] = STANDARD
        .decode(&host_pubkey_b64)
        .unwrap()
        .try_into()
        .unwrap();
    let host_sig = STANDARD.decode(&host_sig_b64).unwrap();
    rig.host_identity
        .pinned()
        .verify_host_handshake(&host_pk_arr, &nonce_arr, "dev_iphone_new", &host_sig)
        .unwrap();

    let transcript = device_auth_transcript("dev_iphone_new", &nonce_arr);
    let dev_sig = ctrl_sk.sign(&transcript);
    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::ConnectResponse {
                host_id: "dev_mac_host".into(),
                device_id: "dev_iphone_new".into(),
                nonce_b64,
                device_sig_b64: STANDARD.encode(dev_sig.to_bytes()),
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();

    // Send WebRTC Offer -> host accepts and returns Answer without QR pairing
    let api = APIBuilder::new()
        .with_setting_engine(loopback_settings())
        .build();
    let pc = Arc::new(
        api.new_peer_connection(RTCConfiguration::default())
            .await
            .unwrap(),
    );
    let _dc = pc.create_data_channel("control", None).await.unwrap();
    let offer = pc.create_offer(None).await.unwrap();
    pc.set_local_description(offer.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::Offer {
                host_id: "dev_mac_host".into(),
                device_id: "dev_iphone_new".into(),
                sdp: offer.sdp,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();

    let mut got_answer = false;
    for _ in 0..64 {
        let msg = next_non_directory_msg(&mut ctrl_ws).await;
        match msg {
            SignalMessage::Answer { .. } => {
                got_answer = true;
                break;
            }
            SignalMessage::IceCandidate { .. } => continue,
            other => {
                panic!("expected WebRTC Answer after zero-QR account cert auth, got {other:?}")
            }
        }
    }
    assert!(got_answer, "expected WebRTC Answer within 64 frames");

    let _ = pc.close().await;
    loop_task.abort();
    rig.signal_task.abort();
}

#[tokio::test]
async fn account_bound_host_rejects_uncertified_legacy_connect_and_forged_cert() {
    let rig = setup_rig(true).await;
    let loop_task = tokio::spawn(run_signaling_loop(
        Arc::clone(&rig.daemon),
        rig.host_cfg.clone(),
        rig.media_tx.clone(),
    ));
    wait_host_online(&rig).await;

    let (_sk, _cert, tok) = enroll_controller(&rig, "dev_ctrl_bad").await;
    let (mut ctrl_ws, _) = tokio_tungstenite::connect_async(&rig.ws_url).await.unwrap();
    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::AuthSession {
                session_token: tok,
                device_id: "dev_ctrl_bad".into(),
                actor: DeviceActor::Controller,
                last_revocation_seq: 0,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let _ = ctrl_ws.next().await.unwrap().unwrap();

    // 1. Missing certificate -> account_cert_required
    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::ConnectHello {
                host_id: "dev_mac_host".into(),
                device_id: "dev_ctrl_bad".into(),
                device_cert_json: None,
                known_revocation_seq: None,
                resume: false,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let err1 = next_non_directory_msg(&mut ctrl_ws).await;
    assert!(
        matches!(err1, SignalMessage::Error { ref code, .. } if code == "account_cert_required"),
        "expected account_cert_required, got {err1:?}"
    );

    // 2. Forged certificate signed by another master -> invalid_device_cert
    let attacker = MasterIdentity::generate();
    let forged = DeviceCertificate::sign(
        &attacker,
        DeviceCertParams {
            cert_version: 1,
            device_id: "dev_ctrl_bad".into(),
            device_pubkey: DeviceSubkeyVerifyingKey::Ed25519([7u8; 32]),
            host_pubkey_b64: None,
            platform: DevicePlatform::Ios,
            capabilities: DeviceCapabilities {
                can_be_controlled: false,
                can_control: true,
            },
            issued_at_unix: 1_733_280_010,
        },
    );
    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::ConnectHello {
                host_id: "dev_mac_host".into(),
                device_id: "dev_ctrl_bad".into(),
                device_cert_json: Some(serde_json::to_string(&forged).unwrap()),
                known_revocation_seq: Some(0),
                resume: false,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let err2 = next_non_directory_msg(&mut ctrl_ws).await;
    assert!(
        matches!(err2, SignalMessage::Error { ref code, .. } if code == "invalid_device_cert"),
        "expected invalid_device_cert, got {err2:?}"
    );

    loop_task.abort();
    rig.signal_task.abort();
}

#[tokio::test]
async fn host_respects_sharing_disabled_toggle_and_rejects_with_sharing_disabled() {
    let rig = setup_rig(false).await;
    let loop_task = tokio::spawn(run_signaling_loop(
        Arc::clone(&rig.daemon),
        rig.host_cfg.clone(),
        rig.media_tx.clone(),
    ));
    wait_host_online(&rig).await;

    let (_sk, cert, tok) = enroll_controller(&rig, "dev_ctrl_blocked").await;
    let (mut ctrl_ws, _) = tokio_tungstenite::connect_async(&rig.ws_url).await.unwrap();
    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::AuthSession {
                session_token: tok,
                device_id: "dev_ctrl_blocked".into(),
                actor: DeviceActor::Controller,
                last_revocation_seq: 0,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let _ = ctrl_ws.next().await.unwrap().unwrap();

    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::ConnectHello {
                host_id: "dev_mac_host".into(),
                device_id: "dev_ctrl_blocked".into(),
                device_cert_json: Some(serde_json::to_string(&cert).unwrap()),
                known_revocation_seq: Some(0),
                resume: false,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let err = next_non_directory_msg(&mut ctrl_ws).await;
    assert!(
        matches!(err, SignalMessage::Error { ref code, .. } if code == "sharing_disabled"),
        "expected sharing_disabled, got {err:?}"
    );

    loop_task.abort();
    rig.signal_task.abort();
}

#[tokio::test]
async fn live_revocation_sync_aborts_active_session_and_restores_windows() {
    let rig = setup_rig(true).await;
    let loop_task = tokio::spawn(run_signaling_loop(
        Arc::clone(&rig.daemon),
        rig.host_cfg.clone(),
        rig.media_tx.clone(),
    ));
    wait_host_online(&rig).await;

    let (ctrl_sk, ctrl_cert, ctrl_tok) = enroll_controller(&rig, "dev_active_phone").await;
    let (mut ctrl_ws, _) = tokio_tungstenite::connect_async(&rig.ws_url).await.unwrap();
    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::AuthSession {
                session_token: ctrl_tok,
                device_id: "dev_active_phone".into(),
                actor: DeviceActor::Controller,
                last_revocation_seq: 0,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let _ = ctrl_ws.next().await.unwrap().unwrap();

    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::ConnectHello {
                host_id: "dev_mac_host".into(),
                device_id: "dev_active_phone".into(),
                device_cert_json: Some(serde_json::to_string(&ctrl_cert).unwrap()),
                known_revocation_seq: Some(0),
                resume: false,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let nonce_b64 = match next_non_directory_msg(&mut ctrl_ws).await {
        SignalMessage::ConnectChallenge { nonce_b64, .. } => nonce_b64,
        other => panic!("expected ConnectChallenge, got {other:?}"),
    };
    let nonce_arr: [u8; 32] = STANDARD.decode(&nonce_b64).unwrap().try_into().unwrap();
    let dev_sig = ctrl_sk.sign(&device_auth_transcript("dev_active_phone", &nonce_arr));
    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::ConnectResponse {
                host_id: "dev_mac_host".into(),
                device_id: "dev_active_phone".into(),
                nonce_b64,
                device_sig_b64: STANDARD.encode(dev_sig.to_bytes()),
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();

    let api = APIBuilder::new()
        .with_setting_engine(loopback_settings())
        .build();
    let pc = Arc::new(
        api.new_peer_connection(RTCConfiguration::default())
            .await
            .unwrap(),
    );
    let ctrl_dc = pc.create_data_channel("control", None).await.unwrap();
    let (open_tx, mut open_rx) = tokio::sync::mpsc::channel::<()>(2);
    ctrl_dc.on_open(Box::new(move || {
        let tx = open_tx.clone();
        Box::pin(async move {
            let _ = tx.send(()).await;
        })
    }));
    let (ice_tx, mut ice_rx) = tokio::sync::mpsc::channel::<SignalMessage>(16);
    pc.on_ice_candidate(Box::new(move |c| {
        let tx = ice_tx.clone();
        Box::pin(async move {
            if let Some(c) = c
                && let Ok(jc) = c.to_json()
            {
                let _ = tx
                    .send(SignalMessage::IceCandidate {
                        host_id: "dev_mac_host".into(),
                        device_id: "dev_active_phone".into(),
                        candidate: jc.candidate,
                        sdp_mid: jc.sdp_mid,
                        sdp_mline_index: jc.sdp_mline_index,
                    })
                    .await;
            }
        })
    }));

    let offer = pc.create_offer(None).await.unwrap();
    pc.set_local_description(offer.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::Offer {
                host_id: "dev_mac_host".into(),
                device_id: "dev_active_phone".into(),
                sdp: offer.sdp,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();

    let deadline = tokio::time::sleep(HANGS);
    tokio::pin!(deadline);
    let mut got_ans = false;
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for control DataChannel open"),
            Some(_) = open_rx.recv() => break,
            Some(cand) = ice_rx.recv() => {
                ctrl_ws.send(Message::Text(serde_json::to_string(&cand).unwrap().into())).await.unwrap();
            }
            Some(Ok(Message::Text(txt))) = ctrl_ws.next() => {
                match serde_json::from_str::<SignalMessage>(&txt).unwrap() {
                    SignalMessage::Answer { sdp, .. } if !got_ans => {
                        got_ans = true;
                        pc.set_remote_description(RTCSessionDescription::answer(sdp).unwrap()).await.unwrap();
                    }
                    SignalMessage::IceCandidate { candidate, sdp_mid, sdp_mline_index, .. } => {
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

    // Trigger virtual display creation via Handshake
    let hs = ControlMessage::Handshake {
        device_id: "dev_active_phone".into(),
        platform: DevicePlatform::Ios,
        viewport: ViewportSpec {
            width: 1320,
            height: 2868,
            scale: 3.0,
            orientation: Orientation::Portrait,
            virtual_display: true,
        },
    };
    ctrl_dc
        .send(&serde_json::to_vec(&hs).unwrap().into())
        .await
        .unwrap();
    assert!(
        wait_condition(Duration::from_secs(5), || {
            rig.bridge
                .calls
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.starts_with("create_virtual_display:"))
        })
        .await,
        "expected create_virtual_display bridge call: {:?}",
        rig.bridge.calls.lock().unwrap()
    );

    // Revoke the active phone via Signal API -> host receives RevocationSync, aborts session, and retires virtual display!
    let ev = RevocationEvent::sign(&rig.owner, 1, "dev_active_phone".into(), 1_733_280_100);
    rig.http
        .post(format!(
            "{}/v2/devices/dev_active_phone/revoke/finish",
            rig.base
        ))
        .bearer_auth(&rig.owner_tok)
        .json(&json!({ "event": ev }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    assert!(
        wait_condition(Duration::from_secs(5), || {
            rig.bridge
                .calls
                .lock()
                .unwrap()
                .iter()
                .any(|c| c == "retire_virtual_display:99")
        })
        .await,
        "revoking active controller must abort session and retire virtual display: {:?}",
        rig.bridge.calls.lock().unwrap()
    );

    let _ = pc.close().await;
    loop_task.abort();
    rig.signal_task.abort();
}

#[tokio::test]
async fn offline_host_reconnect_applies_missed_revocation_before_accepting_connect_hello() {
    let rig = setup_rig(true).await;

    // Enroll a device and revoke it BEFORE host connects!
    let (_rev_sk, rev_cert, _rev_tok) = enroll_controller(&rig, "dev_revoked_offline").await;
    let ev = RevocationEvent::sign(&rig.owner, 1, "dev_revoked_offline".into(), 1_733_280_200);
    rig.http
        .post(format!(
            "{}/v2/devices/dev_revoked_offline/revoke/finish",
            rig.base
        ))
        .bearer_auth(&rig.owner_tok)
        .json(&json!({ "event": ev }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    // Also enroll a non-revoked device whose WS we will use to try presenting the revoked cert (or verify ledger directly)
    let (_ok_sk, ok_cert, ok_tok) = enroll_controller(&rig, "dev_valid_phone").await;

    // Now start host loop -> must sync snapshot, persist seq=1, send RevocationAck(1)
    let loop_task = tokio::spawn(run_signaling_loop(
        Arc::clone(&rig.daemon),
        rig.host_cfg.clone(),
        rig.media_tx.clone(),
    ));
    assert!(
        wait_condition(Duration::from_secs(5), || {
            let d = rig.daemon.lock().unwrap();
            let ledger = d.ledger.lock().unwrap();
            ledger.max_revocation_seq().unwrap_or(0) == 1
        })
        .await,
        "host ledger did not sync seq=1 within 5s"
    );

    // Host ledger must have persisted seq=1 and marked dev_revoked_offline as revoked!
    {
        let d = rig.daemon.lock().unwrap();
        let ledger = d.ledger.lock().unwrap();
        assert_eq!(ledger.max_revocation_seq().unwrap(), 1);
        assert!(
            ledger
                .is_account_device_revoked("dev_revoked_offline")
                .unwrap()
        );
        assert!(!ledger.is_account_device_revoked("dev_valid_phone").unwrap());
    }

    // Valid controller is accepted immediately after host completes RevocationAck(1)
    let (mut ctrl_ws, _) = tokio_tungstenite::connect_async(&rig.ws_url).await.unwrap();
    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::AuthSession {
                session_token: ok_tok,
                device_id: "dev_valid_phone".into(),
                actor: DeviceActor::Controller,
                last_revocation_seq: 1,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let _ = ctrl_ws.next().await.unwrap().unwrap();

    // Presenting revoked device's certificate from another socket is rejected (cert device_id mismatch -> invalid_device_cert)
    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::ConnectHello {
                host_id: "dev_mac_host".into(),
                device_id: "dev_valid_phone".into(),
                device_cert_json: Some(serde_json::to_string(&rev_cert).unwrap()),
                known_revocation_seq: Some(1),
                resume: false,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let mismatch_err = next_non_directory_msg(&mut ctrl_ws).await;
    assert!(matches!(
        mismatch_err,
        SignalMessage::Error { ref code, .. } if code == "invalid_device_cert"
    ));

    // Presenting valid device's own cert succeeds with ConnectChallenge
    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::ConnectHello {
                host_id: "dev_mac_host".into(),
                device_id: "dev_valid_phone".into(),
                device_cert_json: Some(serde_json::to_string(&ok_cert).unwrap()),
                known_revocation_seq: Some(1),
                resume: false,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let ch = next_non_directory_msg(&mut ctrl_ws).await;
    assert!(matches!(ch, SignalMessage::ConnectChallenge { .. }));

    loop_task.abort();
    rig.signal_task.abort();
}

#[tokio::test]
async fn host_self_revocation_verifies_signed_event_and_unbinds_local_account() {
    let rig = setup_rig(true).await;
    let loop_task = tokio::spawn(run_signaling_loop(
        Arc::clone(&rig.daemon),
        rig.host_cfg.clone(),
        rig.media_tx.clone(),
    ));
    wait_host_online(&rig).await;

    // Owner revokes the Mac host itself -> signal delivers signed RevocationSync before close,
    // hostd verifies owner signature, unbinds local account binding, and exits signaling loop.
    let self_ev = RevocationEvent::sign(&rig.owner, 1, "dev_mac_host".into(), 1_733_280_300);
    rig.http
        .post(format!(
            "{}/v2/devices/dev_mac_host/revoke/finish",
            rig.base
        ))
        .bearer_auth(&rig.owner_tok)
        .json(&json!({ "event": self_ev }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    assert!(
        wait_condition(Duration::from_secs(5), || {
            let d = rig.daemon.lock().unwrap();
            let ledger = d.ledger.lock().unwrap();
            ledger.get_host_account_binding().ok().flatten().is_none()
        })
        .await,
        "hostd must clear host_account_binding after verified self-revocation"
    );

    let loop_res = tokio::time::timeout(Duration::from_secs(3), loop_task)
        .await
        .expect("signaling loop should exit promptly after self-revocation")
        .expect("loop task should not panic");
    assert!(
        loop_res.is_ok(),
        "self-revocation should exit cleanly without retry loop error, got: {loop_res:?}"
    );
    rig.signal_task.abort();
}

#[tokio::test]
async fn host_catches_up_revocations_when_connect_hello_has_higher_known_revocation_seq() {
    let rig = setup_rig(true).await;
    let (_rev_sk, rev_cert, _rev_tok) = enroll_controller(&rig, "dev_target_revoked").await;
    let (_ok_sk, ok_cert, ok_tok) = enroll_controller(&rig, "dev_ahead_phone").await;

    let loop_task = tokio::spawn(run_signaling_loop(
        Arc::clone(&rig.daemon),
        rig.host_cfg.clone(),
        rig.media_tx.clone(),
    ));
    wait_host_online(&rig).await;

    // Connect a controller WS first while revocation seq is 0
    let (mut ctrl_ws, _) = tokio_tungstenite::connect_async(&rig.ws_url).await.unwrap();
    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::AuthSession {
                session_token: ok_tok,
                device_id: "dev_ahead_phone".into(),
                actor: DeviceActor::Controller,
                last_revocation_seq: 0,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let _ = ctrl_ws.next().await.unwrap().unwrap();

    // Send ConnectHello advertising known_revocation_seq=5 when server only has seq=0:
    // host must attempt HTTP catch-up and FAIL CLOSED with host_syncing because local_seq < 5!
    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::ConnectHello {
                host_id: "dev_mac_host".into(),
                device_id: "dev_ahead_phone".into(),
                device_cert_json: Some(serde_json::to_string(&ok_cert).unwrap()),
                known_revocation_seq: Some(5),
                resume: false,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let reply = next_non_directory_msg(&mut ctrl_ws).await;
    assert!(
        matches!(reply, SignalMessage::Error { ref code, .. } if code == "host_syncing"),
        "expected fail-closed host_syncing when host cannot catch up to known_revocation_seq=5, got {reply:?}"
    );
    let _ = rev_cert;

    loop_task.abort();
    rig.signal_task.abort();
}

#[tokio::test]
async fn host_catches_up_via_v2_revocations_even_after_host_token_expires() {
    let rig = setup_rig(true).await;
    let (_rev_sk, rev_cert, _rev_tok) = enroll_controller(&rig, "dev_target_revoked").await;
    let (_ok_sk, ok_cert, ok_tok) = enroll_controller(&rig, "dev_ahead_phone").await;

    let loop_task = tokio::spawn(run_signaling_loop(
        Arc::clone(&rig.daemon),
        rig.host_cfg.clone(),
        rig.media_tx.clone(),
    ));
    wait_host_online(&rig).await;

    // Connect controller WS first before clearing server sessions to simulate 24h expiry of host token
    let (mut ctrl_ws, _) = tokio_tungstenite::connect_async(&rig.ws_url).await.unwrap();
    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::AuthSession {
                session_token: ok_tok,
                device_id: "dev_ahead_phone".into(),
                actor: DeviceActor::Controller,
                last_revocation_seq: 0,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let _ = ctrl_ws.next().await.unwrap().unwrap();

    // Persist a signed revocation directly in server storage (simulating a missed broadcast)
    // AND expire all existing bearer tokens in memory to also prove 401 token refresh!
    let rev_ev = RevocationEvent::sign(&rig.owner, 1, "dev_target_revoked".into(), 1_733_280_500);
    rig.signal_state
        .storage
        .finish_revocation(
            &OwnerId::from_owner_pubkey(&rig.owner.public_key_bytes()),
            &rev_ev,
        )
        .await
        .unwrap();
    rig.signal_state.sessions.write().await.clear();

    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::ConnectHello {
                host_id: "dev_mac_host".into(),
                device_id: "dev_ahead_phone".into(),
                device_cert_json: Some(serde_json::to_string(&ok_cert).unwrap()),
                known_revocation_seq: Some(1),
                resume: false,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let reply = next_non_directory_msg(&mut ctrl_ws).await;
    assert!(
        matches!(reply, SignalMessage::ConnectChallenge { .. }),
        "expected ConnectChallenge after 401 refresh + /v2/revocations catch-up, got {reply:?}"
    );

    {
        let d = rig.daemon.lock().unwrap();
        let ledger = d.ledger.lock().unwrap();
        assert_eq!(ledger.max_revocation_seq().unwrap(), 1);
        assert!(
            ledger
                .is_account_device_revoked("dev_target_revoked")
                .unwrap()
        );
    }
    let _ = rev_cert;

    loop_task.abort();
    rig.signal_task.abort();
}

#[tokio::test]
async fn host_revoked_while_offline_unbinds_on_startup_403_and_exits_cleanly() {
    let rig = setup_rig(true).await;
    let self_ev = RevocationEvent::sign(&rig.owner, 1, "dev_mac_host".into(), 1_733_280_600);
    rig.http
        .post(format!(
            "{}/v2/devices/dev_mac_host/revoke/finish",
            rig.base
        ))
        .bearer_auth(&rig.owner_tok)
        .json(&json!({ "event": self_ev }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    tokio::time::timeout(
        Duration::from_secs(3),
        run_signaling_loop(
            Arc::clone(&rig.daemon),
            rig.host_cfg.clone(),
            rig.media_tx.clone(),
        ),
    )
    .await
    .expect("offline-revoked host loop should return promptly")
    .expect("offline-revoked host must unbind and exit cleanly rather than retry 403 forever");

    let d = rig.daemon.lock().unwrap();
    let ledger = d.ledger.lock().unwrap();
    assert!(
        ledger.get_host_account_binding().unwrap().is_none(),
        "offline-revoked host must clear local host_account_binding on 403 device_revoked"
    );
    rig.signal_task.abort();
}

#[tokio::test]
async fn host_event_signal_preserves_notify_fired_before_changed_await() {
    let sig = openuu_hostd::EventSignal::new();
    let mut rx = sig.subscribe();
    sig.notify_waiters();
    tokio::time::timeout(Duration::from_millis(200), rx.changed())
        .await
        .expect("wakeup fired before changed().await must never be dropped")
        .unwrap();
}

#[tokio::test]
async fn host_preserves_remote_rename_across_local_sharing_toggle() {
    let rig = setup_rig(true).await;
    let loop_task = tokio::spawn(run_signaling_loop(
        Arc::clone(&rig.daemon),
        rig.host_cfg.clone(),
        rig.media_tx.clone(),
    ));
    tokio::time::sleep(Duration::from_millis(250)).await;

    // Another device renames the Mac via PATCH /v2/devices/dev_mac_host
    rig.http
        .patch(format!("{}/v2/devices/dev_mac_host", rig.base))
        .bearer_auth(&rig.owner_tok)
        .json(&json!({ "display_name": "Remote Renamed Studio" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    // Wait until hostd receives DeviceRenamed and persists it to its ledger
    let renamed = wait_until(Duration::from_secs(5), || {
        let daemon = Arc::clone(&rig.daemon);
        async move {
            let d = daemon.lock().unwrap();
            let ledger = d.ledger.lock().unwrap();
            ledger
                .get_host_account_binding()
                .ok()
                .flatten()
                .is_some_and(|b| b.display_name == "Remote Renamed Studio")
        }
    })
    .await;
    assert!(
        renamed,
        "hostd must persist remote DeviceRenamed into local ledger"
    );

    // Now toggle sharing locally (SetSharingEnabled -> account_reload_notify)
    {
        let d = rig.daemon.lock().unwrap();
        let mut ledger = d.ledger.lock().unwrap();
        ledger.set_host_sharing_enabled(false).unwrap();
        d.account_reload_notify.notify_waiters();
    }

    // Server must end up with "Remote Renamed Studio" (NOT reverted to "Studio Mac")
    // AND sharing_enabled=false once hostd's PATCH lands. Storage now lives behind a
    // real PostgreSQL round trip, so poll instead of assuming a fixed propagation delay.
    let final_state_ok = wait_until(Duration::from_secs(10), || {
        let http = rig.http.clone();
        let base = rig.base.clone();
        let tok = rig.owner_tok.clone();
        async move {
            let dir: Value = http
                .get(format!("{base}/v2/devices"))
                .bearer_auth(&tok)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            let entry = dir["devices"]
                .as_array()
                .unwrap()
                .iter()
                .find(|d| d["device_id"].as_str() == Some("dev_mac_host"))
                .cloned();
            entry.is_some_and(|e| {
                e["display_name"].as_str() == Some("Remote Renamed Studio")
                    && e["sharing_enabled"].as_bool() == Some(false)
            })
        }
    })
    .await;
    assert!(
        final_state_ok,
        "local sharing toggle must reach the server without reverting the remote rename"
    );

    loop_task.abort();
    rig.signal_task.abort();
}

/// A certified phone that has signed in to the service and proven itself to the host.
struct Phone {
    device_id: &'static str,
    key: SigningKey,
    cert: String,
    ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
}

fn signal(signal: SignalMessage) -> Message {
    Message::Text(serde_json::to_string(&signal).unwrap().into())
}

impl Phone {
    async fn sign_in(
        rig: &TestRig,
        trusted_owner: &MasterIdentity,
        device_id: &'static str,
    ) -> Self {
        let (key, _, token) = enroll_controller(rig, device_id).await;
        let cert = DeviceCertificate::sign(
            trusted_owner,
            DeviceCertParams {
                cert_version: 1,
                device_id: device_id.into(),
                device_pubkey: DeviceSubkeyVerifyingKey::Ed25519(key.verifying_key().to_bytes()),
                host_pubkey_b64: None,
                platform: DevicePlatform::Ios,
                capabilities: DeviceCapabilities {
                    can_be_controlled: false,
                    can_control: true,
                },
                issued_at_unix: 1_733_280_001,
            },
        );
        let (mut ws, _) = tokio_tungstenite::connect_async(&rig.ws_url).await.unwrap();
        ws.send(signal(SignalMessage::AuthSession {
            session_token: token,
            device_id: device_id.into(),
            actor: DeviceActor::Controller,
            last_revocation_seq: 0,
        }))
        .await
        .unwrap();
        let _snapshot = ws.next().await.unwrap().unwrap();
        let cert = serde_json::to_string(&cert).unwrap();
        let mut phone = Self {
            device_id,
            key,
            cert,
            ws,
        };
        phone.prove(false).await;
        phone
    }

    /// The next answer to this phone, past what an earlier connection left on the way.
    async fn reply(&mut self) -> SignalMessage {
        loop {
            match next_non_directory_msg(&mut self.ws).await {
                SignalMessage::Answer { .. }
                | SignalMessage::IceCandidate { .. }
                | SignalMessage::TakeoverNotice { .. } => {}
                reply => return reply,
            }
        }
    }

    /// Asks for the Mac. `resume` says that the app is reconnecting by itself.
    async fn hello(&mut self, resume: bool) -> SignalMessage {
        self.ws
            .send(signal(SignalMessage::ConnectHello {
                host_id: "dev_mac_host".into(),
                device_id: self.device_id.into(),
                device_cert_json: Some(self.cert.clone()),
                known_revocation_seq: Some(0),
                resume,
            }))
            .await
            .unwrap();
        self.reply().await
    }

    /// Says hello and proves who it is, as before every new connection.
    async fn prove(&mut self, resume: bool) {
        let reply = self.hello(resume).await;
        let SignalMessage::ConnectChallenge {
            nonce_b64,
            resume: honoured,
            ..
        } = reply
        else {
            panic!("expected ConnectChallenge, got {reply:?}");
        };
        // An automatic reconnect goes on only when the host says that it knows about them.
        assert_eq!(honoured, resume);
        let nonce: [u8; 32] = STANDARD.decode(&nonce_b64).unwrap().try_into().unwrap();
        let proof = self
            .key
            .sign(&device_auth_transcript(self.device_id, &nonce));
        self.ws
            .send(signal(SignalMessage::ConnectResponse {
                host_id: "dev_mac_host".into(),
                device_id: self.device_id.into(),
                nonce_b64,
                device_sig_b64: STANDARD.encode(proof.to_bytes()),
            }))
            .await
            .unwrap();
    }

    /// The code with which the host turns down an automatic reconnect.
    async fn refusal(&mut self) -> String {
        match self.hello(true).await {
            SignalMessage::Error { code, .. } => code,
            other => panic!("the reconnect was not refused: {other:?}"),
        }
    }

    /// A new peer whose control channel is open. It has not sent its handshake.
    async fn connect(&mut self) -> Connection {
        self.connect_receiving(
            APIBuilder::new()
                .with_setting_engine(loopback_settings())
                .build(),
            &[],
        )
        .await
    }

    /// A peer as the iPad offers it, which can take two pictures side by side.
    async fn connect_for_pairs(&mut self) -> Connection {
        let mut engine = MediaEngine::default();
        engine.register_default_codecs().unwrap();
        let api = APIBuilder::new()
            .with_setting_engine(loopback_settings())
            .with_media_engine(engine)
            .build();
        let video = RTPCodecType::Video;
        self.connect_receiving(api, &[video, RTPCodecType::Audio, video])
            .await
    }

    async fn connect_receiving(&mut self, api: API, kinds: &[RTPCodecType]) -> Connection {
        self.connect_by(api, kinds, None, false).await
    }

    /// A controller that opens the "screen" channel as a Mac does, with its packets through `relay`.
    async fn connect_over(&mut self, relay: &UdpCut) -> Connection {
        self.connect_by(
            APIBuilder::new()
                .with_setting_engine(loopback_settings())
                .build(),
            &[],
            Some(relay),
            true,
        )
        .await
    }

    async fn connect_by(
        &mut self,
        api: API,
        kinds: &[RTPCodecType],
        relay: Option<&UdpCut>,
        screen: bool,
    ) -> Connection {
        let pc = Arc::new(
            api.new_peer_connection(RTCConfiguration::default())
                .await
                .unwrap(),
        );
        for &kind in kinds {
            let receive_only = RTCRtpTransceiverInit {
                direction: RTCRtpTransceiverDirection::Recvonly,
                send_encodings: Vec::new(),
            };
            pc.add_transceiver_from_kind(kind, Some(receive_only))
                .await
                .unwrap();
        }
        let control = pc.create_data_channel("control", None).await.unwrap();
        let screen_frames = Arc::new(AtomicUsize::new(0));
        if screen {
            let unordered = RTCDataChannelInit {
                ordered: Some(false),
                ..Default::default()
            };
            let channel = pc
                .create_data_channel("screen", Some(unordered))
                .await
                .unwrap();
            let counted = Arc::clone(&screen_frames);
            channel.on_message(Box::new(move |_| {
                counted.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {})
            }));
        }
        let (open_tx, mut opened) = tokio::sync::mpsc::channel::<()>(2);
        control.on_open(Box::new(move || {
            let _ = open_tx.try_send(());
            Box::pin(async {})
        }));
        let (heard_tx, heard) = tokio::sync::mpsc::unbounded_channel();
        let closed_tx = heard_tx.clone();
        control.on_message(Box::new(move |message| {
            let _ = heard_tx.send(Some(ControlMessage::decode_checked(&message.data).unwrap()));
            Box::pin(async {})
        }));
        control.on_close(Box::new(move || {
            let _ = closed_tx.send(None);
            Box::pin(async {})
        }));
        let offer = pc.create_offer(None).await.unwrap();
        let mut gathered = pc.gathering_complete_promise().await;
        pc.set_local_description(offer).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(8), gathered.recv()).await;
        let sdp = pc.local_description().await.unwrap().sdp;
        match relay {
            Some(relay) => {
                self.ws
                    .send(signal(SignalMessage::Offer {
                        host_id: "dev_mac_host".into(),
                        device_id: self.device_id.into(),
                        sdp: without_candidates(&sdp),
                    }))
                    .await
                    .unwrap();
                self.ws
                    .send(signal(SignalMessage::IceCandidate {
                        host_id: "dev_mac_host".into(),
                        device_id: self.device_id.into(),
                        candidate: relay.candidate_for_host(),
                        sdp_mid: Some("0".into()),
                        sdp_mline_index: Some(0),
                    }))
                    .await
                    .unwrap();
            }
            None => self
                .ws
                .send(signal(SignalMessage::Offer {
                    host_id: "dev_mac_host".into(),
                    device_id: self.device_id.into(),
                    sdp,
                }))
                .await
                .unwrap(),
        }
        // The answer comes first; anything the host trickles after it is added too. Through a relay the
        // host's candidates are its address alone, the relay's.
        let deadline = tokio::time::sleep(HANGS);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => panic!("the control channel did not open"),
                _ = opened.recv() => break,
                Some(Ok(Message::Text(text))) = self.ws.next() => match serde_json::from_str(&text).unwrap() {
                    SignalMessage::Answer { sdp, .. } => {
                        let sdp = match relay {
                            Some(_) => without_candidates(&sdp),
                            None => sdp,
                        };
                        pc.set_remote_description(RTCSessionDescription::answer(sdp).unwrap())
                            .await
                            .unwrap();
                        if let Some(relay) = relay {
                            pc.add_ice_candidate(relay.candidate_for_controller())
                                .await
                                .unwrap();
                        }
                    }
                    SignalMessage::IceCandidate { candidate, sdp_mid, sdp_mline_index, .. }
                        if relay.is_none() =>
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
                    _ => {}
                },
            }
        }
        Connection {
            device_id: self.device_id,
            pc,
            control,
            heard,
            screen_frames,
        }
    }
}

struct Connection {
    device_id: &'static str,
    pc: Arc<RTCPeerConnection>,
    control: Arc<RTCDataChannel>,
    /// What the control channel hears, and `None` when the host has closed it.
    heard: tokio::sync::mpsc::UnboundedReceiver<Option<ControlMessage>>,
    /// How many messages the "screen" channel has heard, when the controller opened one.
    screen_frames: Arc<AtomicUsize>,
}

/// The way between a controller and the host, through a relay of two sockets that a test can cut. Each end is
/// given the relay's address for the other, so no packet goes around it.
struct UdpCut {
    /// The socket the host sends to, and the controller's packets come out of.
    host_face: Arc<UdpSocket>,
    /// The socket the controller sends to, and the host's packets come out of.
    controller_face: Arc<UdpSocket>,
    down: Arc<AtomicBool>,
}

impl UdpCut {
    async fn new() -> Self {
        let host_face = Arc::new(UdpSocket::bind("0.0.0.0:0").await.unwrap());
        let controller_face = Arc::new(UdpSocket::bind("0.0.0.0:0").await.unwrap());
        let down = Arc::new(AtomicBool::new(false));
        let host_at = Arc::new(Mutex::new(Vec::new()));
        let controller_at = Arc::new(Mutex::new(Vec::new()));
        // Each way learns its senders from the packets it carries, and sends to all of the other end's: an end sends
        // from every address of the machine, and one whose source is rewritten on the way hears nothing.
        for (from, out, seen, reached) in [
            (
                Arc::clone(&host_face),
                Arc::clone(&controller_face),
                Arc::clone(&host_at),
                Arc::clone(&controller_at),
            ),
            (
                Arc::clone(&controller_face),
                Arc::clone(&host_face),
                Arc::clone(&controller_at),
                Arc::clone(&host_at),
            ),
        ] {
            let down = Arc::clone(&down);
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 65536];
                while let Ok((len, source)) = from.recv_from(&mut buffer).await {
                    {
                        let mut known = seen.lock().unwrap();
                        if !known.contains(&source) {
                            known.push(source);
                        }
                    }
                    if down.load(Ordering::SeqCst) {
                        continue;
                    }
                    let to = reached.lock().unwrap().clone();
                    for at in to {
                        let _ = out.send_to(&buffer[..len], at).await;
                    }
                }
            });
        }
        Self {
            host_face,
            controller_face,
            down,
        }
    }

    /// Drops every packet both ways, as a network that has gone does without a word.
    fn cut(&self) {
        self.down.store(true, Ordering::SeqCst);
    }

    /// The candidate that puts the controller at the relay, as the host is told it.
    fn candidate_for_host(&self) -> String {
        candidate_at(self.host_face.local_addr().unwrap().port())
    }

    /// The candidate that puts the host at the relay, as the controller is told it.
    fn candidate_for_controller(&self) -> RTCIceCandidateInit {
        RTCIceCandidateInit {
            candidate: candidate_at(self.controller_face.local_addr().unwrap().port()),
            sdp_mid: Some("0".into()),
            sdp_mline_index: Some(0),
            username_fragment: None,
        }
    }
}

/// The settings of a controller in these tests: loopback only, over UDP and IPv4, without multicast DNS. The same
/// as the clipboard tests use.
fn loopback_settings() -> SettingEngine {
    let mut settings = SettingEngine::default();
    settings.set_ice_multicast_dns_mode(MulticastDnsMode::Disabled);
    settings.set_include_loopback_candidate(true);
    settings.set_ip_filter(Box::new(|ip| ip == IpAddr::V4(Ipv4Addr::LOCALHOST)));
    settings.set_network_types(vec![NetworkType::Udp4]);
    settings
}

fn candidate_at(port: u16) -> String {
    format!("candidate:1 1 udp 2130706431 127.0.0.1 {port} typ host")
}

/// The offer or answer with its candidates taken out: the relay's are added instead.
fn without_candidates(sdp: &str) -> String {
    sdp.split_inclusive('\n')
        .filter(|line| {
            !line.starts_with("a=candidate:") && !line.starts_with("a=end-of-candidates")
        })
        .collect()
}

impl Connection {
    async fn handshake(&self) {
        self.handshake_for(true).await;
    }

    async fn handshake_for(&self, virtual_display: bool) {
        self.handshake_as(DevicePlatform::Ios, virtual_display)
            .await;
    }

    async fn handshake_as(&self, platform: DevicePlatform, virtual_display: bool) {
        let handshake = ControlMessage::Handshake {
            device_id: self.device_id.into(),
            platform,
            viewport: ViewportSpec {
                width: 1320,
                height: 2868,
                scale: 3.0,
                orientation: Orientation::Portrait,
                virtual_display,
            },
        };
        self.say(&handshake).await;
    }

    async fn say(&self, message: &ControlMessage) {
        self.control
            .send(&serde_json::to_vec(message).unwrap().into())
            .await
            .unwrap();
    }

    /// The next message the control channel hears, and `None` once the host has closed it.
    /// Wait for it [`in_time`].
    async fn hear(&mut self) -> Option<ControlMessage> {
        self.heard.recv().await.flatten()
    }

    /// The host's answer to opening or closing the pair.
    async fn pair_result(&mut self) -> (bool, Option<String>) {
        in_time("the host did not answer about the pair", async {
            loop {
                if let ControlMessage::WindowPairResult { opened, error, .. } =
                    self.hear().await.expect("the channel was closed")
                {
                    return (opened, error);
                }
            }
        })
        .await
    }

    /// An iPad whose desktop is up, ready to ask for two windows.
    async fn start_ipad_desktop(&mut self) {
        self.handshake_as(DevicePlatform::IpadOs, true).await;
        in_time("the iPad got no desktop", async {
            while !matches!(self.hear().await, Some(ControlMessage::WindowList { .. })) {}
        })
        .await;
    }

    async fn ask_for_pair(&self) {
        let windows = [101, 102].map(|window_id| PairWindow {
            pid: 500,
            window_id,
            width: 590,
            height: 740,
        });
        self.say(&ControlMessage::OpenWindowPair {
            request_id: 9,
            windows,
        })
        .await;
    }

    /// Does what the iPad does until the host closes the channel: it closes a pair the host
    /// calls stopped. Returns the reason the host gave for ending the session.
    async fn ipad_until_ended(&mut self) -> Option<EndReason> {
        in_time("the session went on", async {
            let mut reason = None;
            while let Some(message) = self.hear().await {
                match message {
                    ControlMessage::PairCaptureStopped { request_id } => {
                        self.say(&ControlMessage::CloseWindowPair { request_id })
                            .await;
                    }
                    ControlMessage::SessionEnded { reason: given } => reason = Some(given),
                    // The iPad drops the connection over a pair it cannot close, and would never
                    // hear why the session ended.
                    ControlMessage::WindowPairResult {
                        error: Some(error), ..
                    } => panic!("the iPad was told: {error}"),
                    _ => {}
                }
            }
            reason
        })
        .await
    }

    /// Waits for the host to close the control channel, and returns the reason it gave first.
    async fn ending(&mut self) -> Option<EndReason> {
        let mut reason = None;
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Some(message)) = self.heard.recv().await {
                if let ControlMessage::SessionEnded { reason: given } = message {
                    reason = Some(given);
                }
            }
        })
        .await
        .expect("the control channel was not closed");
        reason
    }

    fn is_closed_by_host(&mut self) -> bool {
        std::iter::from_fn(|| self.heard.try_recv().ok()).any(|message| message.is_none())
    }
}

/// Bounds a whole wait. The host keeps talking while a session is up, so a limit on each message
/// would never run out.
async fn in_time<F: std::future::Future>(failure: &str, wait: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .unwrap_or_else(|_| panic!("{failure}"))
}

/// How often the bridge was asked for something whose name starts so.
fn calls(rig: &TestRig, start: &str) -> usize {
    let calls = rig.bridge.calls.lock().unwrap();
    calls.iter().filter(|call| call.starts_with(start)).count()
}

async fn wait_for_calls(rig: &TestRig, start: &str, count: usize) {
    assert!(
        wait_condition(Duration::from_secs(5), || calls(rig, start) >= count).await,
        "no {start}: {:?}",
        rig.bridge.calls.lock().unwrap()
    );
}

/// A certified phone in a session with a host that reaches signaling only through the returned link.
/// `trusted_owner` is the owner key the host checks certificates and revocations against.
async fn session_behind_a_cuttable_link(
    rig: &TestRig,
    trusted_owner: &MasterIdentity,
) -> (common::CuttableLink, Arc<RTCPeerConnection>) {
    let link =
        common::CuttableLink::to(rig.base.trim_start_matches("http://").parse().unwrap()).await;
    {
        let d = rig.daemon.lock().unwrap();
        let mut ledger = d.ledger.lock().unwrap();
        let mut binding = ledger.get_host_account_binding().unwrap().unwrap();
        binding.signal_url = format!("ws://{}/ws", link.addr);
        binding.owner_pubkey_b64 = STANDARD.encode(trusted_owner.public_key_bytes());
        ledger.bind_host_account_clearing_legacy(&binding).unwrap();
    }
    run_host(rig);
    wait_host_online(rig).await;

    let mut phone = Phone::sign_in(rig, trusted_owner, "dev_active_phone").await;
    let connection = phone.connect().await;
    connection.handshake().await;
    wait_for_calls(rig, "create_virtual_display:", 1).await;
    (link, connection.pc)
}

/// Runs the signaling loop as hostd does: it starts over whenever the loop returns.
fn run_host(rig: &TestRig) -> tokio::task::JoinHandle<()> {
    let (daemon, config, media) = (
        Arc::clone(&rig.daemon),
        rig.host_cfg.clone(),
        rig.media_tx.clone(),
    );
    tokio::spawn(async move {
        loop {
            let _ = run_signaling_loop(daemon.clone(), config.clone(), media.clone()).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
}

async fn wait_host_offline(rig: &TestRig) {
    let offline = wait_until(Duration::from_secs(5), || async move {
        let directory: Value = rig
            .http
            .get(format!("{}/v2/devices", rig.base))
            .bearer_auth(&rig.owner_tok)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        (directory["devices"].as_array().unwrap().iter())
            .any(|d| d["device_id"] == "dev_mac_host" && d["online"] == false)
    })
    .await;
    assert!(offline, "the server did not see the host leave");
}

async fn revoke(rig: &TestRig, device_id: &str) {
    let event = RevocationEvent::sign(&rig.owner, 1, device_id.into(), 1_733_280_700);
    rig.http
        .post(format!("{}/v2/devices/{device_id}/revoke/finish", rig.base))
        .bearer_auth(&rig.owner_tok)
        .json(&json!({ "event": event }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
}

fn session_ended(rig: &TestRig) -> bool {
    rig.daemon.lock().unwrap().active_controller_id.is_none()
        && (rig.bridge.calls.lock().unwrap().iter()).any(|c| c == "retire_virtual_display:99")
}

#[tokio::test]
async fn a_revocation_issued_during_a_signaling_outage_ends_the_session_when_the_host_is_back() {
    let rig = setup_rig(true).await;
    let (link, pc) = session_behind_a_cuttable_link(&rig, &rig.owner).await;
    link.cut();
    wait_host_offline(&rig).await;

    revoke(&rig, "dev_active_phone").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!session_ended(&rig), "the outage itself ended the session");

    // As after a server restart, the host has to sign in again.
    rig.signal_state.sessions.write().await.clear();
    link.restore();
    assert!(
        wait_condition(Duration::from_secs(10), || session_ended(&rig)).await,
        "a revoked controller kept its session: {:?}",
        rig.bridge.calls.lock().unwrap()
    );
    pc.close().await.unwrap();
    rig.signal_task.abort();
}

#[tokio::test]
async fn sharing_switched_off_during_an_account_signaling_outage_ends_the_session() {
    let rig = setup_rig(true).await;
    let (link, pc) = session_behind_a_cuttable_link(&rig, &rig.owner).await;
    link.cut();
    wait_host_offline(&rig).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!session_ended(&rig), "the outage itself ended the session");

    // What the control socket does for SetSharingEnabled.
    {
        let d = rig.daemon.lock().unwrap();
        d.ledger
            .lock()
            .unwrap()
            .set_host_sharing_enabled(false)
            .unwrap();
        d.session_abort_notify.notify_waiters();
        d.account_reload_notify.notify_waiters();
    }
    assert!(
        wait_condition(Duration::from_secs(5), || session_ended(&rig)).await,
        "sharing was switched off but the session went on: {:?}",
        rig.bridge.calls.lock().unwrap()
    );
    pc.close().await.unwrap();
    rig.signal_task.abort();
}

#[tokio::test]
async fn a_host_revoked_during_a_signaling_outage_ends_the_session_and_unbinds() {
    let rig = setup_rig(true).await;
    let (link, pc) = session_behind_a_cuttable_link(&rig, &rig.owner).await;
    link.cut();
    wait_host_offline(&rig).await;

    revoke(&rig, "dev_mac_host").await;
    link.restore();
    assert!(
        wait_condition(Duration::from_secs(10), || {
            let unbound = rig
                .daemon
                .lock()
                .unwrap()
                .ledger
                .lock()
                .unwrap()
                .get_host_account_binding()
                .unwrap()
                .is_none();
            unbound && session_ended(&rig)
        })
        .await,
        "a revoked host kept its session or its binding"
    );
    pc.close().await.unwrap();
    rig.signal_task.abort();
}

/// The host trusts another key than the one that signs this account's revocations.
async fn unverifiable_revocations_end_the_session(during_outage: bool) {
    let rig = setup_rig(true).await;
    let (link, pc) = session_behind_a_cuttable_link(&rig, &MasterIdentity::generate()).await;
    enroll_controller(&rig, "dev_other").await;
    if during_outage {
        link.cut();
        wait_host_offline(&rig).await;
    }
    revoke(&rig, "dev_other").await;
    link.restore();
    assert!(
        wait_condition(Duration::from_secs(10), || session_ended(&rig)).await,
        "an unverifiable revocation list left the session running: {:?}",
        rig.bridge.calls.lock().unwrap()
    );
    pc.close().await.unwrap();
    rig.signal_task.abort();
}

#[tokio::test]
async fn a_revocation_that_cannot_be_checked_ends_the_session() {
    unverifiable_revocations_end_the_session(false).await;
}

#[tokio::test]
async fn a_missed_revocation_that_cannot_be_checked_ends_the_session() {
    unverifiable_revocations_end_the_session(true).await;
}

#[tokio::test]
async fn a_controller_hears_it_was_taken_over_before_its_channel_closes() {
    let rig = setup_rig(true).await;
    let host = run_host(&rig);
    wait_host_online(&rig).await;
    let mut phone = Phone::sign_in(&rig, &rig.owner, "dev_first_phone").await;
    let mut first = phone.connect().await;
    first.handshake().await;
    wait_for_calls(&rig, "create_virtual_display:", 1).await;

    // A device that comes back is not told that it took the session from itself.
    // With nothing held against it and no one else there, it may also come back by itself.
    phone.prove(true).await;
    let mut again = phone.connect().await;
    assert_eq!(first.ending().await, None);
    again.handshake().await;
    wait_for_calls(&rig, "reshape:", 1).await;

    let mut other = Phone::sign_in(&rig, &rig.owner, "dev_second_phone").await;
    let second = other.connect().await;
    assert_eq!(again.ending().await, Some(EndReason::TakenOver));
    second.handshake().await;
    assert!(
        wait_condition(Duration::from_secs(5), || {
            rig.daemon.lock().unwrap().active_controller_id.as_deref() == Some("dev_second_phone")
        })
        .await,
        "the new controller did not get the session"
    );

    assert_eq!(phone.refusal().await, "session_taken_over");
    // Nor once the other device has left: what became of the session is remembered.
    second.pc.close().await.unwrap();
    assert!(
        wait_condition(Duration::from_secs(5), || {
            matches!(
                rig.daemon.lock().unwrap().session.state(),
                SessionState::GracePeriod { .. }
            )
        })
        .await,
        "the host did not see the second phone leave"
    );
    rig.daemon
        .lock()
        .unwrap()
        .end_session_and_restore()
        .unwrap();
    assert_eq!(phone.refusal().await, "session_taken_over");

    // Connecting by hand clears that, for the next time it comes back by itself too.
    phone.prove(false).await;
    phone.prove(true).await;
    let back = phone.connect().await;
    back.handshake().await;
    assert!(
        wait_condition(Duration::from_secs(5), || {
            rig.daemon.lock().unwrap().active_controller_id.as_deref() == Some("dev_first_phone")
        })
        .await,
        "the first phone did not get the session back"
    );

    for pc in [first.pc, again.pc, back.pc] {
        pc.close().await.unwrap();
    }
    host.abort();
    rig.signal_task.abort();
}

#[tokio::test]
async fn an_offer_that_takes_the_session_back_forgets_that_it_was_lost() {
    let rig = setup_rig(true).await;
    let host = run_host(&rig);
    wait_host_online(&rig).await;
    let mut first = Phone::sign_in(&rig, &rig.owner, "dev_first_phone").await;
    let before = first.connect().await;
    before.handshake().await;
    let mut second = Phone::sign_in(&rig, &rig.owner, "dev_second_phone").await;
    let other = second.connect().await;
    other.handshake().await;

    // A further offer with no hello before it, as a controller's attempt over the relay is.
    let again = first.connect().await;
    again.handshake().await;
    // It holds the session now, so coming back by itself is its right.
    first.prove(true).await;

    for pc in [before.pc, other.pc, again.pc] {
        pc.close().await.unwrap();
    }
    host.abort();
    rig.signal_task.abort();
}

#[tokio::test]
async fn a_controller_hears_that_capture_stopped_before_its_channel_closes() {
    let rig = setup_rig(true).await;
    let host = run_host(&rig);
    wait_host_online(&rig).await;
    let mut phone = Phone::sign_in(&rig, &rig.owner, "dev_active_phone").await;
    let mut connection = phone.connect().await;
    connection.handshake().await;
    wait_for_calls(&rig, "create_virtual_display:", 1).await;

    // The person at the Mac stops sharing the screen.
    rig.bridge.capture_stopped.store(true, Ordering::SeqCst);
    assert_eq!(connection.ending().await, Some(EndReason::CaptureStopped));
    assert!(
        wait_condition(Duration::from_secs(5), || session_ended(&rig)).await,
        "the desktop was not put back: {:?}",
        rig.bridge.calls.lock().unwrap()
    );

    // Coming back by itself does not start the capture again.
    rig.bridge.capture_stopped.store(false, Ordering::SeqCst);
    assert_eq!(phone.refusal().await, "sharing_stopped");
    // Another device connecting later does not change why.
    let mut other = Phone::sign_in(&rig, &rig.owner, "dev_second_phone").await;
    let second = other.connect().await;
    assert_eq!(phone.refusal().await, "sharing_stopped");
    // Connecting by hand clears it, which leaves only that the other device is there.
    phone.prove(false).await;
    assert_eq!(phone.refusal().await, "session_taken_over");

    second.pc.close().await.unwrap();
    connection.pc.close().await.unwrap();
    host.abort();
    rig.signal_task.abort();
}

#[tokio::test]
async fn capture_stopped_while_a_reconnect_is_on_its_way_is_remembered() {
    let rig = setup_rig(true).await;
    let host = run_host(&rig);
    wait_host_online(&rig).await;
    let mut phone = Phone::sign_in(&rig, &rig.owner, "dev_active_phone").await;
    let first = phone.connect().await;
    first.handshake().await;
    wait_for_calls(&rig, "create_virtual_display:", 1).await;
    // A reconnect gets as far as its offer. The capture of the first connection still runs.
    phone.prove(true).await;
    let second = phone.connect().await;

    rig.bridge.capture_stopped.store(true, Ordering::SeqCst);
    assert!(
        wait_condition(Duration::from_secs(5), || session_ended(&rig)).await,
        "the stop went unnoticed: {:?}",
        rig.bridge.calls.lock().unwrap()
    );
    rig.bridge.capture_stopped.store(false, Ordering::SeqCst);
    assert_eq!(phone.refusal().await, "sharing_stopped");

    for pc in [first.pc, second.pc] {
        pc.close().await.unwrap();
    }
    host.abort();
    rig.signal_task.abort();
}

#[tokio::test]
async fn capture_stopped_while_the_controller_is_away_is_remembered_too() {
    let rig = setup_rig(true).await;
    let host = run_host(&rig);
    wait_host_online(&rig).await;
    let mut phone = Phone::sign_in(&rig, &rig.owner, "dev_active_phone").await;
    let connection = phone.connect().await;
    connection.handshake().await;
    wait_for_calls(&rig, "create_virtual_display:", 1).await;
    connection.pc.close().await.unwrap();
    assert!(
        wait_condition(Duration::from_secs(5), || {
            matches!(
                rig.daemon.lock().unwrap().session.state(),
                SessionState::GracePeriod { .. }
            )
        })
        .await,
        "the host did not see the controller leave"
    );

    // The person at the Mac stops sharing, well before the grace runs out by itself.
    rig.bridge.capture_stopped.store(true, Ordering::SeqCst);
    assert!(
        wait_condition(Duration::from_secs(5), || session_ended(&rig)).await,
        "the stop was not seen: {:?}",
        rig.bridge.calls.lock().unwrap()
    );
    rig.bridge.capture_stopped.store(false, Ordering::SeqCst);
    assert_eq!(phone.refusal().await, "sharing_stopped");

    host.abort();
    rig.signal_task.abort();
}

#[tokio::test]
async fn capture_stopped_as_the_grace_runs_out_is_remembered() {
    let rig = setup_rig(true).await;
    let host = run_host(&rig);
    wait_host_online(&rig).await;
    let mut phone = Phone::sign_in(&rig, &rig.owner, "dev_active_phone").await;
    let connection = phone.connect().await;
    connection.handshake().await;
    wait_for_calls(&rig, "create_virtual_display:", 1).await;
    connection.pc.close().await.unwrap();
    assert!(
        wait_condition(Duration::from_secs(5), || {
            matches!(
                rig.daemon.lock().unwrap().session.state(),
                SessionState::GracePeriod { .. }
            )
        })
        .await,
        "the host did not see the controller leave"
    );

    // The person at the Mac stops sharing, and the tick that sees it finds the grace over.
    {
        let mut daemon = rig.daemon.lock().unwrap();
        rig.bridge.capture_stopped.store(true, Ordering::SeqCst);
        end_grace_of(&mut daemon, Duration::ZERO);
    }
    assert!(
        wait_condition(Duration::from_secs(5), || session_ended(&rig)).await,
        "the session went on: {:?}",
        rig.bridge.calls.lock().unwrap()
    );
    rig.bridge.capture_stopped.store(false, Ordering::SeqCst);
    assert_eq!(phone.refusal().await, "sharing_stopped");

    host.abort();
    rig.signal_task.abort();
}

#[tokio::test]
async fn capture_stopped_while_the_last_status_query_of_the_grace_is_out_is_remembered() {
    let rig = setup_rig(true).await;
    let host = run_host(&rig);
    wait_host_online(&rig).await;
    let mut phone = Phone::sign_in(&rig, &rig.owner, "dev_active_phone").await;
    let connection = phone.connect().await;
    connection.handshake().await;
    wait_for_calls(&rig, "create_virtual_display:", 1).await;
    connection.pc.close().await.unwrap();
    assert!(
        wait_condition(Duration::from_secs(5), || {
            matches!(
                rig.daemon.lock().unwrap().session.state(),
                SessionState::GracePeriod { .. }
            )
        })
        .await,
        "the host did not see the controller leave"
    );

    rig.bridge.status_delay_ms.store(500, Ordering::SeqCst);
    let asked = rig.bridge.status_queries.load(Ordering::SeqCst);
    assert!(
        wait_condition(Duration::from_secs(5), || {
            rig.bridge.status_queries.load(Ordering::SeqCst) > asked
        })
        .await,
        "the host did not ask for the status"
    );
    // That query has looked already. Now the person stops sharing, and the grace runs out before
    // the answer arrives.
    {
        let mut daemon = rig.daemon.lock().unwrap();
        rig.bridge.capture_stopped.store(true, Ordering::SeqCst);
        grace_ends_at(&mut daemon, unix_millis() + 100);
    }
    assert!(
        wait_condition(Duration::from_secs(5), || session_ended(&rig)).await,
        "the session went on: {:?}",
        rig.bridge.calls.lock().unwrap()
    );
    rig.bridge.status_delay_ms.store(0, Ordering::SeqCst);
    rig.bridge.capture_stopped.store(false, Ordering::SeqCst);
    assert_eq!(phone.refusal().await, "sharing_stopped");

    host.abort();
    rig.signal_task.abort();
}

#[tokio::test]
async fn a_capture_lost_with_its_bridge_is_not_taken_for_a_stop() {
    let rig = setup_rig(true).await;
    let host = run_host(&rig);
    wait_host_online(&rig).await;
    let mut phone = Phone::sign_in(&rig, &rig.owner, "dev_active_phone").await;
    let mut connection = phone.connect().await;
    connection.handshake().await;
    wait_for_calls(&rig, "create_virtual_display:", 1).await;

    // The bridge crashed. Its successor captures nothing yet.
    rig.bridge.capture_lost.store(true, Ordering::SeqCst);
    rig.bridge.capture_stopped.store(true, Ordering::SeqCst);
    assert_eq!(connection.ending().await, None);
    assert!(
        wait_condition(Duration::from_secs(5), || session_ended(&rig)).await,
        "the desktop was not put back: {:?}",
        rig.bridge.calls.lock().unwrap()
    );
    phone.prove(true).await;

    connection.pc.close().await.unwrap();
    host.abort();
    rig.signal_task.abort();
}

#[tokio::test]
async fn a_capture_that_never_started_ends_the_session_without_a_stop() {
    let rig = setup_rig(true).await;
    let host = run_host(&rig);
    wait_host_online(&rig).await;
    let mut phone = Phone::sign_in(&rig, &rig.owner, "dev_active_phone").await;
    let mut connection = phone.connect().await;
    connection.handshake().await;
    wait_for_calls(&rig, "create_virtual_display:", 1).await;

    // The controller turns to the physical display, and that capture does not start.
    rig.bridge.fail_start.store(true, Ordering::SeqCst);
    connection.handshake_for(false).await;
    assert_eq!(connection.ending().await, None);
    assert!(
        wait_condition(Duration::from_secs(5), || session_ended(&rig)).await,
        "the desktop was not put back: {:?}",
        rig.bridge.calls.lock().unwrap()
    );
    phone.prove(true).await;

    connection.pc.close().await.unwrap();
    host.abort();
    rig.signal_task.abort();
}

/// An iPad with two windows of the Mac side by side.
async fn open_pair(phone: &mut Phone) -> Connection {
    let mut connection = phone.connect_for_pairs().await;
    connection.start_ipad_desktop().await;
    connection.ask_for_pair().await;
    assert_eq!(connection.pair_result().await, (true, None));
    connection
}

/// The host has ended the session for a stop of the person's: nothing is captured again, and
/// the controller may not bring it back by itself. `desktops` is how many had started before.
async fn assert_stopped_for_good(
    rig: &TestRig,
    phone: &mut Phone,
    mut connection: Connection,
    desktops: usize,
) {
    assert_eq!(
        connection.ipad_until_ended().await,
        Some(EndReason::CaptureStopped)
    );
    assert!(
        wait_condition(Duration::from_secs(5), || session_ended(rig)).await,
        "the desktop was not put back: {:?}",
        rig.bridge.calls.lock().unwrap()
    );
    assert_eq!(calls(rig, "start_media"), desktops, "sharing started again");
    assert_eq!(phone.refusal().await, "sharing_stopped");
    connection.pc.close().await.unwrap();
}

#[tokio::test]
async fn a_window_pair_the_person_stops_ends_the_session_for_good() {
    let rig = setup_rig(true).await;
    let host = run_host(&rig);
    wait_host_online(&rig).await;
    let mut phone = Phone::sign_in(&rig, &rig.owner, "dev_active_ipad").await;
    let connection = open_pair(&mut phone).await;
    let desktops = calls(&rig, "start_media");

    // The person at the Mac stops sharing. The bridge reports that the pictures ended.
    rig.bridge.pair_stop.store(true, Ordering::SeqCst);
    rig.media_tx
        .send(MediaEvent::Error("stopped".into()))
        .unwrap();

    assert_stopped_for_good(&rig, &mut phone, connection, desktops).await;
    host.abort();
    rig.signal_task.abort();
}

#[tokio::test]
async fn closing_a_pair_the_person_has_just_stopped_brings_no_desktop_back() {
    let rig = setup_rig(true).await;
    let host = run_host(&rig);
    wait_host_online(&rig).await;
    let mut phone = Phone::sign_in(&rig, &rig.owner, "dev_active_ipad").await;
    let connection = open_pair(&mut phone).await;
    let desktops = calls(&rig, "start_media");

    // The iPad's own close is on its way before anything has told it of the stop.
    rig.bridge.pair_stop.store(true, Ordering::SeqCst);
    connection
        .say(&ControlMessage::CloseWindowPair { request_id: 9 })
        .await;

    assert_stopped_for_good(&rig, &mut phone, connection, desktops).await;
    host.abort();
    rig.signal_task.abort();
}

#[tokio::test]
async fn a_pair_the_person_stops_as_it_starts_brings_no_desktop_back() {
    let rig = setup_rig(true).await;
    let host = run_host(&rig);
    wait_host_online(&rig).await;
    let mut phone = Phone::sign_in(&rig, &rig.owner, "dev_active_ipad").await;
    let mut connection = phone.connect_for_pairs().await;
    connection.start_ipad_desktop().await;
    let desktops = calls(&rig, "start_media");

    rig.bridge.stop_as_pair_starts.store(true, Ordering::SeqCst);
    connection.ask_for_pair().await;

    assert_stopped_for_good(&rig, &mut phone, connection, desktops).await;
    host.abort();
    rig.signal_task.abort();
}

#[tokio::test]
async fn a_window_pair_that_ends_by_itself_falls_back_to_the_desktop() {
    let rig = setup_rig(true).await;
    let host = run_host(&rig);
    wait_host_online(&rig).await;
    let mut phone = Phone::sign_in(&rig, &rig.owner, "dev_active_ipad").await;
    let mut connection = open_pair(&mut phone).await;
    let desktops = calls(&rig, "start_media");

    // One of the windows was closed, say: the pictures end and nobody stopped them.
    rig.media_tx
        .send(MediaEvent::Error("the window is gone".into()))
        .unwrap();
    let request_id = in_time("the iPad was not told that the pictures ended", async {
        loop {
            if let Some(ControlMessage::PairCaptureStopped { request_id }) = connection.hear().await
            {
                break request_id;
            }
        }
    })
    .await;
    connection
        .say(&ControlMessage::CloseWindowPair { request_id })
        .await;

    assert_eq!(connection.pair_result().await, (false, None));
    assert_eq!(calls(&rig, "start_media"), desktops + 1);
    assert!(!connection.is_closed_by_host());
    phone.prove(true).await;

    connection.pc.close().await.unwrap();
    host.abort();
    rig.signal_task.abort();
}

#[tokio::test]
async fn an_automatic_reconnect_is_checked_again_at_its_offer() {
    let rig = setup_rig(true).await;
    let host = run_host(&rig);
    wait_host_online(&rig).await;
    // Nothing is recorded and no one holds the session, so this gets as far as its offer.
    let mut phone = Phone::sign_in(&rig, &rig.owner, "dev_first_phone").await;
    phone.prove(true).await;
    // Another device connects in between. Its handshake is still on the way.
    let mut other = Phone::sign_in(&rig, &rig.owner, "dev_second_phone").await;
    let mut second = other.connect().await;

    phone
        .ws
        .send(signal(SignalMessage::Offer {
            host_id: "dev_mac_host".into(),
            device_id: phone.device_id.into(),
            sdp: String::new(),
        }))
        .await
        .unwrap();
    let reply = phone.reply().await;
    assert!(
        matches!(&reply, SignalMessage::Error { code, .. } if code == "session_taken_over"),
        "{reply:?}"
    );
    assert!(!second.is_closed_by_host(), "the other device was cut off");

    second.pc.close().await.unwrap();
    host.abort();
    rig.signal_task.abort();
}

#[tokio::test]
async fn sharing_switched_off_says_so_and_a_reconnect_does_not_bring_it_back() {
    let rig = setup_rig(true).await;
    let host = run_host(&rig);
    wait_host_online(&rig).await;
    let mut phone = Phone::sign_in(&rig, &rig.owner, "dev_active_phone").await;
    let mut connection = phone.connect().await;
    connection.handshake().await;
    wait_for_calls(&rig, "create_virtual_display:", 1).await;
    // What the control socket does for SetSharingEnabled.
    let set_sharing = |enabled| {
        let d = rig.daemon.lock().unwrap();
        d.ledger
            .lock()
            .unwrap()
            .set_host_sharing_enabled(enabled)
            .unwrap();
        if !enabled {
            d.session_abort_notify.notify_waiters();
        }
        d.account_reload_notify.notify_waiters();
    };

    set_sharing(false);
    assert_eq!(connection.ending().await, Some(EndReason::CaptureStopped));
    wait_for_calls(&rig, "keep_awake:false", 1).await;
    assert!(
        wait_condition(Duration::from_secs(5), || session_ended(&rig)).await,
        "the session went on: {:?}",
        rig.bridge.calls.lock().unwrap()
    );
    set_sharing(true);
    assert_eq!(phone.refusal().await, "sharing_stopped");

    // Switched off with no one connected, it holds for the device that was there last.
    phone.prove(false).await;
    // A proof is not answered. This is, so the host is done with it before sharing changes.
    let reply = phone.hello(true).await;
    assert!(
        matches!(reply, SignalMessage::ConnectChallenge { .. }),
        "{reply:?}"
    );
    let told = calls(&rig, "keep_awake:false");
    set_sharing(false);
    wait_for_calls(&rig, "keep_awake:false", told + 1).await;
    set_sharing(true);
    assert_eq!(phone.refusal().await, "sharing_stopped");

    connection.pc.close().await.unwrap();
    host.abort();
    rig.signal_task.abort();
}

/// Puts the end of the running grace period `ago` in the past.
fn end_grace(rig: &TestRig, ago: Duration) {
    end_grace_of(&mut rig.daemon.lock().unwrap(), ago);
}

fn end_grace_of(daemon: &mut HostDaemon, ago: Duration) {
    grace_ends_at(daemon, unix_millis() - ago.as_millis() as u64);
}

fn grace_ends_at(daemon: &mut HostDaemon, end_ms: u64) {
    daemon
        .session
        .begin_connect("dev_active_phone".into(), end_ms);
    daemon.session.on_disconnect(end_ms - RECONNECT_GRACE_MS);
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

#[tokio::test]
async fn a_peer_begun_before_the_grace_runs_out_is_not_closed_by_it() {
    let rig = setup_rig(true).await;
    let host = run_host(&rig);
    wait_host_online(&rig).await;
    let mut phone = Phone::sign_in(&rig, &rig.owner, "dev_active_phone").await;
    let first = phone.connect().await;
    first.handshake().await;
    wait_for_calls(&rig, "create_virtual_display:", 1).await;
    first.pc.close().await.unwrap();
    assert!(
        wait_condition(Duration::from_secs(5), || {
            matches!(
                rig.daemon.lock().unwrap().session.state(),
                SessionState::GracePeriod { .. }
            )
        })
        .await,
        "the host did not see the controller leave"
    );

    // The grace runs out with the new peer connected and its handshake still on the way.
    let mut second = phone.connect().await;
    end_grace(&rig, Duration::ZERO);
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert!(!second.is_closed_by_host(), "the new peer was closed");
    assert_eq!(
        calls(&rig, "retire_virtual_display:"),
        0,
        "the session was not held"
    );

    // A handshake that never comes does not keep the desktop away for ever.
    end_grace(&rig, Duration::from_millis(RECONNECT_GRACE_MS));
    wait_for_calls(&rig, "retire_virtual_display:", 1).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(!second.is_closed_by_host(), "the new peer was closed");
    second.handshake().await;
    wait_for_calls(&rig, "create_virtual_display:", 2).await;

    second.pc.close().await.unwrap();
    host.abort();
    rig.signal_task.abort();
}

#[tokio::test]
async fn an_account_mac_is_kept_awake_while_it_is_shared() {
    let rig = setup_rig(true).await;
    let host = run_host(&rig);
    wait_host_online(&rig).await;
    wait_for_calls(&rig, "keep_awake:true", 1).await;
    assert_eq!(calls(&rig, "keep_awake:false"), 0);

    // What the control socket does for SetSharingEnabled.
    {
        let d = rig.daemon.lock().unwrap();
        d.ledger
            .lock()
            .unwrap()
            .set_host_sharing_enabled(false)
            .unwrap();
        d.account_reload_notify.notify_waiters();
    }
    wait_for_calls(&rig, "keep_awake:false", 1).await;

    host.abort();
    rig.signal_task.abort();
}

/// A status query takes a while, and a hello that comes meanwhile is answered without a wait for it.
#[tokio::test]
async fn a_hello_is_answered_while_a_slow_status_query_is_out() {
    let rig = setup_rig(true).await;
    let host = run_host(&rig);
    wait_host_online(&rig).await;
    let mut phone = Phone::sign_in(&rig, &rig.owner, "dev_slow_status_phone").await;
    let connection = phone.connect().await;
    connection.handshake().await;
    wait_for_calls(&rig, "create_virtual_display:", 1).await;
    let mut other = Phone::sign_in(&rig, &rig.owner, "dev_hello_during_query").await;

    // The session is asked about on each tick, and every answer takes three seconds.
    rig.bridge.status_delay_ms.store(3_000, Ordering::SeqCst);
    let asked = rig.bridge.status_queries.load(Ordering::SeqCst);
    assert!(
        wait_condition(Duration::from_secs(5), || {
            rig.bridge.status_queries.load(Ordering::SeqCst) > asked
        })
        .await,
        "the host did not ask for the status"
    );
    tokio::time::timeout(Duration::from_secs(1), other.prove(false))
        .await
        .expect("the hello waited for the status query");

    rig.bridge.status_delay_ms.store(0, Ordering::SeqCst);
    host.abort();
    rig.signal_task.abort();
}

/// A picture of noise, which does not compress, as the frames of the screen stream are made from.
fn screen_frame(encoder: &mut openuu_screen::Encoder, seed: u32) -> Vec<u8> {
    // Distinct seeds make distinct pictures, as an encoder has nothing to send for a picture it has already sent.
    let mut state = seed.wrapping_mul(0x9E37_79B9).wrapping_add(1);
    let picture: Vec<u8> = (0..128 * 128 * 4)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect();
    encoder
        .encode(&picture, 128 * 4, usize::MAX)
        .expect("a frame")
        .data
        .to_vec()
}

fn send_frame(rig: &TestRig, frame: Vec<u8>) {
    let _ = rig.media_tx.send(MediaEvent::Screen { pts_us: 0, frame });
}

/// The network of a controller dies without a word while the host has screen frames queued for it. The
/// controller comes back at once, and the host answers its hello and takes the new connection.
#[tokio::test]
async fn a_controller_whose_network_died_with_screen_frames_queued_is_answered_at_once() {
    let rig = setup_rig(true).await;
    let host = run_host(&rig);
    wait_host_online(&rig).await;
    let mut phone = Phone::sign_in(&rig, &rig.owner, "dev_dead_network").await;

    let relay = UdpCut::new().await;
    let mut connection = phone.connect_over(&relay).await;
    connection.handshake().await;
    wait_for_calls(&rig, "create_virtual_display:", 1).await;
    // The screen stream goes over its channel, as a phone reads it.
    connection
        .say(&ControlMessage::ScreenCodec {
            version: openuu_screen::CHANNEL_EXCHANGE,
        })
        .await;
    in_time("the host did not agree to the screen channel", async {
        while !matches!(
            connection.hear().await,
            Some(ControlMessage::ScreenCodec {
                version: openuu_screen::CHANNEL_EXCHANGE
            })
        ) {}
    })
    .await;
    let mut encoder = openuu_screen::Encoder::new(128, 128);
    send_frame(&rig, screen_frame(&mut encoder, 1));
    in_time("no screen frame reached the controller", async {
        while connection.screen_frames.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;

    // The network is gone. The frames the host sends now wait in its channel, with nothing to acknowledge them.
    relay.cut();
    for seed in 2..8 {
        send_frame(&rig, screen_frame(&mut encoder, seed));
    }
    tokio::time::sleep(Duration::from_secs(2)).await;

    // The controller comes back over signaling, and is answered without a wait for the dead connection.
    tokio::time::timeout(Duration::from_secs(3), phone.prove(false))
        .await
        .expect("no answer to the hello");

    let back_relay = UdpCut::new().await;
    let mut back = phone.connect_over(&back_relay).await;
    back.handshake().await;
    in_time("the controller got no desktop", async {
        while !matches!(back.hear().await, Some(ControlMessage::WindowList { .. })) {}
    })
    .await;

    host.abort();
    rig.signal_task.abort();
}
