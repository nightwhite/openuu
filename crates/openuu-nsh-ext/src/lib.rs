pub mod account_client;
mod awake;
mod client;
mod clipboard;
mod host_ipc;
mod ice_cache;
mod input_writer;
pub mod jbuf;
#[cfg(target_os = "macos")]
pub mod mac_ffi;
mod offer;
/// Platform-independent owner-verification policy (fail-closed rules).
pub mod owner_consent;
pub mod service;
mod ssh;
mod timeline;
pub mod video_receiver;
#[cfg(target_os = "macos")]
mod video_view;
pub mod view_input;
mod warm_socket;
#[cfg(windows)]
pub mod windows_ffi;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use nsh_core::prelude::*;
use openuu_core::auth::{MasterIdentity, PairingToken, PinnedHost};
use openuu_core::protocol::{
    ControlMessage, DevicePlatform, KeyAction, MouseButtonKind, PointerMessage, ViewportSpec,
    text_commit_chunks,
};
use openuu_core::virtual_display::compute_mode_plan;
use serde_json::json;
use tokio::sync::{mpsc, watch};

use crate::client::{ClientConnectConfig, ControllerSender, LiveSessionHandle, OutboundPacket};

/// Routes the input events of a native video view to the session's outbound
/// channel.
///
/// The remote-application window captures its own pointer and keyboard
/// activity; without this sink the events would stop at the native view.
fn register_view_input_sink(stream_id: &str, outbound: ControllerSender) {
    crate::view_input::set_input_sink(
        stream_id,
        Arc::new(move |event| {
            let packet = match event {
                crate::view_input::ViewInputEvent::PointerMove { x, y } => {
                    OutboundPacket::Pointer(PointerMessage::MouseMove {
                        x: x.clamp(0.0, 1.0),
                        y: y.clamp(0.0, 1.0),
                    })
                }
                crate::view_input::ViewInputEvent::Wheel { dx, dy, precise } => {
                    OutboundPacket::Pointer(PointerMessage::Wheel {
                        dx,
                        dy,
                        precise,
                        across: None,
                    })
                }
                crate::view_input::ViewInputEvent::Button {
                    x,
                    y,
                    button,
                    down,
                    clicks,
                } => {
                    let kind = match button.as_str() {
                        "right" => MouseButtonKind::Right,
                        "middle" => MouseButtonKind::Middle,
                        _ => MouseButtonKind::Left,
                    };
                    OutboundPacket::Control(ControlMessage::MouseButton {
                        x: x.clamp(0.0, 1.0),
                        y: y.clamp(0.0, 1.0),
                        button: kind,
                        action: if down { KeyAction::Down } else { KeyAction::Up },
                        clicks,
                    })
                }
                crate::view_input::ViewInputEvent::Key {
                    key_code,
                    modifiers,
                    down,
                    text,
                } => OutboundPacket::Control(ControlMessage::KeyEvent {
                    key_code,
                    modifiers,
                    action: if down { KeyAction::Down } else { KeyAction::Up },
                    text,
                }),
                crate::view_input::ViewInputEvent::Text { text } => {
                    for piece in text_commit_chunks(&text) {
                        let text = piece.to_owned();
                        let _ = outbound
                            .send(OutboundPacket::Control(ControlMessage::TextCommit { text }));
                    }
                    return;
                }
            };
            let _ = outbound.send(packet);
        }),
    );
}

/// Authentication and password-wallet identity helpers for openuu.
#[module]
pub struct OpenuuAuth;

#[module]
impl OpenuuAuth {
    /// Read public service and device state without returning the server key.
    pub async fn service_settings() -> Result<String, String> {
        service::run(async { service::summary(&host_ipc::default_data_dir()) }).await
    }

    /// Check a saved Mac's signaling status without disclosing ICE credentials.
    pub async fn paired_host_status(host_id: String) -> Result<String, String> {
        service::run(async move {
            service::paired_host_status(&host_ipc::default_data_dir(), &host_id).await
        })
        .await
    }

    /// Validate a private service before changing the saved settings.
    pub async fn configure_service(
        server_url: String,
        service_key: String,
    ) -> Result<String, String> {
        service::run(async move {
            service::configure(&host_ipc::default_data_dir(), &server_url, &service_key).await
        })
        .await
    }

    /// Request the chosen permission and open its settings. Success only means the pane opened.
    pub fn open_privacy_pane(screen_capture: bool) -> bool {
        #[cfg(target_os = "macos")]
        {
            // SAFETY: the native action takes only a boolean and uses fixed system URLs.
            unsafe { mac_ffi::openuu_mac_open_privacy_pane(screen_capture) }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = screen_capture;
            false
        }
    }

