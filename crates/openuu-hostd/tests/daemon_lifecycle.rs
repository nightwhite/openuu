use std::sync::{Arc, Mutex};

use openuu_core::auth::HostIdentity;
use openuu_core::input::DisplayRect;
use openuu_core::ledger::{LedgerStore, PlacedWindowRecord, SavedDisplayModeRecord};
use openuu_core::protocol::{
    ControlMessage, DevicePlatform, KeyAction, MouseButtonKind, Orientation, ViewportSpec,
};
use openuu_core::session::SessionDirective;
use openuu_core::virtual_display::DisplayModePlan;
use openuu_hostd::{BridgePermissions, DaemonError, HostDaemon, SystemBridge, WindowSnapshot};

struct MockBridge {
    permissions: Mutex<BridgePermissions>,
    calls: Mutex<Vec<String>>,
    windows: Vec<WindowSnapshot>,
    modes: Vec<SavedDisplayModeRecord>,
    restore_window_ok: Mutex<bool>,
}

impl MockBridge {
    fn new(permissions: BridgePermissions) -> Self {
        Self {
            permissions: Mutex::new(permissions),
            calls: Mutex::new(Vec::new()),
            windows: vec![WindowSnapshot {
                window_id: 101,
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
            }],
            modes: vec![SavedDisplayModeRecord {
                display_id: 1,
                mode_json: r#"{"width":2560,"height":1440}"#.into(),
                saved_at: 1000,
            }],
            restore_window_ok: Mutex::new(true),
        }
    }

    fn log(&self, entry: impl Into<String>) {
        self.calls.lock().unwrap().push(entry.into());
    }
}

impl SystemBridge for MockBridge {
    fn check_permissions(&self) -> Result<BridgePermissions, DaemonError> {
        Ok(*self.permissions.lock().unwrap())
    }

    fn list_display_modes(&self) -> Result<Vec<SavedDisplayModeRecord>, DaemonError> {
        Ok(self.modes.clone())
    }

    fn list_windows(
        &self,
        _virtual_display_id: Option<u32>,
    ) -> Result<Vec<WindowSnapshot>, DaemonError> {
        Ok(self.windows.clone())
    }

    fn display_bounds(&self, display_id: u32) -> Result<DisplayRect, DaemonError> {
        Ok(if display_id == 99 {
            DisplayRect {
                x: 2560.0,
                y: 0.0,
                width: 540.0,
                height: 1173.0,
            }
        } else {
            DisplayRect {
                x: 0.0,
                y: 0.0,
                width: 2560.0,
                height: 1440.0,
            }
        })
    }

    fn create_virtual_display(
        &self,
        plan: &DisplayModePlan,
        _name: &str,
    ) -> Result<u32, DaemonError> {
        self.log(format!("create_virtual_display:{}", plan.base_width));
        Ok(99)
    }

    fn reshape_virtual_display(
        &self,
        display_id: u32,
        plan: &DisplayModePlan,
    ) -> Result<(), DaemonError> {
        self.log(format!(
            "reshape_virtual_display:{display_id}:{}",
            plan.base_width
        ));
        Ok(())
    }

    fn move_window(
        &self,
        pid: i32,
        window_id: u32,
        display_id: u32,
        _bottom_inset: f64,
        font_steps: i32,
    ) -> Result<bool, DaemonError> {
        self.log(format!(
            "move_window:{pid}:{window_id}:{display_id}:{font_steps}"
        ));
        Ok(true)
    }

    fn undo_font(&self, pid: i32, window_id: u32, steps: i32) -> Result<(), DaemonError> {
        self.log(format!("undo_font:{pid}:{window_id}:{steps}"));
        Ok(())
    }

    fn restore_window(&self, record: &PlacedWindowRecord) -> Result<bool, DaemonError> {
        self.log(format!("restore_window:{}", record.window_id));
        Ok(*self.restore_window_ok.lock().unwrap())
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
        action: &openuu_core::input::InjectedAction,
    ) -> Result<(), DaemonError> {
        self.log(format!("inject:{action:?}"));
        Ok(())
    }

    fn start_media(&self, display_id: u32, width: u32, height: u32) -> Result<(), DaemonError> {
        self.log(format!("start_media:{display_id}:{width}x{height}"));
        Ok(())
    }

