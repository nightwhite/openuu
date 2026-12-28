use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use openuu_core::auth::HostIdentity;
use openuu_core::input::DisplayRect;
use openuu_core::ledger::{LedgerStore, PlacedWindowRecord, SavedDisplayModeRecord};
use openuu_core::virtual_display::DisplayModePlan;
use openuu_hostd::bridge_ipc::MediaEvent;
use openuu_hostd::{
    BridgePermissions, DaemonError, HostDaemon, HostDaemonConfig, SystemBridge, WindowSnapshot,
};
use openuu_nsh_ext::{HostControl, OpenuuAuth, OpenuuSession, VirtualScreenPresets};
use openuu_server::{AppState, SignalConfig, build_router};
use tokio::sync::{Notify, broadcast};

#[test]
fn declarations_include_openuu_exports_and_exclude_video_buffers() {
    let ts = nsh_core::element::declarations(&openuu_nsh_ext::registry(), &[]);
    assert!(ts.contains("export interface OpenuuAuthModule"), "{ts}");
    assert!(ts.contains("export interface OpenuuAccountModule"), "{ts}");
    assert!(
        ts.contains("export interface RemoteApplicationModule"),
        "{ts}"
    );
    assert!(ts.contains("supported(): boolean;"), "{ts}");
    assert!(
        ts.contains("open(hostId: string, appId: string, appName: string): Promise<boolean>;"),
        "{ts}"
    );
    assert!(
        ts.contains("export declare class AccountDirectorySession"),
        "{ts}"
    );
    assert!(
        ts.contains("export interface VirtualScreenPresetsModule"),
        "{ts}"
    );
    assert!(ts.contains("export interface HostControlModule"), "{ts}");
    assert!(ts.contains("export declare class OpenuuSession"), "{ts}");
    assert!(ts.contains("sendTextCommit(text: string): void;"), "{ts}");
    assert!(ts.contains("sendClipboard(text: string): void;"), "{ts}");
    assert!(
        ts.contains("sendAppControl(payloadJson: string): void;"),
        "{ts}"
    );
    assert!(
        ts.contains("setAudioEnabled(enabled: boolean): void;"),
        "{ts}"
    );
    assert!(ts.contains("configure(configJson: string): void;"), "{ts}");
    assert!(ts.contains("pairHost("), "{ts}");
    for method in [
        "serviceSettings(",
        "pairedHostStatus(hostId: string): Promise<string>;",
        "configureService(",
        "pairByCode(",
        "setServiceSharing(",
        "newPairingCode(",
        "openPrivacyPane(screenCapture: boolean): boolean;",
        "revealHostApp(): boolean;",
    ] {
        assert!(ts.contains(method), "missing {method}");
    }
    assert!(ts.contains("installAndStartHostd("), "{ts}");
    assert!(
        !ts.contains("Uint8Array"),
        "video frames must never cross to JS:\n{ts}"
    );
    assert_eq!(
        openuu_nsh_ext::registry().undocumented(),
        Vec::<String>::new()
    );
}

#[test]
fn sessions_to_the_same_host_have_distinct_video_streams() {
    let first = OpenuuSession::new("windows-1".into());
    let second = OpenuuSession::new("windows-1".into());
    assert_ne!(first.stream_id(), second.stream_id());
}