    /// Select this running Mac app in Finder for manual addition in Privacy & Security.
    pub fn reveal_host_app() -> bool {
        #[cfg(target_os = "macos")]
        {
            // SAFETY: no input paths or pointers cross the bridge.
            unsafe { mac_ffi::openuu_mac_reveal_host_app() }
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    /// Ask the owner to authenticate before showing the key in a native dialog.
    pub async fn show_service_key() -> Result<bool, String> {
        #[cfg(target_os = "macos")]
        {
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let shown =
                    openuu_core::service::ServiceSettings::load(&host_ipc::default_data_dir())
                        .ok()
                        .flatten()
                        .and_then(|profile| std::ffi::CString::new(profile.service_key).ok())
                        .is_some_and(|key| {
                            // SAFETY: the native dialog copies the live NUL-terminated string.
                            unsafe { mac_ffi::openuu_mac_show_service_key(key.as_ptr()) }
                        });
                let _ = tx.send(shown);
            });
            rx.await.map_err(|_| "无法显示服务密钥".to_string())
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(false)
        }
    }

    /// Resolve a single-use code and remember the authorized host and controller.
    pub async fn pair_by_code(code: String) -> Result<String, String> {
        service::run(
            async move { service::pair_by_code(&host_ipc::default_data_dir(), &code).await },
        )
        .await
    }

    /// Change this Mac's availability on a private service.
    pub async fn set_service_sharing(enabled: bool) -> Result<String, String> {
        service::run(
            async move { service::set_sharing(&host_ipc::default_data_dir(), enabled).await },
        )
        .await
    }

    /// Replace the current authorization code.
    pub async fn new_pairing_code() -> Result<String, String> {
        service::run(async { service::new_code(&host_ipc::default_data_dir()) }).await
    }

    /// Generates a new high-entropy recovery secret suitable for saving in a password wallet.
    pub fn create_wallet_secret() -> String {
        MasterIdentity::generate().to_wallet_secret()
    }

    /// Validates a recovery secret from a password wallet and returns the public identity key.
    pub fn import_wallet_secret(secret: String) -> Result<String, String> {
        let master = MasterIdentity::from_wallet_secret(&secret).map_err(|e| e.to_string())?;
        Ok(STANDARD.encode(master.public_key_bytes()))
    }

    /// Parses a pairing QR code URI (`openuu://pair?...` or the pre-rename
    /// `rsdesk://pair?...`) into JSON pairing details.
    pub fn parse_pairing_qr(uri: String) -> Result<String, String> {
        let token = PairingToken::parse_qr_uri(&uri).map_err(|e| e.to_string())?;
        let pinned = PinnedHost::from_pubkey(token.host_pubkey);
        Ok(json!({
            "host_id": token.host_id,
            "host_name": token.host_name,
            "signal_url": token.signal_url,
            "code_6digit": token.code_6digit,
            "host_pubkey_b64": STANDARD.encode(token.host_pubkey),
            "fingerprint": pinned.fingerprint,
            "expires_at_unix": token.expires_at_unix,
        })
        .to_string())
    }

    /// Loads or creates the persistent Ed25519 controller identity key and returns its base64 public key.
    pub fn ensure_controller_pubkey(data_dir: String) -> Result<String, String> {
        let dir = if data_dir.trim().is_empty() {
            host_ipc::default_data_dir()
        } else {
            PathBuf::from(data_dir)
        };
        let id = client::load_or_create_controller_identity(&dir)?;
        Ok(STANDARD.encode(id.public_key_bytes()))
    }

    /// Queries online Mac hosts registered on the signaling server.
    pub async fn list_online_hosts(signal_url: String) -> Result<String, String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let res = client::block_on_future(client::list_online_hosts(&signal_url));
            let _ = tx.send(res);
        });
        rx.await
            .map_err(|_| "host list task cancelled".to_string())?
    }

    /// Submits a 6-digit pairing request to the target Mac over the signaling relay.
    pub async fn pair_host(
        signal_url: String,
        host_id: String,
        device_id: String,
        device_name: String,
        device_pubkey_b64: String,
        code_6digit: String,
    ) -> Result<String, String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let res = client::block_on_future(client::pair_host(
                &signal_url,
                &host_id,
                &device_id,
                &device_name,
                &device_pubkey_b64,
                &code_6digit,
            ));
            let _ = tx.send(res);
        });
        rx.await.map_err(|_| "pairing task cancelled".to_string())?
    }
}

/// Launch information for a dedicated remote-application bundle.
#[module]
pub struct RemoteApplication;

#[module]
impl RemoteApplication {
    /// Whether this desktop can create resident remote-application bundles.
    pub fn supported() -> bool {
        cfg!(target_os = "macos")
    }

    /// Returns the bundle's remote target as JSON, or null for the main app.
    pub fn current_target() -> Result<Option<String>, String> {
        #[cfg(target_os = "macos")]
        {
            mac_ffi::remote_app_target()
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(None)
        }
    }

    /// Opens a resident macOS app bundle for one remote application.
    pub async fn open(host_id: String, app_id: String, app_name: String) -> Result<bool, String> {
        #[cfg(target_os = "macos")]
        {
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let _ = tx.send(mac_ffi::open_remote_app(&host_id, &app_id, &app_name));
            });
            rx.await
                .map_err(|_| "远程应用启动任务已取消".to_string())??;
            Ok(true)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (host_id, app_id, app_name);
            Err("独立远程应用仅支持 macOS".into())
        }
    }
}

