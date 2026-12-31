pub mod bridge_ipc;
mod clipboard;
pub mod local_network;
pub mod network;
mod rate_control;
pub mod runtime;
pub mod webrtc_peer;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use openuu_core::auth::{HostIdentity, PairingToken};
use openuu_core::clipboard::Clip;
use openuu_core::input::{DisplayRect, InjectedAction, InputStateTracker};
use openuu_core::ledger::{
    LedgerError, LedgerStore, PlacedWindowRecord, RecoveryStep, SavedDisplayModeRecord,
};
use openuu_core::protocol::{
    AppSummary, ControlMessage, DevicePlatform, EndReason, PairAction, PairWindow, PointerMessage,
    VideoMode, ViewportSpec, WindowSummary,
};
use openuu_core::session::{SessionDirective, SessionMachine, SessionState};
use openuu_core::virtual_display::{DisplayModePlan, compute_mode_plan, width_to_fit_window};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::watch;

use crate::network::NetworkService;

/// Monotonic generation-backed wakeup signal that never loses wakeups across
/// `tokio::select!` iterations or awaited branch bodies.
pub struct EventSignal {
    tx: watch::Sender<u64>,
}

impl EventSignal {
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(0u64);
        Self { tx }
    }

    pub fn notify_waiters(&self) {
        self.tx.send_modify(|v| *v = v.wrapping_add(1));
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.tx.subscribe()
    }
}