    fn reconfigure_media(
        &self,
        display_id: u32,
        width: u32,
        height: u32,
    ) -> Result<(), DaemonError> {
        self.log(format!("reconfigure_media:{display_id}:{width}x{height}"));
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

    fn set_clipboard(&self, text: &str) -> Result<(), DaemonError> {
        self.log(format!("set_clipboard:{text}"));
        Ok(())
    }

    fn release_stuck_inputs_on_recovery(&self) -> Result<(), DaemonError> {
        self.log("release_stuck_inputs");
        Ok(())
    }
}

#[test]
fn startup_recovery_executes_unsettled_ledger_after_crash() {
    let mut store = LedgerStore::open_in_memory().unwrap();
    let modes = [SavedDisplayModeRecord {
        display_id: 1,
        mode_json: r#"{"width":2560}"#.into(),
        saved_at: 2000,
    }];
    let win = PlacedWindowRecord {
        id: "w1".into(),
        screen_id: 99,
        pid: 500,
        window_id: 101,
        orig_x: 100.0,
        orig_y: 80.0,
        orig_w: 1200.0,
        orig_h: 800.0,
        was_fullscreen: false,
        was_minimized: false,
        font_delta: 2,
        updated_at: 2001,
    };
    store
        .record_window_placement_atomic(99, &win, &modes)
        .unwrap();

    let bridge = MockBridge::new(BridgePermissions {
        screen_recording: true,
        accessibility: true,
        screen_locked: false,
    });
    let executed = HostDaemon::run_startup_recovery(&mut store, &bridge).unwrap();
    assert_eq!(executed, 4);
    assert_eq!(
        *bridge.calls.lock().unwrap(),
        vec![
            "release_stuck_inputs",
            "undo_font:500:101:-2",
            "restore_window:101",
            "restore_display_mode:1",
            "retire_virtual_display:99",
        ]
    );
    assert!(store.build_recovery_plan().unwrap().is_empty());
}

#[test]
fn refuses_handshake_and_window_move_if_permissions_missing() {
    let store = LedgerStore::open_in_memory().unwrap();
    let bridge = Arc::new(MockBridge::new(BridgePermissions {
        screen_recording: false,
        accessibility: true,
        screen_locked: false,
    }));
    let mut daemon = HostDaemon::new(store, HostIdentity::generate(), bridge.clone());
    let vp = ViewportSpec {
        width: 1320,
        height: 2868,
        scale: 3.0,
        orientation: Orientation::Portrait,
        virtual_display: true,
    };
    let res = daemon.handle_handshake("iphone-1".into(), DevicePlatform::Ios, vp, 1_000, true);
    assert!(matches!(res, Err(DaemonError::PermissionDenied(_))));
    assert!(bridge.calls.lock().unwrap().is_empty());
}

#[test]
fn authenticated_takeover_keeps_virtual_display_and_clears_old_input() {
    let store = LedgerStore::open_in_memory().unwrap();
    let bridge = Arc::new(MockBridge::new(BridgePermissions {
        screen_recording: true,
        accessibility: true,
        screen_locked: false,
    }));
    let mut daemon = HostDaemon::new(store, HostIdentity::generate(), bridge.clone());
    let vp = ViewportSpec {
        width: 1320,
        height: 2868,
        scale: 3.0,
        orientation: Orientation::Portrait,
        virtual_display: true,
    };
    assert!(matches!(
        daemon.handle_handshake(
            "iphone-1".into(),
            DevicePlatform::Ios,
            vp.clone(),
            1_000,
            false
        ),
        Err(DaemonError::Auth(_))
    ));
    daemon
        .handle_handshake(
            "iphone-1".into(),
            DevicePlatform::Ios,
            vp.clone(),
            1_000,
            true,
        )
        .unwrap();
    daemon.session.on_ice_state(false, 1_100, true, false, true);

    assert!(
        bridge
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c == "start_media:99:1080x2346")
    );

    daemon
        .handle_control_message(&ControlMessage::MouseButton {
            x: 0.5,
            y: 0.5,
            button: MouseButtonKind::Left,
            action: KeyAction::Down,
        })
        .unwrap();