/// HiDPI virtual display mode planning helpers.
#[module]
pub struct VirtualScreenPresets;

#[module]
impl VirtualScreenPresets {
    /// Computes the adaptive 2x HiDPI virtual display plan for a client viewport.
    pub fn compute_plan_json(viewport_json: String, platform: String) -> Result<String, String> {
        let vp: ViewportSpec = serde_json::from_str(&viewport_json).map_err(|e| e.to_string())?;
        let plat = match platform.as_str() {
            "ios" => DevicePlatform::Ios,
            "ipad_os" | "ipados" => DevicePlatform::IpadOs,
            "android" => DevicePlatform::Android,
            "mac_os" | "macos" => DevicePlatform::MacOs,
            "windows" => DevicePlatform::Windows,
            other => return Err(format!("unsupported platform: {other}")),
        };
        let plan = compute_mode_plan(&vp, plat, None).map_err(|e| e.to_string())?;
        serde_json::to_string(&plan).map_err(|e| e.to_string())
    }
}

/// Controls the detached macOS host daemon over its local UNIX socket.
#[module]
pub struct HostControl;

#[module]
impl HostControl {
    /// Fetches current host daemon status and permissions JSON.
    pub async fn status() -> Result<String, String> {
        host_ipc::call_hostd(json!({ "op": "status" }))
    }

    /// Starts a 5-minute 6-digit and QR pairing window on the local Mac host.
    pub async fn start_pairing() -> Result<String, String> {
        host_ipc::call_hostd(json!({ "op": "start_pairing" }))
    }

    /// Lists paired devices authorized to control this Mac.
    pub async fn list_trusted_devices() -> Result<String, String> {
        service::trusted_devices(&host_ipc::default_data_dir())
    }

    /// Revokes access for a previously paired device by ID.
    pub async fn revoke_device(device_id: String) -> Result<bool, String> {
        service::revoke_device(&host_ipc::default_data_dir(), &device_id)
    }

    /// Installs and starts the detached macOS host daemon LaunchAgent.
    pub async fn install_and_start_hostd() -> Result<bool, String> {
        #[cfg(target_os = "macos")]
        {
            mac_ffi::install_launch_agent()?;
            Ok(true)
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err("LaunchAgent is only supported on macOS".into())
        }
    }

    /// Lets every paired Mac reach the SSH server here, after this Mac's owner has shown who
    /// they are.
    pub async fn set_ssh_allowed(enabled: bool) -> Result<bool, String> {
        let reason = "允许已配对的 Mac 用 SSH 连接这台 Mac";
        if enabled && !Self::authorize_owner(reason.into()).await? {
            return Err("没有通过本机身份验证".into());
        }
        service::run(async move {
            ssh::set_allowed(&host_ipc::default_data_dir(), enabled).map(|()| true)
        })
        .await
    }

    /// A way to the SSH server of a paired Mac, and the command that uses it.
    pub async fn ssh_to(host_id: String) -> Result<String, String> {
        // Starting the background service can take seconds, which the screen must not wait out.
        service::run(async move { ssh::forward(&host_ipc::default_data_dir(), &host_id, None) })
            .await
    }

    /// The same with the login name on that Mac in the command, if it is one macOS gives an account.
    pub async fn ssh_to_as(host_id: String, user: String) -> Result<String, String> {
        service::run(
            async move { ssh::forward(&host_ipc::default_data_dir(), &host_id, Some(&user)) },
        )
        .await
    }

    /// The same for a Mac that was removed here, after this Mac's owner has shown who they are.
    /// It still may not control this one.
    pub async fn allow_ssh_to(host_id: String) -> Result<String, String> {
        let reason = "允许再次连接这台 Mac";
        if !Self::authorize_owner(reason.into()).await? {
            return Err("没有通过本机身份验证".into());
        }
        service::run(async move {
            let dir = host_ipc::default_data_dir();
            ssh::allow_again(&dir, &host_id)?;
            ssh::forward(&dir, &host_id, None)
        })
        .await
    }

    /// Keeps the login password of a paired Mac in this Mac's Keychain, in place of the one before.
    /// Keeping one asks the owner first; an empty one only forgets the one kept.
    pub async fn save_unlock_secret(host_id: String, secret: String) -> Result<bool, String> {
        #[cfg(target_os = "macos")]
        {
            let reason = "保存这台 Mac 的登录密码，用于自动解锁";
            if !secret.is_empty() && !Self::authorize_owner(reason.into()).await? {
                return Err("没有通过本机身份验证".into());
            }
            // macOS may ask the person first, which the screen must not wait out.
            service::run(async move { mac_ffi::keychain_set(&host_id, &secret).map(|()| true) })
                .await
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (host_id, secret);
            Err("仅 Mac 支持".into())
        }
    }

