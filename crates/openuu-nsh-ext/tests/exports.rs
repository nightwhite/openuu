use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use openuu_core::auth::HostIdentity;
use openuu_core::input::DisplayRect;
use openuu_core::ledger::{LedgerStore, PlacedWindowRecord, SavedDisplayModeRecord};
use openuu_core::virtual_display::DisplayModePlan;
use openuu_hostd::{
    BridgePermissions, DaemonError, HostDaemon, HostDaemonConfig, SystemBridge, WindowSnapshot,
};
use openuu_nsh_ext::{HostControl, OpenuuAuth, OpenuuSession};
use openuu_server::{AppState, SignalConfig, build_router};
use tokio::sync::broadcast;

#[test]
fn declarations_include_openuu_exports_and_exclude_video_buffers() {
    let ts = nsh_core::element::declarations(&openuu_nsh_ext::registry(), &[]);
    assert!(ts.contains("export interface OpenuuAuthModule"), "{ts}");
    assert!(ts.contains("export interface OpenuuAccountModule"), "{ts}");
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
        ts.contains("setAudioEnabled(enabled: boolean): void;"),
        "{ts}"
    );
    assert!(ts.contains("configure(configJson: string): void;"), "{ts}");
    assert!(ts.contains("pairHost("), "{ts}");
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
fn auth_and_session_validation_enforce_wallet_and_text_limits() {
    let secret = OpenuuAuth::create_wallet_secret();
    assert!(secret.starts_with("rsdesk-rk1:"));
    let pubkey = OpenuuAuth::import_wallet_secret(secret).unwrap();
    assert!(!pubkey.is_empty());

    let session = OpenuuSession::new("mac-studio".into());
    assert!(session.send_text_commit("你好".into()).is_ok());
    let too_long = "字".repeat(171); // 513 bytes > 512
    assert!(session.send_text_commit(too_long).is_err());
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

struct LoopbackBridge;
impl SystemBridge for LoopbackBridge {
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
    fn inject_action(&self, _a: &openuu_core::input::InjectedAction) -> Result<(), DaemonError> {
        Ok(())
    }
    fn start_media(&self, _d: u32, _w: u32, _h: u32) -> Result<(), DaemonError> {
        Ok(())
    }
    fn reconfigure_media(&self, _d: u32, _w: u32, _h: u32) -> Result<(), DaemonError> {
        Ok(())
    }
    fn stop_media(&self) -> Result<(), DaemonError> {
        Ok(())
    }
    fn request_keyframe(&self) -> Result<(), DaemonError> {
        Ok(())
    }
    fn set_clipboard(&self, _t: &str) -> Result<(), DaemonError> {
        Ok(())
    }
    fn release_stuck_inputs_on_recovery(&self) -> Result<(), DaemonError> {
        Ok(())
    }
}

#[tokio::test]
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
    let daemon = Arc::new(Mutex::new(HostDaemon::new(
        store,
        host_id_key,
        Arc::new(LoopbackBridge),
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

    let (media_tx, _) = broadcast::channel(16);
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

    let mut session = OpenuuSession::new("mac-local".into());
    session
        .configure(
            serde_json::json!({
                "signal_url": ws_url,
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

    session.disconnect();
    loop_task.abort();
    signal_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

fn chrono_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
