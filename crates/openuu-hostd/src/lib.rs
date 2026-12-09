pub mod bridge_ipc;
pub mod runtime;
pub mod webrtc_peer;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use openuu_core::auth::{HostIdentity, PairingToken};
use openuu_core::input::{DisplayRect, InjectedAction, InputStateTracker};
use openuu_core::ledger::{
    LedgerError, LedgerStore, PlacedWindowRecord, RecoveryStep, SavedDisplayModeRecord,
};
use openuu_core::protocol::{
    ControlMessage, DevicePlatform, PointerMessage, ViewportSpec, WindowSummary,
};
use openuu_core::session::{SessionDirective, SessionMachine, SessionState};
use openuu_core::virtual_display::{DisplayModePlan, compute_mode_plan};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::watch;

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

pub trait SystemBridge: Send + Sync {
    fn check_permissions(&self) -> Result<BridgePermissions, DaemonError>;
    fn list_display_modes(&self) -> Result<Vec<SavedDisplayModeRecord>, DaemonError>;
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
    fn start_media(&self, display_id: u32, width: u32, height: u32) -> Result<(), DaemonError>;
    fn reconfigure_media(
        &self,
        display_id: u32,
        width: u32,
        height: u32,
    ) -> Result<(), DaemonError>;
    fn stop_media(&self) -> Result<(), DaemonError>;
    fn request_keyframe(&self) -> Result<(), DaemonError>;
    fn set_clipboard(&self, text: &str) -> Result<(), DaemonError>;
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

fn current_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub struct HostDaemon {
    pub ledger: Arc<Mutex<LedgerStore>>,
    pub identity: HostIdentity,
    pub session: SessionMachine,
    pub input: InputStateTracker,
    pub bridge: Arc<dyn SystemBridge>,
    pub active_virtual_display: Option<u32>,
    pub active_rect: Option<DisplayRect>,
    pub active_controller_id: Option<String>,
    pub current_pairing: Option<PairingToken>,
    pub session_abort_notify: Arc<EventSignal>,
    pub account_reload_notify: Arc<EventSignal>,
    pub audio_enabled: Arc<AtomicBool>,
}

impl HostDaemon {
    pub fn new(ledger: LedgerStore, identity: HostIdentity, bridge: Arc<dyn SystemBridge>) -> Self {
        Self {
            ledger: Arc::new(Mutex::new(ledger)),
            identity,
            session: SessionMachine::new(),
            input: InputStateTracker::new(),
            bridge,
            active_virtual_display: None,
            active_rect: None,
            active_controller_id: None,
            current_pairing: None,
            session_abort_notify: Arc::new(EventSignal::new()),
            account_reload_notify: Arc::new(EventSignal::new()),
            audio_enabled: Arc::new(AtomicBool::new(true)),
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
        for step in plan {
            match step {
                RecoveryStep::UndoFontDelta {
                    pid,
                    window_id,
                    steps,
                } => {
                    let _ = bridge.undo_font(pid, window_id, steps);
                    executed += 1;
                }
                RecoveryStep::RestoreWindowFrame(record) => {
                    let restored = bridge.restore_window(&record)?;
                    if restored {
                        ledger.mark_window_restored(&record.id)?;
                    } else {
                        ledger.defer_missing_window(&record, now_unix)?;
                    }
                    executed += 1;
                }
                RecoveryStep::RestoreDisplayMode(mode) => {
                    let _ = bridge.restore_display_mode(&mode)?;
                    ledger.clear_saved_display_mode(mode.display_id)?;
                    executed += 1;
                }
                RecoveryStep::RetireVirtualDisplay { screen_id } => {
                    let _ = bridge.retire_virtual_display(screen_id)?;
                    executed += 1;
                }
            }
        }
        Ok(executed)
    }

    fn require_permissions(&self) -> Result<(), DaemonError> {
        let perms = self.bridge.check_permissions()?;
        if !perms.screen_recording {
            return Err(DaemonError::PermissionDenied("screen_recording".into()));
        }
        if !perms.accessibility {
            return Err(DaemonError::PermissionDenied("accessibility".into()));
        }
        if perms.screen_locked {
            return Err(DaemonError::SessionLocked);
        }
        Ok(())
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
        self.require_permissions()?;

        let is_takeover = !matches!(
            self.session.state(),
            SessionState::Idle | SessionState::Ended | SessionState::GracePeriod { .. }
        ) && self.active_controller_id.as_deref() != Some(device_id.as_str());

        let directive = if is_takeover {
            for act in self.input.release_all() {
                self.bridge.inject_action(&act)?;
            }
            self.session.on_takeover(device_id.clone())
        } else {
            self.session.begin_connect(device_id.clone(), now_ms)
        };
        self.active_controller_id = Some(device_id);

        if viewport.virtual_display {
            let plan = compute_mode_plan(&viewport, platform, None)
                .map_err(|e| DaemonError::InvalidViewport(e.to_string()))?;
            let mode = plan.modes_ascending.first().copied();
            let (ew, eh) = mode
                .map(|m| (m.width * 2, m.height * 2))
                .unwrap_or((1080, 1900));
            if let Some(did) = self.active_virtual_display {
                self.bridge.reshape_virtual_display(did, &plan)?;
                self.active_rect = Some(self.bridge.display_bounds(did)?);
                self.bridge.reconfigure_media(did, ew, eh)?;
            } else {
                let did = self
                    .bridge
                    .create_virtual_display(&plan, "openuu Display")?;
                self.active_virtual_display = Some(did);
                self.active_rect = Some(self.bridge.display_bounds(did)?);
                self.bridge.start_media(did, ew, eh)?;
            }
        } else {
            let bounds = self.bridge.display_bounds(0)?;
            let pw = (bounds.width.round() as u32).max(2) * 2;
            let ph = (bounds.height.round() as u32).max(2) * 2;
            self.active_rect = Some(bounds);
            self.bridge.start_media(0, pw, ph)?;
        }

        Ok(directive)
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
        let screen_id = self
            .active_virtual_display
            .ok_or_else(|| DaemonError::Bridge("no active virtual display".into()))?;
        let windows = self.bridge.list_windows(self.active_virtual_display)?;
        let win = windows
            .into_iter()
            .find(|w| w.window_id == window_id)
            .ok_or(DaemonError::WindowNotFound(window_id))?;
        let modes = self.bridge.list_display_modes()?;
        let ts = if now_unix > 0 {
            now_unix
        } else {
            current_unix_secs()
        };
        let record = PlacedWindowRecord {
            id: format!("win-{window_id}"),
            screen_id,
            pid: win.pid,
            window_id,
            orig_x: win.x,
            orig_y: win.y,
            orig_w: win.width,
            orig_h: win.height,
            was_fullscreen: win.was_fullscreen,
            was_minimized: win.was_minimized,
            font_delta: font_delta as i32,
            updated_at: ts,
        };
        {
            let mut ledger = self.ledger.lock().unwrap();
            ledger.record_window_placement_atomic(screen_id, &record, &modes)?;
        }
        let moved =
            self.bridge
                .move_window(win.pid, window_id, screen_id, 28.0, font_delta as i32)?;
        if !moved {
            return Err(DaemonError::Bridge(
                "failed to move window to virtual display".into(),
            ));
        }
        Ok(())
    }

    pub fn handle_control_message(&mut self, msg: &ControlMessage) -> Result<(), DaemonError> {
        match msg {
            ControlMessage::SwitchWindow {
                window_id,
                font_delta,
            } => self.handle_switch_window(*window_id, *font_delta, current_unix_secs()),
            ControlMessage::RestorePhysicalDisplay { .. } => self.end_session_and_restore(),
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
            ControlMessage::MouseButton { .. }
            | ControlMessage::KeyEvent { .. }
            | ControlMessage::TextCommit { .. } => {
                if !self.session.can_inject_input() {
                    return Ok(());
                }
                let target = self
                    .active_rect
                    .ok_or_else(|| DaemonError::Bridge("no active display bounds".into()))?;
                if let Some(action) = self
                    .input
                    .apply_control(msg, &target)
                    .map_err(|e| DaemonError::Bridge(e.to_string()))?
                {
                    self.bridge.inject_action(&action)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    pub fn handle_pointer_message(&mut self, msg: &PointerMessage) -> Result<(), DaemonError> {
        if !self.session.can_inject_input() {
            return Ok(());
        }
        let target = self
            .active_rect
            .ok_or_else(|| DaemonError::Bridge("no active display bounds".into()))?;
        let action = self
            .input
            .apply_pointer(msg, &target)
            .map_err(|e| DaemonError::Bridge(e.to_string()))?;
        self.bridge.inject_action(&action)
    }

    pub fn poll_lock_state(&mut self) -> Result<Option<ControlMessage>, DaemonError> {
        let perms = self.bridge.check_permissions()?;
        let changed = self.session.on_host_lock_changed(perms.screen_locked);
        if matches!(
            changed,
            Some(ControlMessage::SessionLocked { locked: true })
        ) {
            for act in self.input.release_all() {
                let _ = self.bridge.inject_action(&act);
            }
        }
        Ok(changed)
    }

    pub fn on_peer_disconnected(&mut self, now_ms: u64) -> Result<(), DaemonError> {
        for act in self.input.release_all() {
            let _ = self.bridge.inject_action(&act);
        }
        self.session.on_disconnect(now_ms);
        Ok(())
    }

    pub fn tick_grace(&mut self, now_ms: u64) -> Result<bool, DaemonError> {
        if self.session.on_grace_tick(now_ms) {
            self.end_session_and_restore()?;
            return Ok(true);
        }
        Ok(false)
    }

    pub fn end_session_and_restore(&mut self) -> Result<(), DaemonError> {
        for act in self.input.release_all() {
            let _ = self.bridge.inject_action(&act);
        }
        let _ = self.bridge.stop_media();
        {
            let mut ledger = self.ledger.lock().unwrap();
            Self::run_startup_recovery(&mut ledger, self.bridge.as_ref())?;
        }
        if let Some(did) = self.active_virtual_display.take() {
            let _ = self.bridge.retire_virtual_display(did);
        }
        self.active_controller_id = None;
        if let Ok(main_bounds) = self.bridge.display_bounds(0) {
            self.active_rect = Some(main_bounds);
        } else {
            self.active_rect = None;
        }
        Ok(())
    }

    pub fn list_window_summaries(&mut self) -> Result<Vec<WindowSummary>, DaemonError> {
        let windows = self.bridge.list_windows(self.active_virtual_display)?;
        // Check if any previously closed window reopened with matching size and restore it.
        {
            let mut ledger = self.ledger.lock().unwrap();
            for w in &windows {
                if let Ok(Some(mut deferred)) =
                    ledger.take_matching_deferred_window(w.pid, w.width, w.height)
                {
                    deferred.window_id = w.window_id;
                    let _ = self.bridge.restore_window(&deferred);
                }
            }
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