    /// Whether a login password is kept for a paired Mac. The password itself is not given out.
    pub async fn unlock_secret_saved(host_id: String) -> Result<bool, String> {
        #[cfg(target_os = "macos")]
        {
            service::run(async move { Ok(mac_ffi::keychain_has(&host_id)) }).await
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = host_id;
            Err("仅 Mac 支持".into())
        }
    }

    /// Forgets the login password kept for a paired Mac.
    pub async fn clear_unlock_secret(host_id: String) -> Result<bool, String> {
        #[cfg(target_os = "macos")]
        {
            service::run(async move { mac_ffi::keychain_delete(&host_id).map(|()| true) }).await
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = host_id;
            Err("仅 Mac 支持".into())
        }
    }

    /// Opens the page of System Settings that holds "Remote Login".
    pub async fn open_sharing_settings() -> Result<bool, String> {
        #[cfg(target_os = "macos")]
        {
            std::process::Command::new("/usr/bin/open")
                .arg("x-apple.systempreferences:com.apple.Sharing-Settings.extension")
                .status()
                .map(|status| status.success())
                .map_err(|e| e.to_string())
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err("仅 Mac 支持".into())
        }
    }

    /// Stops and unregisters the detached macOS host daemon LaunchAgent.
    pub async fn stop_hostd() -> Result<bool, String> {
        #[cfg(target_os = "macos")]
        {
            mac_ffi::stop_launch_agent()?;
            Ok(true)
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err("LaunchAgent is only supported on macOS".into())
        }
    }

    /// Prompts the platform's owner authentication (macOS Touch ID, Windows
    /// Hello) for sensitive host actions.
    pub async fn authorize_owner(reason: String) -> Result<bool, String> {
        #[cfg(target_os = "macos")]
        {
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let ok = mac_ffi::authorize_owner(&reason);
                let _ = tx.send(ok);
            });
            rx.await.map_err(|_| "biometrics cancelled".to_string())
        }
        #[cfg(target_os = "windows")]
        {
            crate::windows_ffi::authorize_owner(reason, crate::windows_ffi::main_window_handle())
                .await?;
            Ok(true)
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = reason;
            Err("owner authentication is only available on macOS and Windows".into())
        }
    }
}

/// An active remote control session handle; media frames render directly in native views.
#[class]
pub struct OpenuuSession {
    host_id: String,
    stream_id: String,
    config: Option<ClientConnectConfig>,
    state_json: Arc<Mutex<String>>,
    outbound_queue: Arc<Mutex<Vec<String>>>,
    live: Option<LiveSessionHandle>,
    /// Kept across connections, and followed by the one that is open.
    clipboard_switch: watch::Sender<bool>,
    event_tx: mpsc::UnboundedSender<String>,
    event_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<String>>>,
    listeners: Vec<Callback<String>>,
}

impl OpenuuSession {
    fn emit_state(&self, json: String) {
        *self.state_json.lock().unwrap() = json.clone();
        for cb in &self.listeners {
            let _ = cb.call(json.clone());
        }
    }

    fn enqueue_control(&self, msg: &ControlMessage) {
        if let Some(live) = &self.live {
            let _ = live.outbound_tx.send(OutboundPacket::Control(msg.clone()));
        } else if let Ok(json) = serde_json::to_string(msg) {
            self.outbound_queue.lock().unwrap().push(json);
        }
    }

    fn enqueue_pointer(&self, msg: &PointerMessage) {
        if let Some(live) = &self.live {
            let _ = live.outbound_tx.send(OutboundPacket::Pointer(msg.clone()));
        } else if let Ok(json) = serde_json::to_string(msg) {
            self.outbound_queue.lock().unwrap().push(json);
        }
    }

    pub async fn recv_event(&self) -> Option<String> {
        let mut guard = self.event_rx.lock().await;
        guard.recv().await
    }
}

#[class]
impl OpenuuSession {
    /// Creates a new remote control session handle targeting `host_id`.
    pub fn new(host_id: String) -> Self {
        let stream_id = format!("stream-{}", uuid::Uuid::new_v4());
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        Self {
            host_id,
            stream_id,
            config: None,
            state_json: Arc::new(Mutex::new(
                r#"{"phase":"idle","path":"direct","rttMs":0,"fps":0,"bitrateKbps":0}"#.into(),
            )),
            outbound_queue: Arc::new(Mutex::new(Vec::new())),
            live: None,
            clipboard_switch: watch::channel(true).0,
            event_tx,
            event_rx: Arc::new(tokio::sync::Mutex::new(event_rx)),
            listeners: Vec::new(),
        }
    }

    /// Native video stream identifier bound to `<OpenuuVideo streamId={...} />`.
    #[getter]
    pub fn stream_id(&self) -> String {
        self.stream_id.clone()
    }

    /// Latest JSON state string for the session.
    #[getter]
    pub fn state_json(&self) -> String {
        self.state_json.lock().unwrap().clone()
    }

    /// Target host identifier.
    #[getter]
    pub fn host_id(&self) -> String {
        self.host_id.clone()
    }