    let dir = daemon
        .handle_handshake("ipad-2".into(), DevicePlatform::IpadOs, vp, 2_000, true)
        .unwrap();
    assert!(matches!(dir, SessionDirective::Takeover { .. }));
    assert!(
        bridge
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.contains("pressed: false"))
    );
}

#[test]
fn lock_screen_and_grace_expiry_release_input_and_restore_layout() {
    let store = LedgerStore::open_in_memory().unwrap();
    let bridge = Arc::new(MockBridge::new(BridgePermissions {
        screen_recording: true,
        accessibility: true,
        screen_locked: false,
    }));
    let mut daemon = HostDaemon::new(store, HostIdentity::generate(), bridge.clone());
    let vp = ViewportSpec {
        width: 1320,
        height: 2868,
        scale: 3.0,
        orientation: Orientation::Portrait,
        virtual_display: true,
    };
    daemon
        .handle_handshake("iphone-1".into(), DevicePlatform::Ios, vp, 1_000, true)
        .unwrap();
    daemon.session.on_ice_state(false, 1_100, true, false, true);
    daemon.handle_switch_window(101, 2, 10).unwrap();

    daemon
        .handle_control_message(&ControlMessage::MouseButton {
            x: 0.5,
            y: 0.5,
            button: MouseButtonKind::Left,
            action: KeyAction::Down,
        })
        .unwrap();

    // Screen locks mid-session: must emit SessionLocked(true), release button, and block input.
    bridge.permissions.lock().unwrap().screen_locked = true;
    assert_eq!(
        daemon.poll_lock_state().unwrap(),
        Some(ControlMessage::SessionLocked { locked: true })
    );
    assert!(!daemon.session.can_inject_input());
    assert!(
        bridge
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.contains("pressed: false"))
    );

    // Grace period expiry stops media and runs recovery cleanup.
    daemon.on_peer_disconnected(5_000).unwrap();
    assert!(!daemon.tick_grace(10_000).unwrap());
    assert!(daemon.tick_grace(25_000).unwrap());
    assert!(daemon.active_virtual_display.is_none());
    let calls = bridge.calls.lock().unwrap().clone();
    assert!(calls.iter().any(|c| c == "stop_media"));
    assert!(calls.iter().any(|c| c == "retire_virtual_display:99"));
}