#[tokio::test]
async fn cancellation_before_connect_releases_the_event_reader() {
    let mut session = OpenuuSession::new("not-yet-verified".into());
    session.disconnect();
    let event = tokio::time::timeout(std::time::Duration::from_secs(1), session.recv_event())
        .await
        .expect("disconnect must wake a pending reader");
    assert_eq!(event.as_deref(), Some(r#"{"event":"closed"}"#));
}

#[test]
fn windows_desktop_viewport_uses_the_desktop_display_plan() {
    let viewport = r#"{"width":2560,"height":1440,"scale":2.0,"orientation":"landscape","virtual_display":true}"#;
    let windows =
        VirtualScreenPresets::compute_plan_json(viewport.into(), "windows".into()).unwrap();
    let mac = VirtualScreenPresets::compute_plan_json(viewport.into(), "mac_os".into()).unwrap();
    assert_eq!(windows, mac);
}

#[test]
fn auth_and_session_validation_enforce_wallet_and_text_limits() {
    let secret = OpenuuAuth::create_wallet_secret();
    assert!(secret.starts_with("rsdesk-rk1:"));
    let pubkey = OpenuuAuth::import_wallet_secret(secret).unwrap();
    assert!(!pubkey.is_empty());

    let session = OpenuuSession::new("mac-studio".into());
    assert!(session.send_text_commit("你好".into()).is_ok());
    // More than one message holds is split, never refused: the field was already cleared.
    assert!(session.send_text_commit("字".repeat(171)).is_ok());
    assert!(
        session
            .send_app_control(
                r#"{"type":"key_event","key_code":1,"modifiers":0,"action":"down"}"#.into()
            )
            .is_err()
    );
    assert!(
        session
            .send_app_control(r#"{"type":"launch_app","request_id":1,"app_id":""}"#.into())
            .is_err()
    );
    assert!(
        session
            .send_app_control(r#"{"type":"request_apps","request_id":1}"#.into())
            .is_err()
    );
    assert_eq!(
        session
            .send_app_control(r#"{"type":"privacy_screen","enabled":true}"#.into())
            .unwrap_err(),
        "session is not connected"
    );
}

#[tokio::test]
async fn host_control_status_reports_error_when_daemon_socket_missing() {
    let missing_dir =
        std::env::temp_dir().join(format!("openuu-missing-sock-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&missing_dir);
    unsafe {
        std::env::set_var("OPENUU_DATA_DIR", &missing_dir);
    }
    let res = HostControl::status().await;
    assert!(
        res.is_err(),
        "offline daemon must return Err instead of fake status: {res:?}"
    );
}

#[test]
fn persistent_mac_controller_key_roundtrips_and_fails_on_corrupt_seed() {
    let dir = std::env::temp_dir().join(format!("openuu-ctrl-key-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let pk1 = OpenuuAuth::ensure_controller_pubkey(dir.to_string_lossy().into_owned()).unwrap();
    let pk2 = OpenuuAuth::ensure_controller_pubkey(dir.to_string_lossy().into_owned()).unwrap();
    assert_eq!(pk1, pk2);

    std::fs::write(dir.join("controller_ed25519.seed"), b"bad").unwrap();
    assert!(OpenuuAuth::ensure_controller_pubkey(dir.to_string_lossy().into_owned()).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[derive(Default)]
struct LoopbackBridge {
    desktop_active: std::sync::atomic::AtomicBool,
    actions: Mutex<Vec<openuu_core::input::InjectedAction>>,
    /// How many milliseconds macOS takes to answer a permission check.
    check_delay: std::sync::atomic::AtomicU64,
    keyframes: std::sync::atomic::AtomicU64,
}
impl SystemBridge for LoopbackBridge {
    fn check_session_status(&self) -> Result<(BridgePermissions, Option<bool>), DaemonError> {
        let delay = self.check_delay.load(std::sync::atomic::Ordering::Relaxed);
        std::thread::sleep(std::time::Duration::from_millis(delay));
        let active = self
            .desktop_active
            .load(std::sync::atomic::Ordering::Relaxed);
        Ok((self.check_permissions()?, Some(active)))
    }
    fn check_permissions(&self) -> Result<BridgePermissions, DaemonError> {
        Ok(BridgePermissions {
            screen_recording: true,
            accessibility: true,
            screen_locked: false,
        })
    }
    fn list_display_modes(&self) -> Result<Vec<SavedDisplayModeRecord>, DaemonError> {
        Ok(vec![])
    }
    fn list_apps(&self) -> Result<Vec<openuu_core::protocol::AppSummary>, DaemonError> {
        Ok(vec![openuu_core::protocol::AppSummary {
            app_id: "test.finder".into(),
            name: "Finder".into(),
            running: true,
        }])
    }
    fn launch_app(&self, app_id: &str) -> Result<i32, DaemonError> {
        if app_id == "test.finder" {
            Ok(900)
        } else {
            Err(DaemonError::Bridge("application not found".into()))
        }
    }
    fn list_windows(&self, _v: Option<u32>) -> Result<Vec<WindowSnapshot>, DaemonError> {
        Ok(vec![WindowSnapshot {
            window_id: 77,
            pid: 900,
            app_name: "Finder".into(),
            title: "Home".into(),
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 600.0,
            was_fullscreen: false,
            was_minimized: false,
            is_on_virtual_display: false,
        }])
    }
    fn display_bounds(&self, _d: u32) -> Result<DisplayRect, DaemonError> {
        Ok(DisplayRect {
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
        })
    }
    fn create_virtual_display(&self, _p: &DisplayModePlan, _n: &str) -> Result<u32, DaemonError> {
        Ok(55)
    }
    fn reshape_virtual_display(&self, _d: u32, _p: &DisplayModePlan) -> Result<(), DaemonError> {
        Ok(())
    }
    fn move_window(
        &self,
        _p: i32,
        _w: u32,
        _d: u32,
        _b: f64,
        _f: i32,
    ) -> Result<bool, DaemonError> {
        Ok(true)
    }
    fn undo_font(&self, _p: i32, _w: u32, _s: i32) -> Result<(), DaemonError> {
        Ok(())
    }
    fn restore_window(&self, _r: &PlacedWindowRecord) -> Result<bool, DaemonError> {
        Ok(true)
    }
    fn restore_display_mode(&self, _m: &SavedDisplayModeRecord) -> Result<bool, DaemonError> {
        Ok(true)
    }
    fn retire_virtual_display(&self, _s: u32) -> Result<bool, DaemonError> {
        Ok(true)
    }
    fn inject_action(
        &self,
        action: &openuu_core::input::InjectedAction,
    ) -> Result<(), DaemonError> {
        self.actions.lock().unwrap().push(action.clone());
        Ok(())
    }
    fn start_media(&self, _d: u32, _w: u32, _h: u32) -> Result<(), DaemonError> {
        self.desktop_active
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
    fn reconfigure_media(&self, d: u32, w: u32, h: u32) -> Result<(), DaemonError> {
        self.start_media(d, w, h)
    }
    fn stop_media(&self) -> Result<(), DaemonError> {
        self.desktop_active
            .store(false, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
    fn request_keyframe(&self) -> Result<(), DaemonError> {
        self.keyframes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
    fn set_clipboard(&self, _t: &str) -> Result<(), DaemonError> {
        Ok(())
    }
    fn release_stuck_inputs_on_recovery(&self) -> Result<(), DaemonError> {
        Ok(())
    }
}

/// A way to the service of the controller's own, which `notify_waiters` cuts.
async fn cuttable_link(service: std::net::SocketAddr) -> (std::net::SocketAddr, Arc<Notify>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let cut = Arc::new(Notify::new());
    let on_cut = Arc::clone(&cut);
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let mut server = tokio::net::TcpStream::connect(service).await.unwrap();
            let cut = Arc::clone(&on_cut);
            tokio::spawn(async move {
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut client, &mut server) => {}
                    _ = cut.notified() => {}
                }
            });
        }
    });
    (address, cut)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn mac_controller_pairs_authenticates_and_connects_over_webrtc() {
    let dir = std::env::temp_dir().join(format!("openuu-nsh-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let dev_pub = OpenuuAuth::ensure_controller_pubkey(dir.to_string_lossy().into_owned()).unwrap();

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
    let host_id_key = HostIdentity::generate();
    let host_pub_b64 = STANDARD.encode(host_id_key.public_key_bytes());
    let store = LedgerStore::open_in_memory().unwrap();
    let bridge = Arc::new(LoopbackBridge::default());
    let daemon = Arc::new(Mutex::new(HostDaemon::new(
        store,
        host_id_key,
        bridge.clone(),
    )));
    let token = openuu_core::auth::PairingToken::generate(
        "mac-local",
        "Mac Local",
        ws_url.clone(),
        STANDARD.decode(&host_pub_b64).unwrap().try_into().unwrap(),
        chrono_now(),
        300,
    );
    let pair_code = token.code_6digit.clone();
    daemon.lock().unwrap().current_pairing = Some(token);

    // A host that falls behind asks for a keyframe itself, which would hide a stuck controller.
    let (media_tx, _) = broadcast::channel(1024);
    let media = media_tx.clone();
    let host_cfg = HostDaemonConfig {
        data_dir: dir.clone(),
        signal_url: ws_url.clone(),
        host_id: "mac-local".into(),
        host_name: "Mac Local".into(),
        bridge_bin: std::path::PathBuf::from("/nonexistent"),
        helper_bin: std::path::PathBuf::from("/nonexistent"),
    };
    let daemon_loop = Arc::clone(&daemon);
    let loop_task = tokio::spawn(async move {
        let _ =
            openuu_hostd::webrtc_peer::run_signaling_loop(daemon_loop, host_cfg, media_tx).await;
    });
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;

    let hosts_json = OpenuuAuth::list_online_hosts(ws_url.clone()).await.unwrap();
    assert!(hosts_json.contains("mac-local"), "{hosts_json}");

    let pair_json = OpenuuAuth::pair_host(
        ws_url.clone(),
        "mac-local".into(),
        "mac-ctrl-1".into(),
        "MacBook".into(),
        dev_pub,
        pair_code,
    )
    .await
    .unwrap();
    assert!(pair_json.contains("fingerprint"), "{pair_json}");

    let (link, cut_link) = cuttable_link(addr).await;
    let mut session = OpenuuSession::new("mac-local".into());
    session
        .configure(
            serde_json::json!({
                "signal_url": format!("ws://{link}/ws"),
                "host_pubkey_b64": host_pub_b64,
                "device_id": "mac-ctrl-1",
                "data_dir": dir.to_string_lossy(),
            })
            .to_string(),
        )
        .unwrap();
    session.connect(
        serde_json::json!({
            "width": 1920,
            "height": 1080,
            "scale": 2.0,
            "orientation": "landscape",
            "virtual_display": false,
        })
        .to_string(),
    );

    // Wait briefly for WebRTC handshake and DataChannel window list on host daemon.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(6);
    while tokio::time::Instant::now() < deadline {
        if daemon.lock().unwrap().active_controller_id.as_deref() == Some("mac-ctrl-1") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(
        daemon.lock().unwrap().active_controller_id.as_deref(),
        Some("mac-ctrl-1")
    );
    let st = session.state_json();
    assert!(!st.contains("\"failed\""), "{st}");

    session
        .send_app_control(r#"{"type":"request_apps","request_id":41}"#.into())
        .unwrap();
    let apps = wait_for_app_event(&session, "app_list").await;
    assert_eq!(apps["request_id"], 41);
    assert_eq!(apps["apps"][0]["app_id"], "test.finder");
    session
        .send_app_control(r#"{"type":"launch_app","request_id":42,"app_id":"test.finder"}"#.into())
        .unwrap();
    let launch = wait_for_app_event(&session, "app_launch_result").await;
    assert_eq!(launch["request_id"], 42);
    assert_eq!(launch["pid"], 900);

    // The picture and input do not run through the service: losing it must not end the session.
    // Everything below happens without it.
    cut_link.notify_waiters();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let st = session.state_json();
    assert!(st.contains("\"connected\""), "{st}");

    // Sound that arrives first must not keep the picture from being received. The controller asks
    // for a keyframe as soon as it reads a picture it cannot decode.
    let asked = || bridge.keyframes.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(asked(), 0);
    for tick in 0..250 {
        let pts_us = tick * 20_000;
        let opus = vec![0xfc, 0xff, 0xfe];
        media.send(MediaEvent::AudioOpus { pts_us, opus }).unwrap();
        if tick >= 25 {
            let annex_b = vec![0, 0, 0, 1, 0x61, 1, 2, 3];
            media
                .send(MediaEvent::VideoH264 { pts_us, annex_b })
                .unwrap();
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        if asked() > 0 {
            break;
        }
    }
    assert!(asked() > 0, "sound kept the picture from being received");

    // Use the native viewer's stream sink and both real data channels. The
    // loopback host records actions in memory, never in the operating system.
    use openuu_core::input::InjectedAction;
    use openuu_nsh_ext::view_input::{ViewInputEvent, publish};
    let stream = session.stream_id();
    publish(&stream, ViewInputEvent::PointerMove { x: 0.25, y: 0.5 });
    for down in [true, false] {
        publish(
            &stream,
            ViewInputEvent::Button {
                x: 0.25,
                y: 0.5,
                button: "left".into(),
                down,
                clicks: Some(2),
            },
        );
    }
    for down in [true, false] {
        publish(
            &stream,
            ViewInputEvent::Key {
                key_code: 0,
                modifiers: 0,
                down,
                text: down.then(|| "q".into()),
            },
        );
    }
    publish(
        &stream,
        ViewInputEvent::Text {
            text: "你好".into(),
        },
    );
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while bridge.actions.lock().unwrap().len() < 6 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("viewer events missing on the simulated host");
    let mut actions = bridge.actions.lock().unwrap().clone();
    // Pointer and control are independent. Only control is ordered.
    let pointer = actions
        .iter()
        .position(|a| {
            matches!(
                a,
                InjectedAction::Move {
                    x: 480.0,
                    y: 540.0,
                    ..
                }
            )
        })
        .unwrap();
    actions.remove(pointer);
    assert!(matches!(actions.as_slice(), [
        InjectedAction::Button { x: 480.0, y: 540.0, pressed: true, clicks: Some(2), .. },
        InjectedAction::Button { pressed: false, clicks: Some(2), .. },
        InjectedAction::Key { key_code: 0, down: true, text: Some(typed), .. },
        InjectedAction::Key { key_code: 0, down: false, text: None, .. },
        InjectedAction::UnicodeText(text),
    ] if typed == "q" && text == "你好"));

    // Only the newest mouse move waits, so a burst is not replayed on the Mac move by move.
    let moves = || {
        let actions = bridge.actions.lock().unwrap();
        let moved = actions.iter().filter_map(|action| match action {
            InjectedAction::Move { x, .. } => Some(*x),
            _ => None,
        });
        moved.collect::<Vec<_>>()
    };
    let before = moves().len();
    for step in 1..=200 {
        let x = f64::from(step) / 400.0;
        publish(&stream, ViewInputEvent::PointerMove { x, y: 0.5 });
    }
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while moves().last() != Some(&960.0) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the newest mouse position never arrived");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let burst = moves().len() - before;
    assert!(
        burst <= 20,
        "{burst} of 200 moves made in one go reached the Mac"
    );

    // Far more moves than may be unacknowledged at once (about 10): each acknowledgement makes
    // room again.
    let before = moves().len();
    for step in 1..=200 {
        let x = 0.5 - f64::from(step) / 800.0;
        publish(&stream, ViewInputEvent::PointerMove { x, y: 0.5 });
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while moves().last() != Some(&480.0) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the pointer stopped following");
    let followed = moves().len() - before;
    assert!(
        followed > 100,
        "only {followed} of 200 steady moves arrived"
    );

    // macOS can take a second to answer the permission check that repeats during a session. Clicks
    // must not wait for it.
    let relaxed = std::sync::atomic::Ordering::Relaxed;
    bridge.check_delay.store(1_000, relaxed);
    let mut slowest = std::time::Duration::ZERO;
    for click in 0..20 {
        let before = bridge.actions.lock().unwrap().len();
        let sent = std::time::Instant::now();
        publish(
            &stream,
            ViewInputEvent::Button {
                x: 0.25,
                y: 0.5,
                button: "left".into(),
                down: click % 2 == 0,
                clicks: None,
            },
        );
        while bridge.actions.lock().unwrap().len() == before {
            assert!(sent.elapsed().as_secs() < 10, "a click never arrived");
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        slowest = slowest.max(sent.elapsed());
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    }
    bridge.check_delay.store(0, relaxed);
    assert!(
        slowest.as_millis() < 500,
        "a click waited {slowest:?} for a permission check"
    );

    // A long commit, from the native view or from a text field, arrives whole in pieces the host accepts.
    for from_view in [true, false] {
        let long = "长文本👋".repeat(100); // 1,600 bytes
        let before = bridge.actions.lock().unwrap().len();
        if from_view {
            publish(&stream, ViewInputEvent::Text { text: long.clone() });
        } else {
            session.send_text_commit(long.clone()).unwrap();
        }
        let typed = || {
            bridge.actions.lock().unwrap()[before..]
                .iter()
                .filter_map(|action| match action {
                    InjectedAction::UnicodeText(piece) => Some(piece.as_str()),
                    _ => None,
                })
                .collect::<String>()
        };
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while typed().len() < long.len() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("a long commit never arrived whole");
        assert_eq!(typed(), long);
    }

    // A second session with the same Mac, this one waiting for a picture that never comes: its
    // viewer is aimed at a Mac, and no native view draws here. The release of a key must still go
    // over then, or a key held when such a wait starts is typed on over there. Nothing else may,
    // not even the release of a click made now, which would move the Mac's pointer.
    #[cfg(target_os = "macos")]
    {
        session.disconnect();
        session = OpenuuSession::new("mac-local".into());
        session
            .configure(
                serde_json::json!({
                    "signal_url": ws_url,
                    "host_pubkey_b64": host_pub_b64,
                    "device_id": "mac-ctrl-1",
                    "data_dir": dir.to_string_lossy(),
                    "target_platform": "mac_os",
                })
                .to_string(),
            )
            .unwrap();
        session.connect(
            serde_json::json!({
                "width": 1920,
                "height": 1080,
                "scale": 2.0,
                "orientation": "landscape",
                "virtual_display": false,
            })
            .to_string(),
        );
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !session.state_json().contains("waiting_video") {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the second session never began to wait for its picture");
        let before = bridge.actions.lock().unwrap().len();
        let stream = session.stream_id();
        // The control channel is ordered: a release of the click would arrive first.
        for down in [true, false] {
            publish(
                &stream,
                ViewInputEvent::Button {
                    x: 0.25,
                    y: 0.5,
                    button: "left".into(),
                    down,
                    clicks: None,
                },
            );
        }
        for down in [true, false] {
            publish(
                &stream,
                ViewInputEvent::Key {
                    key_code: 7,
                    modifiers: 0,
                    down,
                    text: None,
                },
            );
        }
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while bridge.actions.lock().unwrap().len() == before {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("a release was lost while the controller waited for the picture");
        assert!(session.state_json().contains("waiting_video"));
        assert!(matches!(
            bridge.actions.lock().unwrap()[before..],
            [InjectedAction::Key {
                key_code: 7,
                down: false,
                ..
            }]
        ));
    }

    // Simulate macOS ending screen sharing while the data channel is healthy.
    // The host must end control, not restart capture on a repeating timer.
    bridge.stop_media().unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while daemon.lock().unwrap().active_controller_id.is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("control remained active after screen sharing stopped");
    assert!(!daemon.lock().unwrap().session.can_inject_input());
    assert!(
        !bridge
            .desktop_active
            .load(std::sync::atomic::Ordering::Relaxed)
    );
    session.disconnect();
    loop_task.abort();
    signal_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verified_controller_setup_distinguishes_local_reload_and_storage_failures() {
    use openuu_nsh_ext::service;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    let dir = std::env::temp_dir().join(format!("ou-setup-{}", rand::random::<u64>()));
    std::fs::create_dir(&dir).unwrap();
    let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", relay.local_addr().unwrap());
    let key = uuid::Uuid::new_v4().simple().to_string();
    let app = axum::Router::new().route(
        "/v1/service",
        axum::routing::get(|| async { axum::Json(serde_json::json!({"pairing_version":1})) }),
    );
    let server = tokio::spawn(async move { axum::serve(relay, app).await.unwrap() });
    let socket = UnixListener::bind(dir.join("hostd.sock")).unwrap();
    let daemon = std::thread::spawn(move || {
        for ok in [false, true] {
            // The reachability probe opens a connection without sending a request.
            drop(socket.accept().unwrap());
            let (mut stream, _) = socket.accept().unwrap();
            let mut request = String::new();
            BufReader::new(&stream).read_line(&mut request).unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&request).unwrap()["op"],
                "reload_service"
            );
            writeln!(stream, "{}", serde_json::json!({"ok":ok})).unwrap();
        }
    });
    for failed in [true, false] {
        let result = service::configure(&dir, &origin, &key).await.unwrap();
        assert!(!result.contains(&key));
        let settings: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert_eq!(settings["configured"], true);
        assert_eq!(settings["serverUrl"], origin);
        assert_eq!(settings["sharing"], false);
        assert_eq!(settings["hostReloadFailed"], failed);
    }
    daemon.join().unwrap();
    let invalid_dir = dir.join("not-a-directory");
    std::fs::write(&invalid_dir, b"file").unwrap();
    assert_eq!(
        service::configure(&invalid_dir, &origin, &key)
            .await
            .unwrap_err(),
        "service_storage"
    );
    server.abort();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn paired_host_status_only_queries_saved_targets_and_distinguishes_errors() {
    use axum::http::{HeaderMap, StatusCode, Uri};
    use openuu_core::service::{PairedHost, SERVICE_KEY_HEADER, ServiceSettings};
    use openuu_nsh_ext::service::paired_host_status;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = std::env::temp_dir().join(format!("ou-status-{}", rand::random::<u64>()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let key = uuid::Uuid::new_v4().simple().to_string();
    let mut profile = ServiceSettings::new(&origin, &key).unwrap();
    profile.hosts.push(PairedHost {
        host_id: "mac-test".into(),
        host_name: "Test Mac".into(),
        signal_url: profile.signal_url.clone(),
        device_id: "controller".into(),
        fingerprint: "test".into(),
        host_pubkey_b64: STANDARD.encode([1; 32]),
    });
    ServiceSettings::update(&dir, |_| Ok(profile)).unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let calls = count.clone();
    let app = axum::Router::new().route(
        "/v1/ice-config",
        axum::routing::get(move |uri: Uri, headers: HeaderMap| {
            assert_eq!(uri.query(), Some("host_id=mac-test"));
            assert!(headers[SERVICE_KEY_HEADER] == key);
            assert!(!headers.contains_key("authorization"));
            let index = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                match index {
                    0 => (StatusCode::UNAUTHORIZED, ""),
                    1 => (StatusCode::OK, "{}"),
                    2 => (StatusCode::SERVICE_UNAVAILABLE, ""),
                    3 => (StatusCode::FORBIDDEN, ""),
                    _ => (StatusCode::OK, r#"{"stun":[],"turn":[]}"#),
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    assert_eq!(
        paired_host_status(&dir, "not-saved").await.unwrap(),
        "unknown"
    );
    assert_eq!(count.load(Ordering::SeqCst), 0);
    for expected in ["unknown", "unknown", "unknown", "offline", "online"] {
        assert_eq!(
            paired_host_status(&dir, "mac-test").await.unwrap(),
            expected
        );
    }
    assert_eq!(count.load(Ordering::SeqCst), 5);
    server.abort();
    let _ = server.await;
    assert_eq!(
        paired_host_status(&dir, "mac-test").await.unwrap(),
        "unknown"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn private_service_code_connects_only_the_selected_mac_and_survives_restart() {
    use openuu_core::service::{ServiceSettings, private_host_id};
    use openuu_nsh_ext::service;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    async fn ipc(dir: &std::path::Path, request: serde_json::Value) -> serde_json::Value {
        let mut socket = tokio::net::UnixStream::connect(dir.join("hostd.sock"))
            .await
            .unwrap();
        socket
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let mut line = String::new();
        tokio::io::BufReader::new(socket)
            .read_line(&mut line)
            .await
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }
    let base = std::env::temp_dir().join(format!("ou-{}", rand::random::<u64>()));
    let controller = base.join("control");
    let database = openuu_server::testsupport::TestDatabase::new().await;
    let cfg = SignalConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        stun_urls: vec![],
        turn_urls: vec![],
        turn_shared_secret: None,
        turn_ttl_secs: 600,
        database_url: database.database_url().to_string(),
        webauthn: Default::default(),
        allow_legacy_mode: true,
        trust_proxy_headers: false,
    };
    let listener = tokio::net::TcpListener::bind(cfg.bind_addr).await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let key = uuid::Uuid::new_v4().simple().to_string();
    let app = openuu_server::build_private_router(AppState::new(cfg).await.unwrap(), key.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let settings = service::configure(&controller, &origin, &key)
        .await
        .unwrap();
    assert!(!settings.contains(&key));
    let wrong = uuid::Uuid::new_v4().simple().to_string();
    assert_eq!(
        service::configure(&controller, &origin, &wrong)
            .await
            .unwrap_err(),
        "服务密钥不正确"
    );
    assert!(
        ServiceSettings::load(&controller)
            .unwrap()
            .unwrap()
            .same_service(&ServiceSettings::new(&origin, &key).unwrap())
    );
    let mut macs = Vec::new();
    for name in ["first", "second"] {
        let dir = base.join(name);
        let mut profile = ServiceSettings::new(&origin, &key).unwrap();
        profile.sharing = true;
        ServiceSettings::update(&dir, |_| Ok(profile)).unwrap();
        let identity = openuu_hostd::runtime::load_or_create_host_identity(&dir).unwrap();
        let id = private_host_id(&identity.public_key_bytes());
        let host = Arc::new(Mutex::new(HostDaemon::new(
            openuu_hostd::runtime::open_daemon_ledger(&dir).unwrap(),
            identity,
            Arc::new(LoopbackBridge::default()),
        )));
        let cfg = HostDaemonConfig {
            data_dir: dir.clone(),
            signal_url: "ws://127.0.0.1:1/ws".into(),
            host_id: "mac-local".into(),
            host_name: name.into(),
            bridge_bin: Default::default(),
            helper_bin: Default::default(),
        };
        let (tx, _) = broadcast::channel(16);
        let signaling = host.clone();
        let signal_config = cfg.clone();
        let relay = tokio::spawn(async move {
            // Like hostd, reload the same identity and ledger when sharing changes.
            loop {
                openuu_hostd::webrtc_peer::run_signaling_loop(
                    signaling.clone(),
                    signal_config.clone(),
                    tx.clone(),
                )
                .await
                .unwrap();
            }
        });
        let daemon = host.clone();
        let sock = dir.join("hostd.sock");
        let local = tokio::spawn(async move {
            openuu_hostd::runtime::serve_control_socket(&sock, daemon, cfg).await
        });
        tokio::time::timeout(Duration::from_secs(8), async {
            while !dir.join("hostd.sock").exists() || !host.lock().unwrap().service_online {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            ipc(&dir, serde_json::json!({"op":"new_service_code"})).await["ok"],
            true
        );
        let code = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let st = ipc(&dir, serde_json::json!({"op":"service_status"})).await;
                if let Some(code) = st["code"].as_str() {
                    break code.to_string();
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(code.len(), 8);
        macs.push((host, id, code, relay, local));
    }
    let target = &macs[1];
    // A local code issued between UI refreshes must remain usable by the other device.
    let local = service::pair_by_code(&base.join("second"), &target.2).await;
    assert!(local.unwrap_err().contains("本机的授权码"));
    let result = service::pair_by_code(&controller, &target.2).await.unwrap();
    assert!(!result.contains(&key));
    let paired: serde_json::Value = serde_json::from_str(&result).unwrap();
    assert_eq!(paired["hostId"], target.1);
    assert_eq!(paired["hostName"], "second");
    assert!(service::pair_by_code(&controller, &target.2).await.is_err());
    assert!(
        macs[0]
            .0
            .lock()
            .unwrap()
            .ledger
            .lock()
            .unwrap()
            .list_trusted_devices()
            .unwrap()
            .is_empty()
    );
    let fresh: serde_json::Value =
        serde_json::from_str(&service::summary(&controller).unwrap()).unwrap();
    assert_eq!(fresh["hosts"][0], paired);
    let profile_bytes = std::fs::read(controller.join("service.json")).unwrap();
    assert_eq!(
        service::paired_host_status(&controller, &macs[0].1)
            .await
            .unwrap(),
        "unknown"
    );
    assert_eq!(
        service::paired_host_status(&controller, &target.1)
            .await
            .unwrap(),
        "online"
    );
    // Pausing and resuming sharing must neither mint a code nor revoke the original grant.
    #[cfg(target_os = "macos")]
    {
        let dir = base.join("second");
        service::set_sharing(&dir, false).await.unwrap();
        tokio::time::timeout(Duration::from_secs(8), async {
            while service::paired_host_status(&controller, &target.1)
                .await
                .unwrap()
                != "offline"
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        assert!(target.0.lock().unwrap().current_pairing.is_none());
        let status = ipc(&dir, serde_json::json!({"op":"service_status"})).await;
        assert_eq!(status["screen_recording"], true);
        assert_eq!(status["accessibility"], true);
        // Reopen the host's persisted identity and grants before authenticating again.
        {
            let mut daemon = target.0.lock().unwrap();
            daemon.identity = openuu_hostd::runtime::load_or_create_host_identity(&dir).unwrap();
            assert_eq!(
                private_host_id(&daemon.identity.public_key_bytes()),
                target.1
            );
            *daemon.ledger.lock().unwrap() =
                openuu_hostd::runtime::open_daemon_ledger(&dir).unwrap();
        }
        service::set_sharing(&dir, true).await.unwrap();
        assert!(target.0.lock().unwrap().current_pairing.is_none());
        tokio::time::timeout(Duration::from_secs(8), async {
            while !target.0.lock().unwrap().service_online {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
    }
    assert!(profile_bytes == std::fs::read(controller.join("service.json")).unwrap());
    let mut session = OpenuuSession::new(target.1.clone());
    session.configure(serde_json::json!({"signal_url":paired["signalUrl"],"host_pubkey_b64":paired["hostPubkeyB64"],"device_id":paired["deviceId"],"data_dir":controller}).to_string()).unwrap();
    session.connect(serde_json::json!({"width":1280,"height":720,"scale":1.0,"orientation":"landscape","virtual_display":false}).to_string());
    tokio::time::timeout(Duration::from_secs(10), async {
        while target.0.lock().unwrap().active_controller_id.as_deref()
            != paired["deviceId"].as_str()
        {
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
    })
    .await
    .expect("paired identity must survive controller restart and authenticate via ICE/WS");
    assert!(macs[0].0.lock().unwrap().active_controller_id.is_none());
    // Changing the target display must keep the existing authenticated peer.
    let stream = session.stream_id();
    session.connect(serde_json::json!({"width":1280,"height":720,"scale":1.0,"orientation":"landscape","virtual_display":true}).to_string());
    tokio::time::timeout(Duration::from_secs(5), async {
        while target.0.lock().unwrap().active_virtual_display != Some(55) {
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .expect("the same paired controller must be able to enter a virtual display");
    assert_eq!(session.stream_id(), stream);
    session.restore_physical_display();
    tokio::time::timeout(Duration::from_secs(5), async {
        while target.0.lock().unwrap().active_virtual_display.is_some() {
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .expect("switching back must retire the virtual display");
    let grant = ipc(
        &base.join("second"),
        serde_json::json!({"op":"list_trusted_devices"}),
    )
    .await;
    assert_eq!(grant[0]["device_id"], paired["deviceId"]);
    let revoke = ipc(
        &base.join("second"),
        serde_json::json!({"op":"revoke_device","device_id":paired["deviceId"]}),
    )
    .await;
    assert_eq!(revoke["ok"], true);
    tokio::time::timeout(Duration::from_secs(4), async {
        while target.0.lock().unwrap().active_controller_id.is_some() {
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .unwrap();
    session.disconnect();

    // A host that is about to exit closes the connection itself. Otherwise the controlling device
    // would keep the last picture until its network timeout, which takes at least five seconds.
    let (host, id, code, ..) = &macs[0];
    let paired = service::pair_by_code(&controller, code).await.unwrap();
    let paired: serde_json::Value = serde_json::from_str(&paired).unwrap();
    let mut session = OpenuuSession::new(id.clone());
    session.configure(serde_json::json!({"signal_url":paired["signalUrl"],"host_pubkey_b64":paired["hostPubkeyB64"],"device_id":paired["deviceId"],"data_dir":controller}).to_string()).unwrap();
    session.connect(serde_json::json!({"width":1280,"height":720,"scale":1.0,"orientation":"landscape","virtual_display":false}).to_string());
    tokio::time::timeout(Duration::from_secs(10), async {
        while host.lock().unwrap().active_controller_id.is_none() {
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .expect("the second Mac must accept its own code");

    // Another device takes that Mac over. The one that had it is told so and stays away, although
    // the Mac closes its connection before it says why.
    let other = base.join("other");
    service::configure(&other, &origin, &key).await.unwrap();
    let dir = base.join("first");
    assert_eq!(
        ipc(&dir, serde_json::json!({"op":"new_service_code"})).await["ok"],
        true
    );
    let code = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let status = ipc(&dir, serde_json::json!({"op":"service_status"})).await;
            if let Some(code) = status["code"].as_str() {
                break code.to_string();
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .unwrap();
    let second = service::pair_by_code(&other, &code).await.unwrap();
    let second: serde_json::Value = serde_json::from_str(&second).unwrap();
    let mut taker = OpenuuSession::new(id.clone());
    taker.configure(serde_json::json!({"signal_url":second["signalUrl"],"host_pubkey_b64":second["hostPubkeyB64"],"device_id":second["deviceId"],"data_dir":other}).to_string()).unwrap();
    taker.connect(serde_json::json!({"width":1280,"height":720,"scale":1.0,"orientation":"landscape","virtual_display":false}).to_string());
    let ended = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let raw = session.recv_event().await.expect("event stream closed");
            let event: serde_json::Value = serde_json::from_str(&raw).unwrap();
            if event["event"] == "state" {
                let data = event["data"].as_str().unwrap();
                let state: serde_json::Value = serde_json::from_str(data).unwrap();
                if state["phase"] == "failed" {
                    break state;
                }
            }
        }
    })
    .await
    .expect("the controller that was taken over never heard of it");
    assert_eq!(ended["reason"], "另一个已配对设备已接管控制权");
    assert_eq!(ended["network"], false);
    session.disconnect();
    let mut session = taker;
    tokio::time::timeout(Duration::from_secs(10), async {
        while host.lock().unwrap().active_controller_id.as_deref() != second["deviceId"].as_str() {
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .expect("the other device must have the Mac");

    openuu_hostd::runtime::settle_before_exit(host).await;
    assert!(host.lock().unwrap().active_controller_id.is_none());
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let raw = session.recv_event().await.expect("event stream closed");
            let event: serde_json::Value = serde_json::from_str(&raw).unwrap();
            if event["event"] == "state" && event["data"].as_str().unwrap().contains("failed") {
                break;
            }
        }
    })
    .await
    .expect("the controlling device must learn about the exit at once");
    session.disconnect();
    for (_, _, _, relay, local) in macs {
        relay.abort();
        local.abort();
        let _ = relay.await;
        let _ = local.await;
    }
    server.abort();
    std::fs::remove_dir_all(base).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_automatic_reconnect_says_why_and_is_not_tried_again() {
    use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
    use axum::routing::{any, get};

    let dir = std::env::temp_dir().join(format!("ou-resume-{}", rand::random::<u64>()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/ws", listener.local_addr().unwrap());
    let (heard_tx, mut heard) = tokio::sync::mpsc::unbounded_channel();
    // The host ID in the hello names the code to refuse it with. An older host knows no `resume`
    // and challenges it like any other.
    let refuse = move |mut socket: WebSocket| async move {
        let Some(Ok(Message::Text(text))) = socket.recv().await else {
            return;
        };
        let hello: serde_json::Value = serde_json::from_str(&text).unwrap();
        let answer = if hello["host_id"] == "old_host" {
            serde_json::json!({"type":"connect_challenge", "host_id":hello["host_id"],
                "device_id":hello["device_id"], "nonce_b64":"", "host_pubkey_b64":"", "host_sig_b64":""})
        } else {
            serde_json::json!({"type":"error", "code":hello["host_id"], "message":"",
                "host_id":hello["host_id"], "device_id":hello["device_id"]})
        };
        heard_tx.send(hello).unwrap();
        let _ = socket.send(Message::Text(answer.to_string().into())).await;
        while socket.recv().await.is_some() {}
    };
    let app = axum::Router::new()
        .route(
            "/v1/ice-config",
            get(|| async { axum::Json(serde_json::json!({"stun":[],"turn":[]})) }),
        )
        .route(
            "/ws",
            any(|upgrade: WebSocketUpgrade| async move { upgrade.on_upgrade(refuse) }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    for (code, reason) in [
        ("session_taken_over", "另一个已配对设备已接管控制权"),
        ("sharing_stopped", "对方停止了屏幕共享"),
        ("old_host", "被控端版本较旧，请手动重新连接"),
    ] {
        let mut session = OpenuuSession::new(code.into());
        session
            .configure(
                serde_json::json!({
                    "signal_url": url,
                    "host_pubkey_b64": STANDARD.encode([1; 32]),
                    "device_id": "mac-ctrl-1",
                    "data_dir": dir.to_string_lossy(),
                    "resume": true,
                })
                .to_string(),
            )
            .unwrap();
        session.connect(
            serde_json::json!({"width":1280,"height":720,"scale":1.0,"orientation":"landscape","virtual_display":false})
                .to_string(),
        );
        let failed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let raw = session.recv_event().await.expect("event stream closed");
                let event: serde_json::Value = serde_json::from_str(&raw).unwrap();
                let Some(data) = event["data"].as_str() else {
                    continue;
                };
                let state: serde_json::Value = serde_json::from_str(data).unwrap();
                if state["phase"] == "failed" {
                    break state;
                }
            }
        })
        .await
        .expect("the refusal never ended the session");
        assert_eq!(heard.try_recv().unwrap()["resume"], true);
        assert_eq!(failed["reason"], reason);
        assert_eq!(failed["network"], false);
        session.disconnect();
    }
    server.abort();
    std::fs::remove_dir_all(dir).unwrap();
}

async fn wait_for_app_event(session: &OpenuuSession, message_type: &str) -> serde_json::Value {
    tokio::time::timeout(std::time::Duration::from_secs(8), async {
        loop {
            let raw = session
                .recv_event()
                .await
                .expect("session event stream closed");
            let event: serde_json::Value = serde_json::from_str(&raw).unwrap();
            if event["event"] == "app_control" {
                let data: serde_json::Value =
                    serde_json::from_str(event["data"].as_str().unwrap()).unwrap();
                if data["type"] == message_type {
                    return data;
                }
            }
        }
    })
    .await
    .expect("application control response timed out")
}

fn chrono_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