    /// Configures signaling URL, pinned host public key, and device ID before `connect`.
    pub fn configure(&mut self, config_json: String) -> Result<(), String> {
        let parsed: ClientConnectConfig =
            serde_json::from_str(&config_json).map_err(|e| e.to_string())?;
        self.config = Some(parsed);
        Ok(())
    }

    /// Begins P2P-first WebRTC connection with the specified client viewport JSON.
    pub fn connect(&mut self, viewport_json: String) {
        let vp = serde_json::from_str::<ViewportSpec>(&viewport_json).ok();
        if self.live.is_some() {
            // Changing the display is an ordered viewport update on the authenticated
            // control channel, not another connection competing for the same device.
            if let (Some(config), Some(viewport)) = (&self.config, vp) {
                self.enqueue_control(&ControlMessage::Handshake {
                    device_id: config.device_id.clone(),
                    platform: account_client::current_platform(),
                    viewport,
                });
            }
            return;
        }
        if let (Some(cfg), Some(viewport)) = (self.config.clone(), vp.clone()) {
            let handle = client::spawn_controller_session(
                self.host_id.clone(),
                self.stream_id.clone(),
                cfg,
                viewport,
                self.event_tx.clone(),
                Arc::clone(&self.state_json),
                self.clipboard_switch.subscribe(),
            );
            register_view_input_sink(&self.stream_id, handle.outbound_tx.clone());
            self.live = Some(handle);
        } else if let Some(viewport) = vp {
            self.enqueue_control(&ControlMessage::Handshake {
                device_id: self.host_id.clone(),
                platform: account_client::current_platform(),
                viewport,
            });
        }
        self.emit_state(
            r#"{"phase":"probing_direct","path":"direct","rttMs":0,"fps":0,"bitrateKbps":0}"#
                .into(),
        );
    }

    /// Disconnects the remote session cleanly and triggers virtual display restoration.
    pub fn disconnect(&mut self) {
        if let Some(live) = self.live.take() {
            live.stop_notify.notify_one();
        }
        // The UI can be waiting on nextEvent even before certificate verification finishes.
        let _ = self.event_tx.send(r#"{"event":"closed"}"#.into());
        crate::view_input::clear_input_sink(&self.stream_id);
        #[cfg(target_os = "macos")]
        unsafe {
            mac_ffi::openuu_mac_shortcut_configure(false);
        }
        self.outbound_queue.lock().unwrap().clear();
        self.emit_state(
            r#"{"phase":"ended","path":"direct","rttMs":0,"fps":0,"bitrateKbps":0}"#.into(),
        );
    }

    /// Awaits the next asynchronous state, window list, lock, or clipboard event JSON.
    pub async fn next_event(this: Instance<Self>) -> Result<String, String> {
        if this.is_disposed() {
            return Err("session disposed".to_string());
        }
        let rx = this.with(|s| s.event_rx.clone());
        let mut guard = rx.lock().await;
        guard
            .recv()
            .await
            .ok_or_else(|| "session event stream closed".to_string())
    }

    /// Sends normalized pointer coordinates on the unreliable pointer channel.
    pub fn send_pointer_move(&self, x: f64, y: f64) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        self.enqueue_pointer(&PointerMessage::MouseMove {
            x: x.clamp(0.0, 1.0),
            y: y.clamp(0.0, 1.0),
        });
    }

    /// Sends scroll wheel deltas on the unreliable pointer channel.
    pub fn send_wheel(&self, dx: f64, dy: f64, precise: bool) {
        if !dx.is_finite() || !dy.is_finite() {
            return;
        }
        self.enqueue_pointer(&PointerMessage::Wheel {
            dx,
            dy,
            precise,
            across: None,
        });
    }