impl Default for EventSignal {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("required macOS permission denied: {0}")]
    PermissionDenied(String),
    #[error("session is locked by macOS loginwindow")]
    SessionLocked,
    #[error("desktop capture stopped")]
    CaptureStopped,
    #[error("ledger failure: {0}")]
    Ledger(#[from] LedgerError),
    #[error("bridge communication error: {0}")]
    Bridge(String),
    #[error("authentication error: {0}")]
    Auth(String),
    #[error("invalid viewport: {0}")]
    InvalidViewport(String),
    #[error("window not found: {0}")]
    WindowNotFound(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgePermissions {
    pub screen_recording: bool,
    pub accessibility: bool,
    pub screen_locked: bool,
}

impl BridgePermissions {
    /// What control needs, and an unlocked screen unless the lock screen itself can be shown.
    fn admit(self, lock_screen: bool) -> Result<(), DaemonError> {
        if !self.screen_recording {
            return Err(DaemonError::PermissionDenied("screen_recording".into()));
        }
        if !self.accessibility {
            return Err(DaemonError::PermissionDenied("accessibility".into()));
        }
        if self.screen_locked && !lock_screen {
            return Err(DaemonError::SessionLocked);
        }
        Ok(())
    }

    fn require_control(self) -> Result<(), DaemonError> {
        self.admit(false)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowSnapshot {
    #[serde(rename = "windowID")]
    pub window_id: u32,
    pub pid: i32,
    pub app_name: String,
    pub title: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    #[serde(default)]
    pub was_fullscreen: bool,
    #[serde(default)]
    pub was_minimized: bool,
    pub is_on_virtual_display: bool,
}

/// Permissions and lock state, and whether the desktop is being captured if the bridge knows.
type SessionStatus = Result<(BridgePermissions, Option<bool>), DaemonError>;

pub trait SystemBridge: Send + Sync {
    fn check_permissions(&self) -> Result<BridgePermissions, DaemonError>;
    /// A Mac bridge can report desktop capture liveness in the same round trip.
    /// Older bridges and window-only hosts do not report this field.
    fn check_session_status(&self) -> Result<(BridgePermissions, Option<bool>), DaemonError> {
        Ok((self.check_permissions()?, None))
    }
    fn list_display_modes(&self) -> Result<Vec<SavedDisplayModeRecord>, DaemonError>;
    fn list_apps(&self) -> Result<Vec<AppSummary>, DaemonError>;
    fn launch_app(&self, app_id: &str) -> Result<i32, DaemonError>;
    fn list_windows(
        &self,
        virtual_display_id: Option<u32>,
    ) -> Result<Vec<WindowSnapshot>, DaemonError>;
    fn display_bounds(&self, display_id: u32) -> Result<DisplayRect, DaemonError>;
    fn create_virtual_display(
        &self,
        plan: &DisplayModePlan,
        name: &str,
    ) -> Result<u32, DaemonError>;
    fn reshape_virtual_display(
        &self,
        display_id: u32,
        plan: &DisplayModePlan,
    ) -> Result<(), DaemonError>;
    /// `Ok(false)` means no font shortcuts were sent; `Err` leaves their outcome unknown.
    fn move_window(
        &self,
        pid: i32,
        window_id: u32,
        display_id: u32,
        bottom_inset: f64,
        font_steps: i32,
    ) -> Result<bool, DaemonError>;
    fn undo_font(&self, pid: i32, window_id: u32, steps: i32) -> Result<(), DaemonError>;
    fn restore_window(&self, record: &PlacedWindowRecord) -> Result<bool, DaemonError>;
    fn restore_display_mode(&self, mode: &SavedDisplayModeRecord) -> Result<bool, DaemonError>;
    fn retire_virtual_display(&self, screen_id: u32) -> Result<bool, DaemonError>;
    fn inject_action(&self, action: &InjectedAction) -> Result<(), DaemonError>;
    /// As `inject_action`, but does nothing when the lock screen has gone by the time it is there.
    fn inject_at_lock_screen(&self, action: &InjectedAction) -> Result<(), DaemonError> {
        self.inject_action(action)
    }
    /// Whether capture and input reach the lock screen, so that a locked host can still be used.
    fn shows_lock_screen(&self) -> bool {
        false
    }
    /// Nothing covers the screens, as the last [`SystemBridge::check_session_status`] saw it.
    fn privacy_screen_dropped(&self) -> bool {
        false
    }
    /// Blacks out this host's screens while the desktop picture stays. Returns what now holds.
    fn set_privacy_screen(&self, _enabled: bool) -> Result<bool, DaemonError> {
        Err(DaemonError::Bridge("privacy screen unavailable".into()))
    }
    /// True when the host captures a selected window instead of a display.
    fn captures_windows(&self) -> bool {
        false
    }
    fn start_window_pair(
        &self,
        _display: u32,
        _windows: &[PairWindow; 2],
    ) -> Result<(), DaemonError> {
        Err(DaemonError::Bridge(
            "dual window capture unavailable".into(),
        ))
    }
    fn pair_input(&self, _window: &PairWindow, _action: &PairAction) -> Result<(), DaemonError> {
        Err(DaemonError::Bridge("dual window input unavailable".into()))
    }
    fn start_window_media(&self, _pid: i32, _window_id: u32) -> Result<(), DaemonError> {
        Err(DaemonError::Bridge("window capture is unavailable".into()))
    }
    fn inject_window_action(
        &self,
        _pid: i32,
        _window_id: u32,
        _action: &InjectedAction,
    ) -> Result<(), DaemonError> {
        Err(DaemonError::Bridge("window input is unavailable".into()))
    }
    fn start_media(&self, display_id: u32, width: u32, height: u32) -> Result<(), DaemonError>;
    fn reconfigure_media(
        &self,
        display_id: u32,
        width: u32,
        height: u32,
    ) -> Result<(), DaemonError>;
    fn stop_media(&self) -> Result<(), DaemonError>;
    /// The capture ended without anyone stopping it: the program doing it was replaced, or the
    /// system ended it.
    fn capture_lost(&self) -> bool {
        false
    }
    /// The person at this computer stopped the window pair's pictures, as the last
    /// [`SystemBridge::check_session_status`] saw it.
    fn pair_stopped_by_user(&self) -> bool {
        false
    }
    fn request_keyframe(&self) -> Result<(), DaemonError>;
    /// A new controller starts on auto, and what was learnt about the link to the last one is forgotten.
    fn reset_video(&self) -> Result<(), DaemonError> {
        Ok(())
    }
    /// What the person watching wants given up when the link is short.
    fn set_video_mode(&self, _mode: VideoMode) -> Result<(), DaemonError> {
        Ok(())
    }
    /// What the link to the controller carries. The pictures being sent share it.
    fn set_bitrate(&self, _bits_per_second: u32) -> Result<(), DaemonError> {
        Ok(())
    }
    /// Whether captured desktop pictures include the pointer.
    fn show_pointer(&self, _visible: bool) -> Result<(), DaemonError> {
        Ok(())
    }
    /// Sends the lossless screen stream beside the video.
    fn set_screen_codec(&self, _enabled: bool) -> Result<(), DaemonError> {
        Ok(())
    }
    /// What the controller received of the screen stream.
    fn screen_ack(&self, _seq: u32) -> Result<(), DaemonError> {
        Ok(())
    }
    /// Sends the frames `first` to `last` of the screen stream again: the controller lacks them.
    fn screen_resend(&self, _first: u32, _last: u32) -> Result<(), DaemonError> {
        Ok(())
    }
    /// Starts the screen stream over: the controller can make nothing of it as it is.
    fn screen_restart(&self) -> Result<(), DaemonError> {
        Ok(())
    }
    /// Holds off idle sleep while this Mac is shared: asleep, it cannot be reached.
    fn set_keep_awake(&self, _enabled: bool) -> Result<(), DaemonError> {
        Ok(())
    }
    /// Says that again while it holds. An idle Mac asks its bridge for nothing else, so this is what
    /// replaces one that ended and gave up its hold on sleep.
    fn renew_keep_awake(&self) -> Result<(), DaemonError> {
        Ok(())
    }
    fn set_clipboard(&self, text: &str) -> Result<(), DaemonError>;
    /// What is copied here can be synced with the controller's clipboard.
    fn syncs_clipboard(&self) -> bool {
        false
    }
    /// Changes whenever something is copied here.
    fn clipboard_count(&self) -> Result<i64, DaemonError> {
        Err(DaemonError::Bridge("clipboard sync unavailable".into()))
    }
    /// Whether the person here may be asked before the clipboard is read.
    fn clipboard_asks(&self) -> bool {
        false
    }
    /// What is on the clipboard now, the data of its forms written below `directory`.
    fn clipboard_read(&self, _directory: &Path) -> Result<Option<Clip>, DaemonError> {
        Err(DaemonError::Bridge("clipboard sync unavailable".into()))
    }
    /// Puts `clip` on the clipboard if its count is still `count`, and returns the one it then has.
    /// `None`: something was copied meanwhile.
    fn clipboard_write(&self, _clip: &Clip, _count: i64) -> Result<Option<i64>, DaemonError> {
        Err(DaemonError::Bridge("clipboard sync unavailable".into()))
    }
    fn release_stuck_inputs_on_recovery(&self) -> Result<(), DaemonError>;
}

#[derive(Debug, Clone)]
pub struct HostDaemonConfig {
    pub data_dir: PathBuf,
    pub signal_url: String,
    pub host_id: String,
    pub host_name: String,
    pub bridge_bin: PathBuf,
    pub helper_bin: PathBuf,
}

impl HostDaemonConfig {
    /// The name this device shows on a private service. Unless the owner chose
    /// one, it says nothing about them.
    pub fn private_name(&self, private_host_id: &str) -> String {
        if self.host_name == "My Mac" {
            format!("Mac · {}", &private_host_id[4..10])
        } else {
            self.host_name.clone()
        }
    }
}

const WINDOW_INPUT_EXTENT: f64 = 65_536.0;

/// Twice the points of a physical display: what a Retina picture of it has.
fn physical_capture_size(bounds: DisplayRect) -> (u32, u32) {
    let pixels = |points: f64| (points.round() as u32).max(2) * 2;
    (pixels(bounds.width), pixels(bounds.height))
}

fn current_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

struct WindowPair {
    request_id: u64,
    generation: u64,
    windows: [PairWindow; 2],
    focused: Option<u32>,
}

pub struct HostDaemon {
    pub ledger: Arc<Mutex<LedgerStore>>,
    pub identity: HostIdentity,
    pub session: SessionMachine,
    pub input: InputStateTracker,
    pub bridge: Arc<dyn SystemBridge>,
    /// Where what is copied to this computer, and from it, is written.
    pub clipboard_dir: PathBuf,
    pub active_virtual_display: Option<u32>,
    pub active_rect: Option<DisplayRect>,
    virtual_display_plan: Option<DisplayModePlan>,
    /// The bridge was told to capture a desktop and not to stop: a new peer clears its
    /// handshake, while what the one before it started keeps running.
    capturing_desktop: bool,
    /// The picture is the lock screen of this locked Mac, and it takes input.
    lock_view: bool,
    /// Whether the Mac was locked when the last handshake was taken.
    handshake_locked: bool,
    /// The Mac was locked since its desktop was last captured: a capture that has ended since then
    /// was not stopped by a person.
    locked_since_capture: bool,
    privacy_screen: bool,
    /// The covers are to come down, and the bridge has not said that they are.
    privacy_lift_pending: bool,
    /// Set while the controller has not heard that the screens are lit: whether it was someone
    /// unlocking this Mac here who lit them.
    privacy_off_unsaid: Option<bool>,
    /// Whether this Mac was locked when last looked at, also while no controller was there.
    mac_locked: bool,
    /// The controller typed or clicked since this Mac was last seen unlocked, so unlocking it may
    /// be its doing.
    typed_since_unlocked: bool,
    active_window: Option<(i32, u32)>,
    window_pair: Option<WindowPair>,
    last_viewport: Option<(DevicePlatform, ViewportSpec)>,
    pub active_controller_id: Option<String>,
    /// The device that had the session last, also once that session is over.
    last_controller: Option<String>,
    /// Devices whose session was ended on purpose, so that they do not bring it back by themselves.
    ended: HashMap<String, EndReason>,
    peer_generation: u64,
    /// The picture mode the capture was last told in this connection.
    video_mode: VideoMode,
    pub current_pairing: Option<PairingToken>,
    /// Set only after the relay acknowledges the host and the current code.
    pub service_online: bool,
    pub pairing_published: bool,
    pub session_abort_notify: Arc<EventSignal>,
    pub account_reload_notify: Arc<EventSignal>,
    pub audio_enabled: Arc<AtomicBool>,
    /// Has its own lock. Do not hold the daemon while calling it.
    pub network: Option<Arc<NetworkService>>,
    /// Raises the local network question while someone is here to answer it. Does nothing unless
    /// the running service sets it, so that tests leave the network alone.
    pub ask_local_network: fn(),
    /// The settings of the WebRTC peers the host answers with. A test gives loopback ones, so that the host
    /// gathers no address of the machine it runs on.
    pub peer_settings: fn() -> webrtc::api::setting_engine::SettingEngine,
}

impl HostDaemon {
    pub fn new(ledger: LedgerStore, identity: HostIdentity, bridge: Arc<dyn SystemBridge>) -> Self {
        Self {
            ledger: Arc::new(Mutex::new(ledger)),
            identity,
            session: SessionMachine::new(),
            input: InputStateTracker::new(),
            bridge,
            clipboard_dir: openuu_core::clipboard::cache_dir(),
            active_virtual_display: None,
            active_rect: None,
            virtual_display_plan: None,
            capturing_desktop: false,
            lock_view: false,
            handshake_locked: false,
            locked_since_capture: false,
            privacy_screen: false,
            privacy_lift_pending: false,
            privacy_off_unsaid: None,
            mac_locked: false,
            typed_since_unlocked: false,
            active_window: None,
            window_pair: None,
            last_viewport: None,
            active_controller_id: None,
            last_controller: None,
            ended: HashMap::new(),
            peer_generation: 0,
            video_mode: VideoMode::Auto,
            current_pairing: None,
            service_online: false,
            pairing_published: false,
            session_abort_notify: Arc::new(EventSignal::new()),
            account_reload_notify: Arc::new(EventSignal::new()),
            audio_enabled: Arc::new(AtomicBool::new(true)),
            network: None,
            ask_local_network: || {},
            peer_settings: webrtc::api::setting_engine::SettingEngine::default,
        }
    }

    pub fn run_startup_recovery(
        ledger: &mut LedgerStore,
        bridge: &dyn SystemBridge,
    ) -> Result<usize, DaemonError> {
        let plan = ledger.build_recovery_plan()?;
        if plan.is_empty() {
            return Ok(0);
        }
        bridge.release_stuck_inputs_on_recovery()?;
        let now_unix = current_unix_secs();
        let mut executed = 0;
        let mut incomplete = Vec::new();
        let mut font_results = std::collections::HashMap::new();
        for step in plan {
            match step {
                RecoveryStep::UndoFontDelta {
                    pid,
                    window_id,
                    steps,
                } => {
                    font_results.insert(
                        (pid, window_id),
                        bridge.undo_font(pid, window_id, steps).is_ok(),
                    );
                    executed += 1;
                }
                RecoveryStep::RestoreWindowFrame(mut record) => {
                    let font_restored = record.font_delta == 0
                        || font_results
                            .get(&(record.pid, record.window_id))
                            .copied()
                            .unwrap_or(false);
                    let restored = bridge.restore_window(&record)?;
                    if restored && font_restored {
                        ledger.mark_window_restored(&record.id)?;
                    } else if restored {
                        // The window is back, but its font size is still off.
                        // The record is kept so the font is undone on the next
                        // start; the leftover is reported.
                        incomplete.push(format!("font size of window {}", record.id));
                    } else {
                        if font_restored {
                            record.font_delta = 0;
                        }
                        ledger.defer_missing_window(&record, now_unix)?;
                    }
                    executed += 1;
                }
                RecoveryStep::RestoreDisplayMode(mode) => {
                    if matches!(bridge.restore_display_mode(&mode), Ok(true)) {
                        ledger.clear_saved_display_mode(mode.display_id)?;
                    } else {
                        incomplete.push(format!("display mode {}", mode.display_id));
                    }
                    executed += 1;
                }
                RecoveryStep::RetireVirtualDisplay { screen_id } => {
                    if matches!(bridge.retire_virtual_display(screen_id), Ok(true)) {
                        ledger.mark_virtual_display_retired(screen_id)?;
                    } else {
                        incomplete.push(format!("virtual display {screen_id}"));
                    }
                    executed += 1;
                }
            }
        }
        if !incomplete.is_empty() {
            // Recovery is best effort: a step that could not be carried out
            // (a virtual display that is gone, a window whose app hangs) must
            // never keep the daemon from serving. The remaining steps are
            // reported instead.
            eprintln!(
                "openuu-hostd could not finish the desktop recovery: {}",
                incomplete.join(", ")
            );
        }
        Ok(executed)
    }

    /// `expected`: a desktop capture is there to be running. A window pair takes its place.
    fn check_desktop_capture(
        &self,
        expected: bool,
        active: Option<bool>,
    ) -> Result<(), DaemonError> {
        let stopped = if self.window_pair.is_some() {
            // A pair's pictures also end when a window is closed, and then the controller goes
            // back to the desktop. Only the person's own stop ends the session.
            self.bridge.pair_stopped_by_user()
        } else {
            // A resize can temporarily clear input bounds. The last successful
            // desktop handshake remains valid until switching to a window pair.
            active == Some(false) && expected && !self.bridge.captures_windows()
        };
        if stopped {
            return Err(DaemonError::CaptureStopped);
        }
        Ok(())
    }

    fn require_permissions(&self) -> Result<(), DaemonError> {
        let (permissions, desktop) = self.bridge.check_session_status()?;
        permissions.require_control()?;
        self.check_desktop_capture(self.last_viewport.is_some(), desktop)
    }

    fn apply_pairing_status(&mut self, status: &SessionStatus) {
        // Legacy six-digit pairing predates control readiness checks. A private code
        // must stop working immediately if this Mac can no longer be controlled.
        if self.current_pairing.as_ref().is_some_and(|token| {
            !status.as_ref().is_ok_and(|(p, _)| {
                !p.screen_locked && (token.code_6digit.len() == 6 || p.require_control().is_ok())
            })
        }) {
            self.current_pairing = None;
            self.pairing_published = false;
        }
    }

    fn inject_current_action(&self, action: &InjectedAction) -> Result<(), DaemonError> {
        if self.bridge.captures_windows() {
            let (pid, window_id) = self
                .active_window
                .ok_or_else(|| DaemonError::Bridge("no active window".into()))?;
            self.bridge.inject_window_action(pid, window_id, action)
        } else {
            self.bridge.inject_action(action)
        }
    }

    /// The controller's pointer and keys reach this Mac.
    pub fn accepts_input(&self) -> bool {
        self.session.can_inject_input()
            || self.lock_view && matches!(self.session.state(), SessionState::Locked { .. })
    }

    /// `device` holds a session in which this computer's clipboard may be read and written.
    pub fn shares_clipboard_with(&self, device: &str) -> bool {
        self.active_controller_id.as_deref() == Some(device) && self.session.can_inject_input()
    }

    /// The peer whose handshake was just taken is up. Returns what it has to be told at once.
    pub fn on_peer_ready(&mut self, now_ms: u64) -> Vec<ControlMessage> {
        self.session.on_ice_state(false, now_ms, false, false, true);
        // The state can be that of a session taken over, or be behind the lock as just read.
        let changed = self.session.on_host_lock_changed(self.handshake_locked);
        let changed = self.lock_changed(changed);
        let mut messages = Vec::new();
        // A new peer knows nothing of a lock that was there before it. A window pair was told when
        // the Mac locked, and stays as it was.
        if self.handshake_locked && self.window_pair.is_none() {
            messages.push(ControlMessage::SessionLocked {
                locked: true,
                controllable: self.lock_view,
            });
        } else {
            messages.extend(changed);
        }
        // Said once a session is up, so that a controller sends its password only to a host that types it.
        if self.bridge.shows_lock_screen() {
            messages.push(ControlMessage::TakesUnlock);
        }
        if self.privacy_screen {
            // A bridge started since it was set knows nothing of it.
            self.cover_screens();
            self.privacy_off_unsaid = None;
            messages.push(ControlMessage::PrivacyScreen {
                enabled: self.privacy_screen,
                at_the_mac: false,
            });
        } else if !self.privacy_lift_pending
            && let Some(at_the_mac) = self.privacy_off_unsaid.take()
        {
            messages.push(ControlMessage::PrivacyScreen {
                enabled: false,
                at_the_mac,
            });
        }
        messages
    }

    /// Takes in whether this Mac is locked, as just read. Unlocking it with nothing from the
    /// controller since it was last seen unlocked is done at the Mac itself, by someone who knows
    /// its password: they get to see its screens.
    fn note_lock(&mut self, locked: bool) {
        let unlocked = std::mem::replace(&mut self.mac_locked, locked) && !locked;
        if unlocked && self.privacy_screen && !self.typed_since_unlocked {
            self.lift_privacy_screen();
            self.privacy_off_unsaid = Some(true);
        }
        if !locked {
            self.typed_since_unlocked = false;
        }
    }

    /// What follows from the session learning that this Mac locked or was unlocked, and what the
    /// controller is to hear of it.
    fn lock_changed(&mut self, changed: Option<ControlMessage>) -> Option<ControlMessage> {
        let Some(ControlMessage::SessionLocked { locked, .. }) = changed else {
            return changed;
        };
        if locked {
            if let Some(pair) = self.window_pair.as_mut() {
                pair.focused = None;
            }
            for act in self.input.release_all() {
                let _ = self.inject_current_action(&act);
            }
        }
        Some(ControlMessage::SessionLocked {
            locked,
            controllable: locked && self.lock_view,
        })
    }

    /// The controller of this session asks for the screens here to be blacked out, or lit again.
    /// Returns what now holds, and `None` to a device that has no session.
    pub fn set_privacy_screen(
        &mut self,
        controller: &str,
        enabled: bool,
    ) -> Option<ControlMessage> {
        if self.active_controller_id.as_deref() != Some(controller) {
            return None;
        }
        if enabled {
            self.cover_screens();
        } else {
            self.lift_privacy_screen();
        }
        // Screens that are still on their way to be lit are black, and their lighting is news.
        let still_black = !enabled && self.privacy_lift_pending;
        self.privacy_off_unsaid = still_black.then_some(false);
        Some(ControlMessage::PrivacyScreen {
            enabled: self.privacy_screen || still_black,
            at_the_mac: false,
        })
    }

    fn cover_screens(&mut self) {
        match self.bridge.set_privacy_screen(true) {
            Ok(true) => {
                self.privacy_screen = true;
                self.privacy_lift_pending = false;
            }
            // The covers may be up all the same, as after an answer that came too late.
            result => {
                eprintln!("openuu-hostd could not set the privacy screen: {result:?}");
                self.privacy_screen = false;
                self.privacy_lift_pending = true;
                self.lift_privacy_screen();
            }
        }
    }

    /// Lights the screens again, and keeps at it until the bridge says they are.
    fn lift_privacy_screen(&mut self) {
        if std::mem::take(&mut self.privacy_screen) || self.privacy_lift_pending {
            let result = self.bridge.set_privacy_screen(false);
            self.privacy_lift_pending = !matches!(result, Ok(false));
            if self.privacy_lift_pending {
                eprintln!("openuu-hostd could not lift the privacy screen: {result:?}");
            }
        }
    }

    /// Keeps the screens as the session has them: covers the bridge lost are put back, ones that
    /// would not come down are tried again, and the controller is told what it has not heard.
    pub fn restore_privacy_screen(&mut self) -> Option<ControlMessage> {
        if self.privacy_lift_pending {
            self.lift_privacy_screen();
        } else if self.privacy_screen && self.bridge.privacy_screen_dropped() {
            self.cover_screens();
            if !self.privacy_screen {
                self.privacy_off_unsaid.get_or_insert(false);
            }
        }
        // A bridge that has no covers up, as one started since, has none it failed to take down.
        if self.privacy_lift_pending
            && self.bridge.check_session_status().is_ok()
            && self.bridge.privacy_screen_dropped()
        {
            self.privacy_lift_pending = false;
        }
        // Nobody is told the screens are lit before they are, nor while no peer is there to hear it.
        let heard = matches!(
            self.session.state(),
            SessionState::Active { .. } | SessionState::Locked { .. }
        );
        if !heard || self.privacy_lift_pending {
            return None;
        }
        let at_the_mac = self.privacy_off_unsaid.take()?;
        Some(ControlMessage::PrivacyScreen {
            enabled: false,
            at_the_mac,
        })
    }

    pub fn handle_handshake(
        &mut self,
        device_id: String,
        platform: DevicePlatform,
        viewport: ViewportSpec,
        now_ms: u64,
        authenticated: bool,
    ) -> Result<SessionDirective, DaemonError> {
        if !authenticated {
            return Err(DaemonError::Auth(
                "unauthenticated controller handshake".into(),
            ));
        }
        let (permissions, desktop) = self.bridge.check_session_status()?;
        permissions.admit(self.bridge.shows_lock_screen())?;
        let locked = permissions.screen_locked;
        self.handshake_locked = locked;
        self.note_lock(locked);
        // A capture that ended at the lock was not stopped by anyone.
        if !locked && !self.capture_may_have_ended_at_lock() {
            self.check_desktop_capture(self.last_viewport.is_some(), desktop)?;
        }

        let already_active = self.active_controller_id.as_deref() == Some(device_id.as_str())
            && matches!(
                self.session.state(),
                SessionState::Active { controller_id, .. }
                    | SessionState::Locked { controller_id, .. }
                    if controller_id == &device_id
            );
        if let Some(pair) = &self.window_pair {
            if already_active && pair.generation == self.peer_generation {
                // Resizing the containing scene must not switch the primary track to the desktop.
                if platform == DevicePlatform::IpadOs && viewport.virtual_display {
                    self.last_viewport = Some((platform, viewport));
                }
                return Ok(SessionDirective::Wait);
            }
            self.restore_desktop_and_stop_media()?;
        }
        let is_takeover = !matches!(
            self.session.state(),
            SessionState::Idle | SessionState::Ended | SessionState::GracePeriod { .. }
        ) && self.active_controller_id.as_deref() != Some(device_id.as_str());

        let directive = if already_active {
            SessionDirective::Wait
        } else if is_takeover {
            for act in self.input.release_all() {
                self.inject_current_action(&act)?;
            }
            self.session.on_takeover(device_id.clone())
        } else {
            self.session.begin_connect(device_id.clone(), now_ms)
        };
        let same_peer = already_active && self.last_viewport.is_some();
        if same_peer
            && !locked
            && !self.capture_may_have_ended_at_lock()
            && viewport.virtual_display
            && self.active_virtual_display.is_some()
            && self.active_rect.is_some()
            && self
                .last_viewport
                .as_ref()
                .is_some_and(|(last_platform, last)| {
                    *last_platform == platform && *last == viewport
                })
        {
            return Ok(SessionDirective::Wait);
        }
        self.give_session_to(&device_id);
        self.active_controller_id = Some(device_id);
        // A Mac controller draws its own pointer. One in the picture would trail behind it.
        self.bridge
            .show_pointer(platform != DevicePlatform::MacOs)?;

        if self.bridge.captures_windows() {
            if !already_active {
                self.active_rect = None;
                self.active_window = None;
                self.bridge.stop_media()?;
            }
        } else if locked {
            if !(self.lock_view && self.capturing_desktop && desktop != Some(false)) {
                self.show_lock_screen();
            }
        } else {
            self.show_desktop(platform, &viewport, same_peer && desktop != Some(false))?;
        }
        self.last_viewport = Some((platform, viewport));
        Ok(directive)
    }

    /// The picture this controller asked for: a display made for it, or the one that is there.
    /// `keep_capture`: a capture of the physical display that is running may go on.
    fn show_desktop(
        &mut self,
        platform: DevicePlatform,
        viewport: &ViewportSpec,
        keep_capture: bool,
    ) -> Result<(), DaemonError> {
        if viewport.virtual_display {
            let plan = compute_mode_plan(viewport, platform, None)
                .map_err(|e| DaemonError::InvalidViewport(e.to_string()))?;
            let mode = plan.modes_ascending.first().copied();
            let (ew, eh) = mode
                .map(|m| (m.width * 2, m.height * 2))
                .unwrap_or((1080, 1900));
            let did = if let Some(did) = self.active_virtual_display {
                self.active_rect = None;
                self.ledger
                    .lock()
                    .unwrap()
                    .ensure_virtual_display_tracked(did)?;
                self.bridge.reshape_virtual_display(did, &plan)?;
                self.virtual_display_plan = Some(plan);
                let bounds = self.bridge.display_bounds(did)?;
                self.bridge.reconfigure_media(did, ew, eh)?;
                self.capturing_desktop = true;
                self.active_rect = Some(bounds);
                did
            } else {
                self.active_rect = None;
                let did = self
                    .bridge
                    .create_virtual_display(&plan, "openuu Display")?;
                self.active_virtual_display = Some(did);
                self.ledger.lock().unwrap().record_virtual_display(did)?;
                self.virtual_display_plan = Some(plan);
                let bounds = self.bridge.display_bounds(did)?;
                // A start that fails has stopped the capture before it: nobody else did.
                self.capturing_desktop = false;
                self.bridge.start_media(did, ew, eh)?;
                self.capturing_desktop = true;
                self.active_rect = Some(bounds);
                did
            };
            if let Some((pid, window_id)) = self.active_window {
                // The selected window may be gone (its app was quit while the
                // controller was away). A handshake must not fail because of
                // it: the window is dropped and the session continues on the
                // virtual display.
                if self
                    .fit_window_on_virtual_display(pid, window_id, did, 0)
                    .is_err()
                {
                    eprintln!(
                        "openuu-hostd dropped the selected window {pid}/{window_id}: it is gone"
                    );
                    self.active_window = None;
                }
            }
        } else {
            self.show_physical_display(keep_capture)?;
        }
        self.lock_view = false;
        self.locked_since_capture = false;
        Ok(())
    }

    fn capture_may_have_ended_at_lock(&self) -> bool {
        self.lock_view || self.locked_since_capture
    }

    /// Only the physical display shows the lock screen, so the picture moves there. What was placed
    /// on a virtual display stays where it is until the Mac is unlocked.
    fn show_lock_screen(&mut self) {
        let bounds = match self.bridge.display_bounds(0) {
            Ok(bounds) => bounds,
            Err(e) => return eprintln!("openuu-hostd found no display for the lock screen: {e}"),
        };
        self.lock_view = true;
        self.active_rect = Some(bounds);
        self.capturing_desktop = false;
        let (width, height) = physical_capture_size(bounds);
        match self.bridge.start_media(0, width, height) {
            Ok(()) => self.capturing_desktop = true,
            // The next status check finds no capture and tries again.
            Err(e) => eprintln!("openuu-hostd could not show the lock screen: {e}"),
        }
    }

    /// Applies a lock status read for an unlock from `device`, while that peer is still the one with the session.
    /// Returns what the controller hears at once, and whether the Mac is locked with its lock screen in the picture.
    pub(crate) fn look_at_lock(
        &mut self,
        generation: u64,
        device: &str,
        status: SessionStatus,
    ) -> Result<(Option<ControlMessage>, bool), DaemonError> {
        if !self.is_current_peer(generation) || self.active_controller_id.as_deref() != Some(device)
        {
            return Ok((None, false));
        }
        let locked = status
            .as_ref()
            .is_ok_and(|(permissions, _)| permissions.screen_locked);
        let heard = self.apply_status(status)?;
        let at_lock =
            locked && self.lock_view && matches!(self.session.state(), SessionState::Locked { .. });
        Ok((heard, at_lock))
    }

    /// Types the password on the lock screen. Someone may unlock the Mac until it gets there: then nothing is typed.
    pub(crate) fn type_at_lock_screen(&mut self, password: &str) -> Result<(), DaemonError> {
        self.typed_since_unlocked = true;
        let password = InjectedAction::UnicodeText(password.to_owned());
        self.bridge.inject_at_lock_screen(&password)
    }

    /// Presses Return on the lock screen, down and up.
    pub(crate) fn press_return_at_lock_screen(&mut self) -> Result<(), DaemonError> {
        const RETURN_KEY: u16 = 0x24;
        self.typed_since_unlocked = true;
        let press = |down| InjectedAction::Key {
            key_code: RETURN_KEY,
            modifiers: 0,
            down,
            text: None,
        };
        let pressed = self.bridge.inject_at_lock_screen(&press(true));
        let released = self.bridge.inject_at_lock_screen(&press(false));
        pressed.and(released)
    }

    /// The session goes to `device_id`. Another device that had it before has been replaced.
    pub(crate) fn give_session_to(&mut self, device_id: &str) {
        // It holds the session now, whatever ended an earlier one.
        self.ended.remove(device_id);
        if let Some(previous) = self.last_controller.replace(device_id.into())
            && previous != device_id
        {
            self.lift_privacy_screen();
            self.privacy_off_unsaid = None;
            self.typed_since_unlocked = false;
            // A session already ended for another reason keeps it.
            self.ended.entry(previous).or_insert(EndReason::TakenOver);
        }
    }

    /// The person at this Mac stopped what the last controller was using.
    pub(crate) fn remember_sharing_stopped(&mut self) {
        if let Some(device_id) = &self.last_controller {
            self.ended
                .insert(device_id.clone(), EndReason::CaptureStopped);
        }
    }

    /// `device_id` is connecting by hand, which starts it afresh.
    pub(crate) fn forget_ended_session(&mut self, device_id: &str) {
        self.ended.remove(device_id);
    }

    /// Why `device_id` may not reconnect by itself. An open peer holds it before any handshake.
    pub(crate) fn resume_refusal(&self, device_id: &str, peer_open: bool) -> Option<EndReason> {
        let held = peer_open || self.active_controller_id.is_some();
        let another = held && self.last_controller.as_deref() != Some(device_id);
        self.ended
            .get(device_id)
            .copied()
            .or(another.then_some(EndReason::TakenOver))
    }

    pub(crate) fn require_current_controller(
        &self,
        controller_id: &str,
    ) -> Result<(), DaemonError> {
        if self.active_controller_id.as_deref() != Some(controller_id)
            || !self.session.can_inject_input()
        {
            return Err(DaemonError::Auth(
                "controller is not the active session".into(),
            ));
        }
        self.require_permissions()
    }

    pub fn list_apps_for_controller(
        &self,
        controller_id: &str,
    ) -> Result<Vec<AppSummary>, DaemonError> {
        self.require_current_controller(controller_id)?;
        self.bridge.list_apps()
    }

    pub fn launch_app_for_controller(
        &self,
        controller_id: &str,
        app_id: &str,
    ) -> Result<i32, DaemonError> {
        self.require_current_controller(controller_id)?;
        if self.window_pair.is_some() {
            return Err(DaemonError::Bridge(
                "close the window pair before launching an app".into(),
            ));
        }
        self.bridge.launch_app(app_id)
    }

    pub fn list_windows_for_controller(
        &mut self,
        controller_id: &str,
    ) -> Result<Vec<WindowSummary>, DaemonError> {
        self.require_current_controller(controller_id)?;
        self.list_window_summaries()
    }

    fn fit_window_on_virtual_display(
        &mut self,
        pid: i32,
        window_id: u32,
        screen_id: u32,
        font_delta: i32,
    ) -> Result<(), DaemonError> {
        let mut plan = self
            .virtual_display_plan
            .clone()
            .ok_or_else(|| DaemonError::Bridge("missing virtual display plan".into()))?;
        let mut font_steps = font_delta;
        loop {
            if !self
                .bridge
                .move_window(pid, window_id, screen_id, 28.0, font_steps)?
            {
                if font_steps != 0 {
                    // The font shortcut did not go through (some applications
                    // do not support the raise action the shortcut needs).
                    // The window itself can still be fitted, so the recorded
                    // font delta is rolled back and the move is retried
                    // without it.
                    self.ledger
                        .lock()
                        .unwrap()
                        .adjust_window_font_delta(&format!("win-{pid}-{window_id}"), -font_steps)?;
                    font_steps = 0;
                    continue;
                }
                return Err(DaemonError::Bridge(
                    "failed to move window to virtual display".into(),
                ));
            }
            font_steps = 0;
            let bounds = self.bridge.display_bounds(screen_id)?;
            let window = self
                .bridge
                .list_windows(Some(screen_id))?
                .into_iter()
                .find(|window| window.pid == pid && window.window_id == window_id)
                .ok_or(DaemonError::WindowNotFound(window_id))?;
            let usable_height = (bounds.height - 24.0 - 28.0).max(1.0);
            let tolerance = 2.0;
            let fits = window.width <= bounds.width + tolerance
                && window.height <= usable_height + tolerance
                && window.x >= bounds.x - tolerance
                && window.y >= bounds.y - tolerance
                && window.x + window.width <= bounds.x + bounds.width + tolerance
                && window.y + window.height <= bounds.y + bounds.height + tolerance;
            if fits {
                self.active_rect = Some(bounds);
                return Ok(());
            }
            let next = width_to_fit_window(
                &plan,
                window.width,
                window.height,
                bounds.width,
                usable_height,
                plan.base_width,
            );
            if next <= plan.base_width {
                return Err(DaemonError::Bridge(
                    "window does not fit the virtual display".into(),
                ));
            }
            plan.base_width = next;
            self.active_rect = None;
            self.bridge.reshape_virtual_display(screen_id, &plan)?;
            self.virtual_display_plan = Some(plan.clone());
            let bounds = self.bridge.display_bounds(screen_id)?;
            let height = ((next as f64) * plan.ratio).round() as u32;
            self.bridge
                .reconfigure_media(screen_id, next * 2, height * 2)?;
            self.active_rect = Some(bounds);
        }
    }

    pub fn handle_switch_window(
        &mut self,
        window_id: u32,
        font_delta: i8,
        now_unix: i64,
    ) -> Result<(), DaemonError> {
        self.require_permissions()?;
        if !self.session.can_inject_input() {
            return Err(DaemonError::SessionLocked);
        }
        if self.bridge.captures_windows() {
            let window = self
                .bridge
                .list_windows(None)?
                .into_iter()
                .find(|window| window.window_id == window_id)
                .ok_or(DaemonError::WindowNotFound(window_id))?;
            for action in self.input.release_all() {
                self.inject_current_action(&action)?;
            }
            self.active_rect = None;
            self.active_window = None;
            self.bridge
                .start_window_media(window.pid, window.window_id)?;
            self.active_window = Some((window.pid, window.window_id));
            self.active_rect = Some(DisplayRect {
                x: 0.0,
                y: 0.0,
                width: WINDOW_INPUT_EXTENT,
                height: WINDOW_INPUT_EXTENT,
            });
            return Ok(());
        }
        if self.active_virtual_display.is_none() || self.active_rect.is_none() {
            let (platform, mut viewport) = self
                .last_viewport
                .clone()
                .ok_or_else(|| DaemonError::Bridge("no active viewport".into()))?;
            let controller_id = self
                .active_controller_id
                .clone()
                .ok_or_else(|| DaemonError::Auth("no active controller".into()))?;
            viewport.virtual_display = true;
            self.handle_handshake(
                controller_id,
                platform,
                viewport,
                current_unix_secs() as u64 * 1_000,
                true,
            )?;
        }
        let screen_id = self
            .active_virtual_display
            .ok_or_else(|| DaemonError::Bridge("no active virtual display".into()))?;
        let windows = self.bridge.list_windows(self.active_virtual_display)?;
        let mut win = windows
            .iter()
            .find(|w| w.window_id == window_id)
            .cloned()
            .ok_or(DaemonError::WindowNotFound(window_id))?;
        let ts = if now_unix > 0 {
            now_unix
        } else {
            current_unix_secs()
        };
        let previous: Vec<_> = self
            .ledger
            .lock()
            .unwrap()
            .build_recovery_plan()?
            .into_iter()
            .filter_map(|step| match step {
                RecoveryStep::RestoreWindowFrame(record)
                    if record.screen_id == screen_id
                        && (record.pid != win.pid || record.window_id != win.window_id) =>
                {
                    Some(record)
                }
                _ => None,
            })
            .collect();
        for record in &previous {
            if !windows
                .iter()
                .any(|window| window.pid == record.pid && window.window_id == record.window_id)
            {
                self.ledger
                    .lock()
                    .unwrap()
                    .defer_missing_window(record, ts)?;
                continue;
            }
            match self.bridge.restore_window(record) {
                Ok(true) => {}
                Ok(false) => {
                    // The window is still there but could not be moved back (a
                    // hung app, a revoked accessibility permission). The switch
                    // must still go through: failing here would leave the user
                    // unable to select any window at all.
                    eprintln!(
                        "openuu-hostd could not restore the previous window {}/{}",
                        record.pid, record.window_id
                    );
                    continue;
                }
                Err(err) => {
                    eprintln!(
                        "openuu-hostd could not restore the previous window {}/{}: {err}",
                        record.pid, record.window_id
                    );
                    continue;
                }
            }
            if record.font_delta != 0
                && let Err(err) =
                    self.bridge
                        .undo_font(record.pid, record.window_id, -record.font_delta)
            {
                // The window is back where it was; only the font size is
                // still off. That is reported, not fatal.
                eprintln!(
                    "openuu-hostd could not undo the font delta of the previous window {}/{}: {err}",
                    record.pid, record.window_id
                );
            }
            self.ledger
                .lock()
                .unwrap()
                .mark_window_restored(&record.id)?;
        }
        if !previous.is_empty() {
            self.active_window = None;
            win = self
                .bridge
                .list_windows(self.active_virtual_display)?
                .into_iter()
                .find(|window| window.window_id == window_id && window.pid == win.pid)
                .ok_or(DaemonError::WindowNotFound(window_id))?;
        }
        self.save_placements(screen_id, &[&win], font_delta, ts)?;
        self.fit_window_on_virtual_display(win.pid, window_id, screen_id, font_delta as i32)?;
        self.active_window = Some((win.pid, window_id));
        Ok(())
    }

    fn save_placements(
        &self,
        screen_id: u32,
        windows: &[&WindowSnapshot],
        font_delta: i8,
        ts: i64,
    ) -> Result<(), DaemonError> {
        let modes = self.bridge.list_display_modes()?;
        let mut ledger = self.ledger.lock().unwrap();
        for win in windows {
            let record = PlacedWindowRecord {
                id: format!("win-{}-{}", win.pid, win.window_id),
                screen_id,
                pid: win.pid,
                window_id: win.window_id,
                orig_x: win.x,
                orig_y: win.y,
                orig_w: win.width,
                orig_h: win.height,
                was_fullscreen: win.was_fullscreen,
                was_minimized: win.was_minimized,
                font_delta: font_delta as i32,
                updated_at: ts,
            };
            ledger.record_window_placement_atomic(screen_id, &record, &modes)?;
        }
        Ok(())
    }

    pub fn open_window_pair(
        &mut self,
        controller: &str,
        request_id: u64,
        windows: [PairWindow; 2],
    ) -> Result<(), DaemonError> {
        self.require_current_controller(controller)?;
        if !matches!(self.last_viewport, Some((DevicePlatform::IpadOs, _)))
            || self.bridge.captures_windows()
            || self.window_pair.is_some()
            || windows[0].window_id == windows[1].window_id
            || self.active_rect.is_none()
        {
            return Err(DaemonError::InvalidViewport(
                "expected two iPad windows".into(),
            ));
        }
        let screen_id = self
            .active_virtual_display
            .ok_or_else(|| DaemonError::InvalidViewport("virtual display required".into()))?;
        let visible = self.bridge.list_windows(Some(screen_id))?;
        let resolve = |target: PairWindow| {
            visible
                .iter()
                .find(|w| {
                    w.pid == target.pid
                        && w.window_id == target.window_id
                        && !w.was_minimized
                        && !w.was_fullscreen
                })
                .ok_or(DaemonError::WindowNotFound(target.window_id))
        };
        let selected = [resolve(windows[0])?, resolve(windows[1])?];
        let mut release_result = Ok(());
        for action in self.input.release_all() {
            release_result = release_result.and(self.inject_current_action(&action));
        }
        release_result?;
        // Both original frames must be durable before the bridge moves either surface.
        self.save_placements(screen_id, &selected, 0, current_unix_secs())?;
        self.active_window = None;
        self.active_rect = None;
        self.window_pair = Some(WindowPair {
            request_id,
            generation: self.peer_generation,
            windows,
            focused: None,
        });
        if let Err(error) = self.bridge.start_window_pair(screen_id, &windows) {
            // Permissions or lock state can change between moving and starting
            // capture. Always unwind the placement before authorizing a restart.
            self.restore_after_pair(controller)?;
            return Err(error);
        }
        Ok(())
    }

    pub fn close_window_pair(
        &mut self,
        controller: &str,
        request_id: u64,
    ) -> Result<(), DaemonError> {
        self.require_current_controller(controller)?;
        if !self
            .window_pair
            .as_ref()
            .is_some_and(|p| p.request_id == request_id && p.generation == self.peer_generation)
        {
            return Err(DaemonError::Auth("stale window pair".into()));
        }
        self.restore_after_pair(controller)
    }

    /// Stops the pair's pictures. `Err(CaptureStopped)`: the person stopped them first, so nothing
    /// is to be captured again, and the pair stays for the next status check to end the session.
    fn stop_pair_media(&mut self) -> Result<(), DaemonError> {
        // Down first, so that nothing ends them between the answer and the restart.
        self.bridge.stop_media()?;
        let (_, desktop) = self.bridge.check_session_status()?;
        self.check_desktop_capture(false, desktop)
    }

    fn restore_after_pair(&mut self, controller: &str) -> Result<(), DaemonError> {
        let (platform, viewport) = self
            .last_viewport
            .clone()
            .ok_or_else(|| DaemonError::InvalidViewport("missing viewport".into()))?;
        self.stop_pair_media()?;
        self.restore_desktop_and_stop_media()?;
        // The desktop is intentionally stopped while leaving a window pair.
        self.last_viewport = None;
        self.handle_handshake(
            controller.into(),
            platform,
            viewport,
            current_unix_secs() as u64 * 1000,
            true,
        )?;
        Ok(())
    }

    pub fn handle_pair_input(
        &mut self,
        controller: &str,
        request_id: u64,
        window_id: u32,
        action: &PairAction,
    ) -> Result<(), DaemonError> {
        self.require_current_controller(controller)?;
        let pair = self
            .window_pair
            .as_mut()
            .filter(|p| p.request_id == request_id && p.generation == self.peer_generation)
            .ok_or_else(|| DaemonError::Auth("inactive window pair".into()))?;
        let target = pair
            .windows
            .iter()
            .find(|w| w.window_id == window_id)
            .ok_or(DaemonError::WindowNotFound(window_id))?;
        if !matches!(action, PairAction::Tap { .. }) && pair.focused != Some(window_id) {
            return Err(DaemonError::Auth("window not focused".into()));
        }
        pair.focused = None;
        self.bridge.pair_input(target, action)?;
        pair.focused = Some(window_id);
        Ok(())
    }

    pub fn handle_control_message(&mut self, msg: &ControlMessage) -> Result<(), DaemonError> {
        if self.window_pair.is_some()
            && !matches!(
                msg,
                ControlMessage::AudioControl { .. } | ControlMessage::VideoMode { .. }
            )
        {
            return Err(DaemonError::Auth("window-specific input required".into()));
        }
        match msg {
            ControlMessage::SwitchWindow {
                window_id,
                font_delta,
            } => self.handle_switch_window(*window_id, *font_delta, current_unix_secs()),
            ControlMessage::RestorePhysicalDisplay { .. } => self.restore_physical_display(),
            ControlMessage::ClipboardText { text } => {
                if !self.session.can_inject_input() {
                    return Ok(());
                }
                self.bridge.set_clipboard(text)
            }
            ControlMessage::AudioControl { enabled } => {
                self.audio_enabled.store(*enabled, Ordering::Relaxed);
                Ok(())
            }
            // Controllers say it again whenever they are connected anew. The capture must not start over for that.
            ControlMessage::VideoMode { mode } => {
                if *mode != self.video_mode {
                    self.bridge.set_video_mode(*mode)?;
                    self.video_mode = *mode;
                }
                Ok(())
            }
            ControlMessage::MouseButton { .. }
            | ControlMessage::KeyEvent { .. }
            | ControlMessage::TextCommit { .. } => {
                if !self.accepts_input() {
                    return Ok(());
                }
                self.typed_since_unlocked = true;
                let target = self
                    .active_rect
                    .ok_or_else(|| DaemonError::Bridge("no active display bounds".into()))?;
                if let Some(action) = self
                    .input
                    .apply_control(msg, &target)
                    .map_err(|e| DaemonError::Bridge(e.to_string()))?
                {
                    self.inject_current_action(&action)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    pub fn handle_pointer_message(&mut self, msg: &PointerMessage) -> Result<(), DaemonError> {
        if !self.accepts_input() {
            return Ok(());
        }
        let target = self
            .active_rect
            .ok_or_else(|| DaemonError::Bridge("no active display bounds".into()))?;
        let action = self
            .input
            .apply_pointer(msg, &target)
            .map_err(|e| DaemonError::Bridge(e.to_string()))?;
        self.inject_current_action(&action)
    }

    pub fn poll_lock_state(&mut self) -> Result<Option<ControlMessage>, DaemonError> {
        if !self.needs_status() {
            return Ok(None);
        }
        let status = self.bridge.check_session_status();
        self.apply_status(status)
    }

    /// Only a grant or an unended session can change on an idle tick: capture runs on in grace.
    fn needs_status(&mut self) -> bool {
        if self
            .current_pairing
            .as_ref()
            .is_some_and(|token| token.expires_at_unix <= current_unix_secs())
        {
            self.current_pairing = None;
            self.pairing_published = false;
        }
        self.current_pairing.is_some()
            || matches!(
                self.session.state(),
                SessionState::Active { .. }
                    | SessionState::Locked { .. }
                    | SessionState::GracePeriod { .. }
            )
    }

    fn apply_status(
        &mut self,
        status: SessionStatus,
    ) -> Result<Option<ControlMessage>, DaemonError> {
        self.apply_pairing_status(&status);
        let (perms, desktop) = status?;
        self.note_lock(perms.screen_locked);
        // Between a new peer's offer and its handshake too: a stop made then counts.
        let expected = self.capturing_desktop || self.last_viewport.is_some();
        let had_lock_view = self.lock_view;
        // A window pair stays as it is: the lock covers its two windows like everything else.
        if perms.screen_locked && self.window_pair.is_none() && self.bridge.shows_lock_screen() {
            self.locked_since_capture = true;
            let held = matches!(
                self.session.state(),
                SessionState::Active { .. } | SessionState::Locked { .. }
            );
            // No capture that ends here was stopped by a person: nobody can at a locked Mac.
            if expected && held && (!self.lock_view || desktop == Some(false)) {
                self.show_lock_screen();
            }
        } else if !perms.screen_locked
            && (self.lock_view || self.locked_since_capture && desktop == Some(false))
        {
            if let Some((platform, viewport)) = self.last_viewport.clone()
                && let Err(e) = self.show_desktop(platform, &viewport, desktop != Some(false))
            {
                eprintln!("openuu-hostd could not bring the desktop back: {e}");
            }
        } else {
            self.check_desktop_capture(expected, desktop)?;
            if !perms.screen_locked {
                self.locked_since_capture = false;
            }
        }
        let changed = self.session.on_host_lock_changed(perms.screen_locked);
        Ok(match self.lock_changed(changed) {
            // The lock screen came into the picture after the lock was reported.
            None if self.lock_view && !had_lock_view => Some(ControlMessage::SessionLocked {
                locked: true,
                controllable: true,
            }),
            message => message,
        })
    }

    pub fn begin_peer(&mut self) -> Result<u64, DaemonError> {
        self.peer_generation = self.peer_generation.wrapping_add(1);
        // Even a reconnect from the same device needs a fresh first handshake.
        self.last_viewport = None;
        // The answer to the new peer tells the capture to start on auto.
        self.video_mode = VideoMode::Auto;
        // The new peer subscribes to the same broadcast channel. Stop the old
        // pair before subscribing, not when the new handshake eventually arrives.
        if self.window_pair.is_some() {
            match self.stop_pair_media() {
                // The new handshake is refused too, and the next status check ends the session.
                Err(DaemonError::CaptureStopped) => {}
                stopped => {
                    stopped?;
                    self.restore_desktop_and_stop_media()?;
                }
            }
        }
        Ok(self.peer_generation)
    }

    pub(crate) fn is_current_peer(&self, generation: u64) -> bool {
        self.peer_generation == generation
    }

    /// The path to a peer is down but may come back: nothing it holds stays down meanwhile.
    pub fn release_held_input_for(&mut self, generation: u64) {
        if self.is_current_peer(generation) {
            for act in self.input.release_all() {
                let _ = self.inject_current_action(&act);
            }
        }
    }

    pub fn on_peer_disconnected_for(
        &mut self,
        generation: u64,
        now_ms: u64,
    ) -> Result<(), DaemonError> {
        if self.is_current_peer(generation) {
            self.on_peer_disconnected(now_ms)?;
        }
        Ok(())
    }

    pub fn on_peer_disconnected(&mut self, now_ms: u64) -> Result<(), DaemonError> {
        for act in self.input.release_all() {
            let _ = self.inject_current_action(&act);
        }
        self.session.on_disconnect(now_ms);
        if let Some(pair) = &mut self.window_pair {
            pair.focused = None;
            // Keep the placement ledger until grace expiry, but never stream
            // unattended application windows while waiting for a reconnect.
            self.bridge.stop_media()?;
        }
        Ok(())
    }

    pub fn tick_grace(&mut self, now_ms: u64) -> Result<bool, DaemonError> {
        if self.session.on_grace_tick(now_ms) {
            self.end_session_and_restore()?;
            return Ok(true);
        }
        Ok(false)
    }

    fn restore_desktop_and_stop_media(&mut self) -> Result<(), DaemonError> {
        for act in self.input.release_all() {
            let _ = self.inject_current_action(&act);
        }
        self.active_rect = None;
        self.capturing_desktop = false;
        self.lock_view = false;
        self.locked_since_capture = false;
        if let Some(pair) = &mut self.window_pair {
            pair.focused = None;
            // Never resume global input while a pair may still be streaming.
            self.bridge.stop_media()?;
        } else {
            let _ = self.bridge.stop_media();
        }
        {
            let mut ledger = self.ledger.lock().unwrap();
            if let Some(did) = self.active_virtual_display {
                ledger.ensure_virtual_display_tracked(did)?;
            }
            Self::run_startup_recovery(&mut ledger, self.bridge.as_ref())?;
        }
        self.active_virtual_display = None;
        self.virtual_display_plan = None;
        self.active_window = None;
        self.window_pair = None;
        Ok(())
    }

    fn restore_physical_display(&mut self) -> Result<(), DaemonError> {
        self.require_permissions()?;
        if self.bridge.captures_windows() {
            return Err(DaemonError::Bridge(
                "physical display capture is unavailable".into(),
            ));
        }
        if !self.session.can_inject_input() {
            return Err(DaemonError::SessionLocked);
        }
        self.show_physical_display(self.last_viewport.is_some())?;
        if let Some((_, viewport)) = &mut self.last_viewport {
            viewport.virtual_display = false;
        }
        Ok(())
    }

    fn show_physical_display(&mut self, same_peer: bool) -> Result<(), DaemonError> {
        if self.active_virtual_display.is_some() || self.window_pair.is_some() {
            self.restore_desktop_and_stop_media()?;
        }
        let previous = self.active_rect.take();
        let bounds = self.bridge.display_bounds(0)?;
        if same_peer && previous == Some(bounds) {
            self.active_rect = Some(bounds);
            return Ok(());
        }
        let (width, height) = physical_capture_size(bounds);
        self.capturing_desktop = false;
        self.bridge.start_media(0, width, height)?;
        self.capturing_desktop = true;
        self.active_rect = Some(bounds);
        Ok(())
    }

    pub fn end_session_and_restore(&mut self) -> Result<(), DaemonError> {
        // Direct teardown can skip the reconnect grace period. Close input
        // even if restoring a window or stopping the old bridge fails.
        self.session.end();
        self.active_controller_id = None;
        self.last_viewport = None;
        self.lift_privacy_screen();
        self.privacy_off_unsaid = None;
        self.typed_since_unlocked = false;
        self.restore_desktop_and_stop_media()?;
        self.active_rect = if self.bridge.captures_windows() {
            None
        } else {
            self.bridge.display_bounds(0).ok()
        };
        Ok(())
    }

    /// The windows a controller is told of when it connects or switches: none of what is behind a
    /// lock screen.
    pub(crate) fn visible_windows(&mut self) -> Option<Vec<WindowSummary>> {
        if matches!(self.session.state(), SessionState::Locked { .. }) {
            return Some(Vec::new());
        }
        self.list_window_summaries().ok()
    }

    pub fn list_window_summaries(&mut self) -> Result<Vec<WindowSummary>, DaemonError> {
        let mut windows = self.bridge.list_windows(self.active_virtual_display)?;
        let mut restored_any = false;
        // Keep deferred records until both the frame and font have been restored.
        {
            let mut ledger = self.ledger.lock().unwrap();
            for w in &windows {
                let Some(deferred) = ledger.find_deferred_window_by_identity(w.pid, w.window_id)?
                else {
                    continue;
                };
                if matches!(self.bridge.restore_window(&deferred), Ok(true))
                    && (deferred.font_delta == 0
                        || self
                            .bridge
                            .undo_font(deferred.pid, deferred.window_id, -deferred.font_delta)
                            .is_ok())
                {
                    ledger.mark_deferred_window_restored(&deferred.id)?;
                    restored_any = true;
                }
            }
        }
        if restored_any {
            windows = self.bridge.list_windows(self.active_virtual_display)?;
        }
        Ok(windows
            .into_iter()
            .map(|w| WindowSummary {
                window_id: w.window_id,
                pid: w.pid,
                app_name: w.app_name,
                title: w.title,
                is_on_virtual_display: w.is_on_virtual_display,
            })
            .collect())
    }
}

/// Reads the permissions. macOS can take a second to answer, so this leaves the lock free that
/// remote input needs.
pub(crate) fn read_permissions(
    daemon: &Mutex<HostDaemon>,
) -> Result<BridgePermissions, DaemonError> {
    let bridge = Arc::clone(&daemon.lock().unwrap().bridge);
    let status = bridge.check_session_status();
    daemon.lock().unwrap().apply_pairing_status(&status);
    status.map(|(permissions, _)| permissions)
}

/// [`HostDaemon::poll_lock_state`] that leaves the lock free in the same way.
pub(crate) async fn poll_lock_state(
    daemon: &Mutex<HostDaemon>,
) -> Result<Option<ControlMessage>, DaemonError> {
    let mut attempts = 0;
    loop {
        let (bridge, generation) = {
            let mut d = daemon.lock().unwrap();
            if !d.needs_status() {
                return Ok(None);
            }
            (Arc::clone(&d.bridge), d.peer_generation)
        };
        let status = tokio::task::spawn_blocking(move || bridge.check_session_status())
            .await
            .unwrap_or_else(|e| Err(DaemonError::Bridge(e.to_string())));
        let result = {
            let mut d = daemon.lock().unwrap();
            if !d.is_current_peer(generation) || !d.needs_status() {
                return Ok(None);
            }
            d.apply_status(status)
        };
        attempts += 1;
        // Capture may have started after the first query. Check once more without holding the input lock.
        if attempts == 2 || !matches!(result, Err(DaemonError::CaptureStopped)) {
            return result;
        }
    }
}