#[test]
fn corrupt_seed_file_fails_without_regeneration() {
    let dir = std::env::temp_dir().join(format!("openuu-seed-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("host_ed25519.seed"), b"corrupt-short").unwrap();
    let res = openuu_hostd::runtime::load_or_create_host_identity(&dir);
    assert!(res.is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn fetch_ice_servers_fetches_stun_and_turn_from_signal() {
    use futures_util::{SinkExt as _, StreamExt as _};
    use openuu_core::protocol::SignalMessage;
    use openuu_server::testsupport::TestDatabase;
    use openuu_server::{AppState, SignalConfig, build_router};

    let test_db = TestDatabase::new().await;
    let cfg = SignalConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        stun_urls: vec!["stun:127.0.0.1:3478".into()],
        turn_urls: vec!["turn:127.0.0.1:3478?transport=udp".into()],
        turn_shared_secret: Some("super-secret-turn".into()),
        turn_ttl_secs: 600,
        database_url: test_db.database_url().to_string(),
        webauthn: openuu_server::webauthn::WebAuthnConfig::default(),
        allow_legacy_mode: true,
        trust_proxy_headers: false,
    };
    let listener = tokio::net::TcpListener::bind(cfg.bind_addr).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_router(AppState::new(cfg).await.unwrap());
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let ws_url = format!("ws://{addr}/ws");
    assert!(
        openuu_hostd::webrtc_peer::fetch_ice_servers(&ws_url, "mac-local")
            .await
            .is_err(),
        "unregistered host must be rejected with 403"
    );

    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let reg = SignalMessage::RegisterHost {
        host_id: "mac-local".into(),
        host_name: "Test Mac".into(),
        host_pubkey_b64: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
    };
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::to_string(&reg).unwrap().into(),
    ))
    .await
    .unwrap();
    let _ack = ws.next().await.unwrap().unwrap();

    let servers = openuu_hostd::webrtc_peer::fetch_ice_servers(&ws_url, "mac-local")
        .await
        .unwrap();
    assert_eq!(servers.len(), 2);
    assert_eq!(servers[0].urls, vec!["stun:127.0.0.1:3478"]);
    assert_eq!(servers[1].urls, vec!["turn:127.0.0.1:3478?transport=udp"]);
    assert!(!servers[1].username.is_empty());
    assert!(!servers[1].credential.is_empty());

    server_task.abort();
}

#[tokio::test]
async fn signaling_loop_enforces_challenge_auth_ice_and_revocation() {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use futures_util::{SinkExt as _, StreamExt as _};
    use openuu_core::auth::MasterIdentity;
    use openuu_core::ledger::TrustedDeviceRecord;
    use openuu_core::protocol::{ControlMessage, PointerMessage, SignalMessage};
    use openuu_hostd::HostDaemonConfig;
    use openuu_hostd::bridge_ipc::MediaEvent;
    use openuu_server::{AppState, SignalConfig, build_router};
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;
    use tokio::sync::broadcast;
    use webrtc::api::APIBuilder;
    use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
    use webrtc::peer_connection::configuration::RTCConfiguration;
    use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;

    let test_db = openuu_server::testsupport::TestDatabase::new().await;
    let cfg = SignalConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        stun_urls: Vec::new(),
        turn_urls: Vec::new(),
        turn_shared_secret: None,
        turn_ttl_secs: 600,
        database_url: test_db.database_url().to_string(),
        webauthn: openuu_server::webauthn::WebAuthnConfig::default(),
        allow_legacy_mode: true,
        trust_proxy_headers: false,
    };
    let listener = tokio::net::TcpListener::bind(cfg.bind_addr).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_router(AppState::new(cfg).await.unwrap());
    let signal_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let ws_url = format!("ws://{addr}/ws");
    let host_identity = HostIdentity::generate();
    let host_pinned = host_identity.pinned();
    let client_identity = MasterIdentity::generate();

    let mut store = LedgerStore::open_in_memory().unwrap();
    store
        .upsert_trusted_device(&TrustedDeviceRecord {
            device_id: "iphone-1".into(),
            name: "iPhone".into(),
            platform: DevicePlatform::Ios,
            pubkey_pem: client_identity.public_key_bytes().to_vec(),
            created_at: 1,
            last_seen_at: 1,
            revoked: false,
        })
        .unwrap();

    let bridge = Arc::new(MockBridge::new(BridgePermissions {
        screen_recording: true,
        accessibility: true,
        screen_locked: false,
    }));
    let daemon = Arc::new(Mutex::new(HostDaemon::new(
        store,
        host_identity,
        bridge.clone(),
    )));
    let (media_tx, _) = broadcast::channel::<MediaEvent>(16);
    let host_cfg = HostDaemonConfig {
        data_dir: PathBuf::from("/tmp"),
        signal_url: ws_url.clone(),
        host_id: "mac-local".into(),
        host_name: "Test Mac".into(),
        bridge_bin: PathBuf::from("/nonexistent"),
        helper_bin: PathBuf::from("/nonexistent"),
    };

    let daemon_loop = Arc::clone(&daemon);
    let media_tx_feed = media_tx.clone();
    let loop_task = tokio::spawn(async move {
        if let Err(err) =
            openuu_hostd::webrtc_peer::run_signaling_loop(daemon_loop, host_cfg, media_tx).await
        {
            eprintln!("TEST loop_task exited with err: {err:?}");
        }
    });

    // Wait briefly for host registration on signal server.
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;

    // 1. Unauthenticated Offer must be rejected without touching the virtual display.
    let (mut rogue_ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let rogue_offer = SignalMessage::Offer {
        host_id: "mac-local".into(),
        device_id: "iphone-1".into(),
        sdp: "v=0\r\n".into(),
    };
    rogue_ws
        .send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::to_string(&rogue_offer).unwrap().into(),
        ))
        .await
        .unwrap();
    let err_txt = match tokio::time::timeout(std::time::Duration::from_secs(5), rogue_ws.next())
        .await
        .expect("timeout waiting for rogue_ws error")
        .unwrap()
        .unwrap()
    {
        tokio_tungstenite::tungstenite::Message::Text(t) => t.to_string(),
        _ => panic!("expected text error"),
    };
    assert!(matches!(
        serde_json::from_str::<SignalMessage>(&err_txt).unwrap(),
        SignalMessage::Error { code, .. } if code == "unauthorized"
    ));
    assert!(bridge.calls.lock().unwrap().is_empty());
    drop(rogue_ws);

    // 2. Real controller runs ConnectHello -> ConnectChallenge -> ConnectResponse -> WebRTC Offer/Answer.
    let (mut ctrl_ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let hello = SignalMessage::ConnectHello {
        host_id: "mac-local".into(),
        device_id: "iphone-1".into(),
        device_cert_json: None,
        known_revocation_seq: None,
    };
    ctrl_ws
        .send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::to_string(&hello).unwrap().into(),
        ))
        .await
        .unwrap();
    let chall_txt = match tokio::time::timeout(std::time::Duration::from_secs(5), ctrl_ws.next())
        .await
        .expect("timeout waiting for ConnectChallenge")
        .unwrap()
        .unwrap()
    {
        tokio_tungstenite::tungstenite::Message::Text(t) => t.to_string(),
        _ => panic!("expected challenge"),
    };
    let SignalMessage::ConnectChallenge {
        nonce_b64,
        host_pubkey_b64,
        host_sig_b64,
        ..
    } = serde_json::from_str::<SignalMessage>(&chall_txt).unwrap()
    else {
        panic!("expected ConnectChallenge, got {chall_txt}");
    };
    let nonce: [u8; 32] = STANDARD.decode(&nonce_b64).unwrap().try_into().unwrap();
    let host_sig = STANDARD.decode(&host_sig_b64).unwrap();
    let recv_pk: [u8; 32] = STANDARD
        .decode(&host_pubkey_b64)
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(recv_pk, host_pinned.pubkey);
    host_pinned
        .verify_host_handshake(&recv_pk, &nonce, "iphone-1", &host_sig)
        .unwrap();

    let transcript = openuu_core::auth::device_auth_transcript("iphone-1", &nonce);
    let device_sig = client_identity.sign(&transcript);
    let resp = SignalMessage::ConnectResponse {
        host_id: "mac-local".into(),
        device_id: "iphone-1".into(),
        nonce_b64,
        device_sig_b64: STANDARD.encode(&device_sig),
    };
    ctrl_ws
        .send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::to_string(&resp).unwrap().into(),
        ))
        .await
        .unwrap();

    let mut media_engine = webrtc::api::media_engine::MediaEngine::default();
    media_engine.register_default_codecs().unwrap();
    let api = APIBuilder::new().with_media_engine(media_engine).build();
    let pc = Arc::new(
        api.new_peer_connection(RTCConfiguration::default())
            .await
            .unwrap(),
    );
    pc.add_transceiver_from_kind(
        webrtc::rtp_transceiver::rtp_codec::RTPCodecType::Video,
        Some(webrtc::rtp_transceiver::RTCRtpTransceiverInit {
            direction: webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection::Recvonly,
            send_encodings: Vec::new(),
        }),
    )
    .await
    .unwrap();
    pc.add_transceiver_from_kind(
        webrtc::rtp_transceiver::rtp_codec::RTPCodecType::Audio,
        Some(webrtc::rtp_transceiver::RTCRtpTransceiverInit {
            direction: webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection::Recvonly,
            send_encodings: Vec::new(),
        }),
    )
    .await
    .unwrap();

    let (track_tx, mut track_rx) = tokio::sync::mpsc::channel::<String>(8);
    pc.on_track(Box::new(move |track, _, _| {
        let tx = track_tx.clone();
        Box::pin(async move {
            let kind = track.kind().to_string();
            let _ = track.read_rtp().await;
            let _ = tx.send(kind).await;
        })
    }));
    let ctrl_dc = pc.create_data_channel("control", None).await.unwrap();
    let ptr_dc = pc.create_data_channel("pointer", None).await.unwrap();

    let (open_tx, mut open_rx) = tokio::sync::mpsc::channel::<()>(2);
    let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel::<String>(8);
    let open_tx_clone = open_tx.clone();
    ctrl_dc.on_open(Box::new(move || {
        let tx = open_tx_clone.clone();
        Box::pin(async move {
            let _ = tx.send(()).await;
        })
    }));
    ctrl_dc.on_message(Box::new(move |m| {
        let tx = msg_tx.clone();
        Box::pin(async move {
            if let Ok(s) = String::from_utf8(m.data.to_vec()) {
                let _ = tx.send(s).await;
            }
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
                        host_id: "mac-local".into(),
                        device_id: "iphone-1".into(),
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
    ctrl_ws
        .send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::to_string(&SignalMessage::Offer {
                host_id: "mac-local".into(),
                device_id: "iphone-1".into(),
                sdp: offer.sdp,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();

    // Pump answer & ICE candidates until control DataChannel opens.
    let mut got_answer = false;
    let deadline = tokio::time::sleep(std::time::Duration::from_secs(10));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for control DataChannel open"),
            Some(_) = open_rx.recv() => break,
            Some(cand) = ice_rx.recv() => {
                ctrl_ws.send(tokio_tungstenite::tungstenite::Message::Text(serde_json::to_string(&cand).unwrap().into())).await.unwrap();
            }
            Some(Ok(tokio_tungstenite::tungstenite::Message::Text(txt))) = ctrl_ws.next() => {
                match serde_json::from_str::<SignalMessage>(&txt).unwrap() {
                    SignalMessage::Answer { sdp, .. } if !got_answer => {
                        got_answer = true;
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
                    SignalMessage::Error { code, message, .. } => panic!("unexpected error: {code}: {message}"),
                    _ => {}
                }
            }
        }
    }

    let hs = ControlMessage::Handshake {
        device_id: "iphone-1".into(),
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

    let win_list_txt = tokio::time::timeout(std::time::Duration::from_secs(4), msg_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        serde_json::from_str::<ControlMessage>(&win_list_txt).unwrap(),
        ControlMessage::WindowList { windows } if windows.len() == 1
    ));

    // Verify both H.264 video and Opus audio RTP packets arrive over the peer connection.
    let _ = media_tx_feed.send(MediaEvent::VideoH264 {
        pts_us: 1000,
        annex_b: vec![
            0, 0, 0, 1, 0x67, 0x42, 0xe0, 0x1f, 0, 0, 0, 1, 0x65, 0x88, 0x84,
        ],
    });
    let _ = media_tx_feed.send(MediaEvent::AudioOpus {
        pts_us: 1000,
        opus: vec![0xf8, 0xff, 0xfe],
    });
    let mut got_kinds = Vec::new();
    for _ in 0..2 {
        if let Ok(Some(kind)) =
            tokio::time::timeout(std::time::Duration::from_secs(3), track_rx.recv()).await
        {
            got_kinds.push(kind);
        }
    }
    assert!(
        got_kinds.iter().any(|k| k == "video"),
        "expected video RTP packet, got {got_kinds:?}"
    );
    assert!(
        got_kinds.iter().any(|k| k == "audio"),
        "expected audio RTP packet, got {got_kinds:?}"
    );

    ctrl_dc
        .send(
            &serde_json::to_vec(&ControlMessage::AudioControl { enabled: false })
                .unwrap()
                .into(),
        )
        .await
        .unwrap();
    ctrl_dc
        .send(
            &serde_json::to_vec(&ControlMessage::ClipboardText {
                text: "hello-clipboard".into(),
            })
            .unwrap()
            .into(),
        )
        .await
        .unwrap();
    ptr_dc
        .send(
            &serde_json::to_vec(&PointerMessage::MouseMove { x: 0.5, y: 0.5 })
                .unwrap()
                .into(),
        )
        .await
        .unwrap();

    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!daemon.lock().unwrap().audio_enabled.load(Ordering::Relaxed));
    assert!(
        bridge
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c == "set_clipboard:hello-clipboard")
    );
    assert!(
        bridge
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.starts_with("inject:Move"))
    );

    // 3. Revoking active device immediately tears down session and restores display.
    {
        let d = daemon.lock().unwrap();
        assert!(d.ledger.lock().unwrap().revoke_device("iphone-1").unwrap());
        d.session_abort_notify.notify_waiters();
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(
        bridge
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c == "retire_virtual_display:99")
    );

    let _ = pc.close().await;
    loop_task.abort();
    signal_task.abort();
}

#[tokio::test]
async fn control_socket_bind_account_persists_binding_and_blocks_legacy_pairing() {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use openuu_core::account::{DeviceCapabilities, DeviceCertParams, DeviceCertificate, OwnerId};
    use openuu_core::auth::{DeviceSubkeyVerifyingKey, MasterIdentity};
    use openuu_hostd::HostDaemonConfig;
    use openuu_hostd::runtime::{
        ControlSocketRequest, ControlSocketResponse, serve_control_socket,
    };
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::UnixStream;

    let tmp_dir = std::path::PathBuf::from(format!("/tmp/rsd-ipc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let sock_path = tmp_dir.join("hostd.sock");

    let host_identity = HostIdentity::generate();
    let host_pubkey_b64 = STANDARD.encode(host_identity.public_key_bytes());
    let store = LedgerStore::open(&tmp_dir.join("openuu.sqlite")).unwrap();
    let bridge = Arc::new(MockBridge::new(BridgePermissions {
        screen_recording: true,
        accessibility: true,
        screen_locked: false,
    }));
    let daemon = Arc::new(Mutex::new(HostDaemon::new(store, host_identity, bridge)));
    let cfg = HostDaemonConfig {
        data_dir: tmp_dir.clone(),
        signal_url: "ws://127.0.0.1:8443/ws".into(),
        host_id: "mac-local".into(),
        host_name: "My Mac".into(),
        bridge_bin: tmp_dir.join("bridge"),
        helper_bin: tmp_dir.join("helper"),
    };
    let sock_clone = sock_path.clone();
    let server = tokio::spawn(async move {
        let _ = serve_control_socket(&sock_clone, daemon, cfg).await;
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let mut stream = UnixStream::connect(&sock_path).await.unwrap();
    async fn rpc(stream: &mut UnixStream, req: &ControlSocketRequest) -> ControlSocketResponse {
        let mut line = serde_json::to_string(req).unwrap();
        line.push('\n');
        stream.write_all(line.as_bytes()).await.unwrap();
        let mut buf = String::new();
        let mut reader = BufReader::new(stream);
        reader.read_line(&mut buf).await.unwrap();
        serde_json::from_str(buf.trim()).unwrap()
    }

    let owner = MasterIdentity::generate();
    let owner_id = OwnerId::from_owner_pubkey(&owner.public_key_bytes());
    let valid_cert = DeviceCertificate::sign(
        &owner,
        DeviceCertParams {
            cert_version: 1,
            device_id: "dev_mac_bound".into(),
            device_pubkey: DeviceSubkeyVerifyingKey::Ed25519([9u8; 32]),
            host_pubkey_b64: Some(host_pubkey_b64),
            platform: DevicePlatform::MacOs,
            capabilities: DeviceCapabilities {
                can_be_controlled: true,
                can_control: true,
            },
            issued_at_unix: 1_733_280_000,
        },
    );

    let bind_resp = rpc(
        &mut stream,
        &ControlSocketRequest::BindAccount {
            owner_id: owner_id.as_str().to_string(),
            owner_pubkey_b64: STANDARD.encode(owner.public_key_bytes()),
            device_id: "dev_mac_bound".into(),
            signal_url: "wss://signal.example.com/ws".into(),
            display_name: "工作室 Mac".into(),
            device_cert_json: serde_json::to_string(&valid_cert).unwrap(),
            sharing_enabled: true,
        },
    )
    .await;
    assert!(matches!(bind_resp, ControlSocketResponse::Ack { ok: true }));

    let status_resp = rpc(&mut stream, &ControlSocketRequest::Status).await;
    match status_resp {
        ControlSocketResponse::Status(s) => {
            assert!(s.account_bound);
            assert_eq!(s.owner_id.as_deref(), Some(owner_id.as_str()));
            assert_eq!(s.device_id, "dev_mac_bound");
            assert!(s.sharing_enabled);
        }
        other => panic!("expected Status, got {other:?}"),
    }

    // Legacy 6-digit StartPairing must be blocked once bound to an account
    let pair_resp = rpc(&mut stream, &ControlSocketRequest::StartPairing).await;
    assert!(
        matches!(pair_resp, ControlSocketResponse::Error { ref error } if error == "account_mode_active"),
        "expected account_mode_active, got {pair_resp:?}"
    );

    server.abort();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}