    /// Sends a mouse button press or release on the reliable control channel.
    pub fn send_mouse_button(&self, x: f64, y: f64, button: String, down: bool) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        let kind = match button.as_str() {
            "right" => MouseButtonKind::Right,
            "middle" => MouseButtonKind::Middle,
            _ => MouseButtonKind::Left,
        };
        self.enqueue_control(&ControlMessage::MouseButton {
            x: x.clamp(0.0, 1.0),
            y: y.clamp(0.0, 1.0),
            button: kind,
            action: if down { KeyAction::Down } else { KeyAction::Up },
            clicks: None,
        });
    }

    /// Sends a macOS virtual key code event on the reliable control channel.
    pub fn send_key(&self, key_code: u32, modifiers: u32, down: bool) {
        self.enqueue_control(&ControlMessage::KeyEvent {
            key_code: key_code as u16,
            modifiers: modifiers as u64,
            action: if down { KeyAction::Down } else { KeyAction::Up },
            text: None,
        });
    }

    /// Commits composed UTF-8 text (such as Chinese IME input), in as many messages as it takes.
    pub fn send_text_commit(&self, text: String) -> Result<(), String> {
        for piece in text_commit_chunks(&text) {
            let text = piece.to_owned();
            self.enqueue_control(&ControlMessage::TextCommit { text });
        }
        Ok(())
    }

    /// Types the login password kept for this session's Mac on its lock screen, and waits for that Mac to
    /// say so. The password goes from the Keychain straight to that Mac and is never given to the screen.
    /// False when the Keychain gave none; an error when no lock screen took it.
    pub async fn type_unlock_secret(this: Instance<Self>) -> Result<bool, String> {
        #[cfg(target_os = "macos")]
        {
            if this.is_disposed() {
                return Err("session disposed".into());
            }
            let live =
                this.with(|s| Some((s.host_id.clone(), s.live.as_ref()?.outbound_tx.clone())));
            let (host_id, outbound) = live.ok_or("会话还没有连上")?;
            // macOS may ask the person first, which the screen must not wait out.
            let secret = service::run(async move { Ok(mac_ffi::keychain_get(&host_id)) }).await?;
            let Some(secret) = secret else {
                return Ok(false);
            };
            if !outbound.unlock(secret).await {
                return Err("那台 Mac 的锁屏现在收不了密码".into());
            }
            Ok(true)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = this;
            Err("仅 Mac 支持".into())
        }
    }

    /// Sends clipboard UTF-8 text to the remote Mac.
    pub fn send_clipboard(&self, text: String) {
        self.enqueue_control(&ControlMessage::ClipboardText { text });
    }

    /// Syncs what is copied on either computer with the other, or leaves both alone.
    pub fn set_clipboard_sync(&self, enabled: bool) {
        self.clipboard_switch.send_replace(enabled);
    }

    /// Toggles remote audio playback on the host peer.
    pub fn set_audio_enabled(&self, enabled: bool) {
        self.enqueue_control(&ControlMessage::AudioControl { enabled });
    }

    /// Enables or disables macOS system shortcut passthrough on the active viewer window.
    pub fn set_shortcut_passthrough(&self, enabled: bool) {
        #[cfg(target_os = "macos")]
        unsafe {
            mac_ffi::openuu_mac_shortcut_configure(enabled);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = enabled;
    }

    /// Sends an application catalog, launch or window-list request, the picture mode, or the privacy screen, to the host.
    pub fn send_app_control(&self, payload_json: String) -> Result<(), String> {
        let message = ControlMessage::decode_checked(payload_json.as_bytes())
            .map_err(|err| err.to_string())?;
        if !matches!(
            &message,
            ControlMessage::RequestApps { .. }
                | ControlMessage::LaunchApp { .. }
                | ControlMessage::RequestWindows
                | ControlMessage::VideoMode { .. }
                | ControlMessage::PrivacyScreen { .. }
        ) {
            return Err("unsupported application control request".into());
        }
        self.live
            .as_ref()
            .ok_or("session is not connected")?
            .outbound_tx
            .send(OutboundPacket::Control(message))
            .map_err(str::to_owned)
    }

    /// Moves and fills the chosen macOS window on the virtual display.
    pub fn switch_window(&self, window_id: u32, font_delta: i32) {
        self.enqueue_control(&ControlMessage::SwitchWindow {
            window_id,
            font_delta: font_delta.clamp(-6, 6) as i8,
        });
    }

    /// Restores windows to the physical Mac display and retires the virtual display.
    pub fn restore_physical_display(&self) {
        self.enqueue_control(&ControlMessage::RestorePhysicalDisplay { display_id: None });
    }

    /// Subscribes to synchronous session state JSON updates.
    pub fn on_state(&mut self, listener: Callback<String>) {
        self.listeners.push(listener);
    }
}

/// Account, Passkey vault, QR enrollment, and multi-device management operations.
#[module]
pub struct OpenuuAccount;

#[module]
impl OpenuuAccount {
    /// Loads cached local account metadata, device ID, server URL, and cached grouped device snapshot JSON.
    pub fn load_local_state() -> Result<String, String> {
        let dir = host_ipc::default_data_dir();
        // The window reads this at every start, with or without an account.
        #[cfg(target_os = "macos")]
        service::update_host(&dir);
        account_client::AccountClient::new(dir).load_local_state()
    }

    /// Probes the signaling server's `/v2/server-info` endpoint for protocol version and Passkey configuration.
    pub async fn probe_server_info(signal_url: String) -> Result<String, String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let acct = account_client::AccountClient::new(host_ipc::default_data_dir());
            let _ = tx.send(client::block_on_future(acct.probe_server_info(&signal_url)));
        });
        rx.await.map_err(|_| "server probe cancelled".to_string())?
    }

    /// Creates a new zero-trust account with a recovery key (or generates one if empty) and enrolls this device.
    pub async fn register_with_recovery_key(
        signal_url: String,
        device_name: String,
        recovery_secret_opt: String,
    ) -> Result<String, String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let acct = account_client::AccountClient::new(host_ipc::default_data_dir());
            let _ = tx.send(client::block_on_future(acct.register_with_recovery_key(
                &signal_url,
                &device_name,
                &recovery_secret_opt,
            )));
        });
        rx.await
            .map_err(|_| "register task cancelled".to_string())?
    }

    /// Signs into an existing zero-trust account using its recovery key and enrolls this device.
    pub async fn login_with_recovery_key(
        signal_url: String,
        device_name: String,
        recovery_secret: String,
    ) -> Result<String, String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let acct = account_client::AccountClient::new(host_ipc::default_data_dir());
            let _ = tx.send(client::block_on_future(acct.login_with_recovery_key(
                &signal_url,
                &device_name,
                &recovery_secret,
            )));
        });
        rx.await.map_err(|_| "login task cancelled".to_string())?
    }

    /// Completes native Passkey registration, optionally wrapping the master vault with PRF output.
    pub async fn complete_passkey_register(params_json: String) -> Result<String, String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let acct = account_client::AccountClient::new(host_ipc::default_data_dir());
            let _ = tx.send(client::block_on_future(
                acct.complete_passkey_register(&params_json),
            ));
        });
        rx.await
            .map_err(|_| "passkey register task cancelled".to_string())?
    }

    /// Completes native Passkey login, unwrapping the master vault via PRF when available.
    pub async fn complete_passkey_login(params_json: String) -> Result<String, String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let acct = account_client::AccountClient::new(host_ipc::default_data_dir());
            let _ = tx.send(client::block_on_future(
                acct.complete_passkey_login(&params_json),
            ));
        });
        rx.await
            .map_err(|_| "passkey login task cancelled".to_string())?
    }

    /// Unwraps an encrypted master vault ciphertext locally using Passkey PRF output bytes.
    pub fn unlock_vault_with_prf(
        cred_id_b64: String,
        prf_output_b64: String,
        vault_json: String,
    ) -> Result<String, String> {
        let acct = account_client::AccountClient::new(host_ipc::default_data_dir());
        acct.unlock_vault_with_prf(&cred_id_b64, &prf_output_b64, &vault_json)
    }

    /// Creates a short-lived single-use end-to-end encrypted QR enrollment session for adding a new device.
    pub async fn create_qr_enrollment_session() -> Result<String, String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let acct = account_client::AccountClient::new(host_ipc::default_data_dir());
            let _ = tx.send(client::block_on_future(acct.create_qr_enrollment_session()));
        });
        rx.await
            .map_err(|_| "qr enroll session cancelled".to_string())?
    }

    /// Joins an existing account by decrypting an end-to-end encrypted QR enrollment URI.
    pub async fn join_via_qr_enrollment(
        qr_uri: String,
        device_name: String,
    ) -> Result<String, String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let acct = account_client::AccountClient::new(host_ipc::default_data_dir());
            let _ = tx.send(client::block_on_future(
                acct.join_via_qr_enrollment(&qr_uri, &device_name),
            ));
        });
        rx.await.map_err(|_| "qr join cancelled".to_string())?
    }

    /// Enables or pauses remote control sharing on this Mac, upgrading its DeviceCertificate and binding `openuu-hostd`.
    pub async fn enable_local_mac_sharing(enabled: bool) -> Result<String, String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let acct = account_client::AccountClient::new(host_ipc::default_data_dir());
            let _ = tx.send(client::block_on_future(
                acct.enable_local_mac_sharing(enabled),
            ));
        });
        rx.await
            .map_err(|_| "sharing toggle cancelled".to_string())?
    }

    /// Renames a device in the account directory (1-40 characters) and broadcasts the update live.
    pub async fn rename_device(device_id: String, new_name: String) -> Result<String, String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let acct = account_client::AccountClient::new(host_ipc::default_data_dir());
            let _ = tx.send(client::block_on_future(
                acct.rename_device(&device_id, &new_name),
            ));
        });
        rx.await.map_err(|_| "rename task cancelled".to_string())?
    }

    /// Permanently revokes a device under this account using signed monotonic revocation CAS.
    pub async fn revoke_device(device_id: String) -> Result<String, String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let acct = account_client::AccountClient::new(host_ipc::default_data_dir());
            let _ = tx.send(client::block_on_future(acct.revoke_device(&device_id)));
        });
        rx.await.map_err(|_| "revoke task cancelled".to_string())?
    }

    /// Lists Passkeys registered to the current account.
    pub async fn list_passkeys() -> Result<String, String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let acct = account_client::AccountClient::new(host_ipc::default_data_dir());
            let _ = tx.send(client::block_on_future(acct.list_passkeys()));
        });
        rx.await
            .map_err(|_| "list passkeys cancelled".to_string())?
    }

    /// Deletes a registered Passkey credential by ID from the current account.
    pub async fn delete_passkey(cred_id_b64: String) -> Result<bool, String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let acct = account_client::AccountClient::new(host_ipc::default_data_dir());
            let _ = tx.send(client::block_on_future(acct.delete_passkey(&cred_id_b64)));
        });
        rx.await
            .map_err(|_| "delete passkey cancelled".to_string())?
    }

    /// Signs out this device locally, unbinding `openuu-hostd` and wiping local account keys.
    pub fn sign_out_local_device() -> Result<bool, String> {
        let acct = account_client::AccountClient::new(host_ipc::default_data_dir());
        let ok = acct.sign_out_local_device()?;
        #[cfg(target_os = "macos")]
        mac_ffi::keychain_wipe_account();
        Ok(ok)
    }

    /// Queries native macOS Passkey & PRF capability against the server's Relying Party ID.
    pub fn passkey_capability(server_rp_id: String) -> Result<String, String> {
        #[cfg(target_os = "macos")]
        {
            mac_ffi::passkey_capability(&server_rp_id)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = server_rp_id;
            Ok(json!({
                "supported": false,
                "prfSupported": false,
                "domainMatched": false,
                "reason": "当前平台不支持桌面端通行密钥，请使用恢复密钥或扫码加入。"
            })
            .to_string())
        }
    }

    /// Starts native macOS Passkey registration with optional PRF evaluation.
    pub async fn passkey_register(req_json: String) -> Result<String, String> {
        #[cfg(target_os = "macos")]
        {
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let _ = tx.send(mac_ffi::passkey_register(&req_json));
            });
            rx.await
                .map_err(|_| "passkey register cancelled".to_string())?
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = req_json;
            Err("当前平台不支持桌面端通行密钥".into())
        }
    }

    /// Starts native macOS Passkey login assertion with optional PRF evaluation.
    pub async fn passkey_login(req_json: String) -> Result<String, String> {
        #[cfg(target_os = "macos")]
        {
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let _ = tx.send(mac_ffi::passkey_login(&req_json));
            });
            rx.await
                .map_err(|_| "passkey login cancelled".to_string())?
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = req_json;
            Err("当前平台不支持桌面端通行密钥".into())
        }
    }

    /// Exports the local account recovery secret after owner biometric authorization.
    pub fn export_recovery_secret() -> Result<String, String> {
        let acct = account_client::AccountClient::new(host_ipc::default_data_dir());
        acct.export_recovery_secret()
    }

    /// Verifies a target Mac's signed `DeviceCertificate` against the local account owner key and expected `device_id`, then extracts `host_pubkey_b64`.
    pub fn verify_host_cert_and_extract_pubkey(
        device_cert_json: String,
        expected_device_id: String,
    ) -> Result<String, String> {
        let acct = account_client::AccountClient::new(host_ipc::default_data_dir());
        acct.verify_host_cert_and_extract_pubkey(&device_cert_json, &expected_device_id)
    }
}

/// Live WebSocket session streaming account device directory snapshots, presence, renames, and revocations.
#[class]
pub struct AccountDirectorySession {
    stream: Option<account_client::AccountDirectoryStream>,
}

#[class]
impl AccountDirectorySession {
    /// Creates an idle account directory session handle.
    pub fn new() -> Self {
        Self { stream: None }
    }

    /// Connects to the account directory WebSocket stream for the locally signed-in device.
    pub fn connect(&mut self) -> Result<(), String> {
        if let Some(prev) = self.stream.take() {
            prev.disconnect();
        }
        let s =
            account_client::AccountDirectoryStream::spawn_on_runtime(host_ipc::default_data_dir())?;
        self.stream = Some(s);
        Ok(())
    }

    /// Disconnects the live account directory WebSocket stream.
    pub fn disconnect(&mut self) {
        if let Some(prev) = self.stream.take() {
            prev.disconnect();
        }
    }

    /// Awaits the next JSON directory event (`snapshot`, `presence`, `renamed`, `revocation`, `revoked_self`, or `connection_state`).
    pub async fn next_event(this: Instance<Self>) -> Result<String, String> {
        if this.is_disposed() {
            return Err("directory session disposed".to_string());
        }
        let rx_opt = this.with(|s| s.stream.as_ref().map(|st| st.receiver()));
        let Some(rx) = rx_opt else {
            return Err("directory session not connected".to_string());
        };
        let mut guard = rx.lock().await;
        guard
            .recv()
            .await
            .ok_or_else(|| "directory event stream closed".to_string())
    }
}

impl Default for AccountDirectorySession {
    fn default() -> Self {
        Self::new()
    }
}

/// Registers openuu native modules exported to TSX under `openuu/native`.
#[native_module("openuu/native")]
fn native(registry: &mut Registry) {
    registry
        .module::<OpenuuAuth>()
        .module::<OpenuuAccount>()
        .module::<RemoteApplication>()
        .module::<VirtualScreenPresets>()
        .module::<HostControl>()
        .class::<OpenuuSession>()
        .class::<AccountDirectorySession>();
}

/// Registers the native `openuu.video` view on macOS.
#[cfg(target_os = "macos")]
#[native_components(macos)]
fn components(components: &nsh_platform_macos::Components) {
    video_view::register(components);
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_session_that_is_not_connected_types_nothing() {
        let session = Instance::new(OpenuuSession::new("studio".into()));
        let typed = OpenuuSession::type_unlock_secret(session).await;
        assert_eq!(typed, Err("会话还没有连上".into()));
    }
}
