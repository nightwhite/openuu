mod common;

use std::sync::{Arc, Mutex};

use openuu_core::auth::HostIdentity;
use openuu_core::input::DisplayRect;
use openuu_core::ledger::{LedgerStore, PlacedWindowRecord, SavedDisplayModeRecord};
use openuu_core::protocol::{
    AppSummary, ControlMessage, DevicePlatform, KeyAction, MouseButtonKind, Orientation,
    PairAction, PairWindow, PointerMessage, VideoMode, ViewportSpec,
};
use openuu_core::session::{ConnectionPath, SessionDirective, SessionState};
use openuu_core::virtual_display::DisplayModePlan;
use openuu_hostd::{BridgePermissions, DaemonError, HostDaemon, SystemBridge, WindowSnapshot};

struct MockBridge {
    permissions: Mutex<BridgePermissions>,
    permission_checks: std::sync::atomic::AtomicUsize,
    desktop_active: Mutex<Option<bool>>,
    calls: Mutex<Vec<String>>,
    pointer: Mutex<bool>,
    /// Whether each start of the desktop picture included the pointer.
    captured_pointer: Mutex<Vec<bool>>,
    windows: Mutex<Vec<WindowSnapshot>>,
    virtual_rect: Mutex<DisplayRect>,
    minimum_window_size: Mutex<(f64, f64)>,
    reshape_ok: Mutex<bool>,
    move_ok: Mutex<bool>,
    move_error: Mutex<bool>,
    retire_ok: Mutex<bool>,
    restore_mode_ok: Mutex<bool>,
    start_ok: Mutex<bool>,
    modes: Vec<SavedDisplayModeRecord>,
    restore_window_ok: Mutex<bool>,
    undo_font_ok: Mutex<bool>,
    window_capture: Mutex<bool>,
    window_capture_ok: Mutex<bool>,
    lock_screen: Mutex<bool>,
    privacy_ok: Mutex<bool>,
    privacy_dropped: Mutex<bool>,
    pair_stopped: Mutex<bool>,
}

impl MockBridge {
    fn new(permissions: BridgePermissions) -> Self {
        Self {
            permissions: Mutex::new(permissions),
            permission_checks: Default::default(),
            desktop_active: Mutex::new(None),
            calls: Mutex::new(Vec::new()),
            pointer: Mutex::new(true),
            captured_pointer: Mutex::default(),
            windows: Mutex::new(vec![WindowSnapshot {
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
            }]),
            virtual_rect: Mutex::new(DisplayRect {
                x: 2560.0,
                y: 0.0,
                width: 540.0,
                height: 1173.0,
            }),
            minimum_window_size: Mutex::new((0.0, 0.0)),
            reshape_ok: Mutex::new(true),
            move_ok: Mutex::new(true),
            move_error: Mutex::new(false),
            retire_ok: Mutex::new(true),
            restore_mode_ok: Mutex::new(true),
            start_ok: Mutex::new(true),
            modes: vec![SavedDisplayModeRecord {
                display_id: 1,
                mode_json: r#"{"width":2560,"height":1440}"#.into(),
                saved_at: 1000,
            }],
            restore_window_ok: Mutex::new(true),
            undo_font_ok: Mutex::new(true),
            window_capture: Mutex::new(false),
            window_capture_ok: Mutex::new(true),
            lock_screen: Mutex::new(false),
            privacy_ok: Mutex::new(true),
            privacy_dropped: Mutex::new(false),
            pair_stopped: Mutex::new(false),
        }
    }

    fn log(&self, entry: impl Into<String>) {
        self.calls.lock().unwrap().push(entry.into());
    }
}

impl MockBridge {
    fn capture_pointer(&self) {
        let visible = *self.pointer.lock().unwrap();
        self.captured_pointer.lock().unwrap().push(visible);
    }
}

impl SystemBridge for MockBridge {
    fn check_permissions(&self) -> Result<BridgePermissions, DaemonError> {
        self.permission_checks
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(*self.permissions.lock().unwrap())
    }

    fn check_session_status(&self) -> Result<(BridgePermissions, Option<bool>), DaemonError> {
        Ok((
            self.check_permissions()?,
            *self.desktop_active.lock().unwrap(),
        ))
    }

    fn pair_stopped_by_user(&self) -> bool {
        *self.pair_stopped.lock().unwrap()
    }

    fn list_display_modes(&self) -> Result<Vec<SavedDisplayModeRecord>, DaemonError> {
        Ok(self.modes.clone())
    }

    fn list_apps(&self) -> Result<Vec<AppSummary>, DaemonError> {
        self.log("list_apps");
        Ok(vec![AppSummary {
            app_id: "org.example.Safari".into(),
            name: "Safari".into(),
            running: true,
        }])
    }

    fn launch_app(&self, app_id: &str) -> Result<i32, DaemonError> {
        self.log(format!("launch_app:{app_id}"));
        if app_id == "org.example.Safari" {
            Ok(500)
        } else {
            Err(DaemonError::Bridge("application not found".into()))
        }
    }

    fn list_windows(
        &self,
        _virtual_display_id: Option<u32>,
    ) -> Result<Vec<WindowSnapshot>, DaemonError> {
        Ok(self.windows.lock().unwrap().clone())
    }

    fn display_bounds(&self, display_id: u32) -> Result<DisplayRect, DaemonError> {
        Ok(if display_id == 99 {
            *self.virtual_rect.lock().unwrap()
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
        let mut rect = self.virtual_rect.lock().unwrap();
        rect.width = f64::from(plan.base_width);
        rect.height = (rect.width * plan.ratio).round();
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
        if !*self.reshape_ok.lock().unwrap() {
            return Err(DaemonError::Bridge("reshape failed".into()));
        }
        let mut rect = self.virtual_rect.lock().unwrap();
        rect.width = f64::from(plan.base_width);
        rect.height = (rect.width * plan.ratio).round();
        Ok(())
    }

    fn move_window(
        &self,
        pid: i32,
        window_id: u32,
        display_id: u32,
        bottom_inset: f64,
        font_steps: i32,
    ) -> Result<bool, DaemonError> {
        self.log(format!(
            "move_window:{pid}:{window_id}:{display_id}:{font_steps}"
        ));
        if *self.move_error.lock().unwrap() {
            return Err(DaemonError::Bridge("move outcome unknown".into()));
        }
        if !*self.move_ok.lock().unwrap() {
            return Ok(false);
        }
        let rect = self.display_bounds(display_id)?;
        let minimum = *self.minimum_window_size.lock().unwrap();
        if let Some(window) = self
            .windows
            .lock()
            .unwrap()
            .iter_mut()
            .find(|window| window.pid == pid && window.window_id == window_id)
        {
            window.x = rect.x;
            window.y = rect.y + 24.0;
            window.width = rect.width.max(minimum.0);
            window.height = (rect.height - 24.0 - bottom_inset).max(minimum.1);
            window.is_on_virtual_display =
                window.width <= rect.width && window.height <= rect.height - 24.0;
        }
        Ok(true)
    }

    fn undo_font(&self, pid: i32, window_id: u32, steps: i32) -> Result<(), DaemonError> {
        self.log(format!("undo_font:{pid}:{window_id}:{steps}"));
        if *self.undo_font_ok.lock().unwrap() {
            Ok(())
        } else {
            Err(DaemonError::Bridge("window unavailable".into()))
        }
    }

    fn restore_window(&self, record: &PlacedWindowRecord) -> Result<bool, DaemonError> {
        self.log(format!("restore_window:{}", record.window_id));
        let ok = *self.restore_window_ok.lock().unwrap();
        if ok {
            let mut windows = self.windows.lock().unwrap();
            if let Some(window) = windows
                .iter_mut()
                .find(|window| window.pid == record.pid && window.window_id == record.window_id)
            {
                window.x = record.orig_x;
                window.y = record.orig_y;
                window.width = record.orig_w;
                window.height = record.orig_h;
                window.is_on_virtual_display = false;
            }
        }
        Ok(ok)
    }

    fn restore_display_mode(&self, mode: &SavedDisplayModeRecord) -> Result<bool, DaemonError> {
        self.log(format!("restore_display_mode:{}", mode.display_id));
        Ok(*self.restore_mode_ok.lock().unwrap())
    }

    fn retire_virtual_display(&self, screen_id: u32) -> Result<bool, DaemonError> {
        self.log(format!("retire_virtual_display:{screen_id}"));
        Ok(*self.retire_ok.lock().unwrap())
    }

    fn inject_action(
        &self,
        action: &openuu_core::input::InjectedAction,
    ) -> Result<(), DaemonError> {
        self.log(format!("inject:{action:?}"));
        Ok(())
    }

    fn captures_windows(&self) -> bool {
        *self.window_capture.lock().unwrap()
    }

    fn shows_lock_screen(&self) -> bool {
        *self.lock_screen.lock().unwrap()
    }

    fn privacy_screen_dropped(&self) -> bool {
        *self.privacy_dropped.lock().unwrap()
    }

    fn set_privacy_screen(&self, enabled: bool) -> Result<bool, DaemonError> {
        self.log(format!("privacy:{enabled}"));
        if *self.privacy_ok.lock().unwrap() {
            Ok(enabled)
        } else {
            Err(DaemonError::Bridge(
                "the desktop picture cannot leave it out".into(),
            ))
        }
    }

    fn start_window_pair(
        &self,
        display: u32,
        windows: &[PairWindow; 2],
    ) -> Result<(), DaemonError> {
        self.log(format!(
            "start_pair:{display}:{}:{}",
            windows[0].window_id, windows[1].window_id
        ));
        if !*self.window_capture_ok.lock().unwrap() {
            return Err(DaemonError::Bridge("second stream failed".into()));
        }
        Ok(())
    }

    fn pair_input(&self, window: &PairWindow, action: &PairAction) -> Result<(), DaemonError> {
        self.log(format!(
            "pair_input:{}:{}:{action:?}",
            window.pid, window.window_id
        ));
        Ok(())
    }

    fn start_window_media(&self, pid: i32, window_id: u32) -> Result<(), DaemonError> {
        self.log(format!("start_window_media:{pid}:{window_id}"));
        if *self.window_capture_ok.lock().unwrap() {
            Ok(())
        } else {
            Err(DaemonError::Bridge("window capture failed".into()))
        }
    }

    fn inject_window_action(
        &self,
        pid: i32,
        window_id: u32,
        action: &openuu_core::input::InjectedAction,
    ) -> Result<(), DaemonError> {
        self.log(format!("window_input:{pid}:{window_id}:{action:?}"));
        Ok(())
    }

    fn start_media(&self, display_id: u32, width: u32, height: u32) -> Result<(), DaemonError> {
        self.log(format!("start_media:{display_id}:{width}x{height}"));
        if !*self.start_ok.lock().unwrap() {
            return Err(DaemonError::Bridge("the capture did not start".into()));
        }
        self.capture_pointer();
        Ok(())
    }

    fn show_pointer(&self, visible: bool) -> Result<(), DaemonError> {
        *self.pointer.lock().unwrap() = visible;
        Ok(())
    }

    fn set_video_mode(&self, mode: VideoMode) -> Result<(), DaemonError> {
        self.log(format!("video_mode:{mode:?}"));
        Ok(())
    }

    fn reconfigure_media(
        &self,
        display_id: u32,
        width: u32,
        height: u32,
    ) -> Result<(), DaemonError> {
        self.log(format!("reconfigure_media:{display_id}:{width}x{height}"));
        self.capture_pointer();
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
fn failed_virtual_display_retirement_remains_retryable_without_any_window() {
    let (mut daemon, bridge) = phone_session_with_two_windows();
    *bridge.retire_ok.lock().unwrap() = false;
    // A display that cannot be retired must not keep the daemon from
    // serving; the step stays on record so it is retried.
    daemon.end_session_and_restore().unwrap();
    // The session is over, so the daemon no longer owns the display; the
    // retirement stays on record and is retried from there.
    assert_eq!(daemon.active_virtual_display, None);
    assert!(
        daemon
            .ledger
            .lock()
            .unwrap()
            .build_recovery_plan()
            .unwrap()
            .iter()
            .any(|step| matches!(
                step,
                openuu_core::ledger::RecoveryStep::RetireVirtualDisplay { screen_id: 99 }
            ))
    );

    *bridge.retire_ok.lock().unwrap() = true;
    daemon.end_session_and_restore().unwrap();
    assert_eq!(daemon.active_virtual_display, None);
    assert!(
        daemon
            .ledger
            .lock()
            .unwrap()
            .build_recovery_plan()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        bridge
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| *call == "retire_virtual_display:99")
            .count(),
        2
    );
}

#[test]
fn failed_physical_mode_restore_does_not_repeat_successful_retirement() {
    let (mut daemon, bridge) = phone_session_with_two_windows();
    daemon.handle_switch_window(101, 0, 2_000).unwrap();
    *bridge.restore_mode_ok.lock().unwrap() = false;
    // A mode that cannot be restored must not keep the daemon from serving.
    daemon.end_session_and_restore().unwrap();
    let plan = daemon.ledger.lock().unwrap().build_recovery_plan().unwrap();
    assert!(plan.iter().any(|step| matches!(
        step, openuu_core::ledger::RecoveryStep::RestoreDisplayMode(mode) if mode.display_id == 1
    )));
    assert!(!plan.iter().any(|step| matches!(
        step,
        openuu_core::ledger::RecoveryStep::RetireVirtualDisplay { .. }
    )));

    *bridge.restore_mode_ok.lock().unwrap() = true;
    daemon.end_session_and_restore().unwrap();
    assert!(
        daemon
            .ledger
            .lock()
            .unwrap()
            .build_recovery_plan()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        bridge
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| *call == "retire_virtual_display:99")
            .count(),
        1
    );
}

#[test]
fn recovery_keeps_a_window_record_if_font_restoration_fails() {
    let (mut daemon, bridge) = phone_session_with_two_windows();
    daemon.handle_switch_window(101, 2, 2_000).unwrap();
    *bridge.undo_font_ok.lock().unwrap() = false;
    {
        let mut ledger = daemon.ledger.lock().unwrap();
        HostDaemon::run_startup_recovery(&mut ledger, bridge.as_ref()).unwrap();
        assert!(ledger.build_recovery_plan().unwrap().iter().any(|step| matches!(
            step,
            openuu_core::ledger::RecoveryStep::RestoreWindowFrame(record) if record.window_id == 101
        )));
    }
    *bridge.undo_font_ok.lock().unwrap() = true;
    {
        let mut ledger = daemon.ledger.lock().unwrap();
        HostDaemon::run_startup_recovery(&mut ledger, bridge.as_ref()).unwrap();
        assert!(ledger.build_recovery_plan().unwrap().is_empty());
    }
}

#[test]
fn recovery_does_not_repeat_font_undo_after_a_frame_failure() {
    let (mut daemon, bridge) = phone_session_with_two_windows();
    daemon.handle_switch_window(101, 2, 2_000).unwrap();
    *bridge.restore_window_ok.lock().unwrap() = false;
    {
        let mut ledger = daemon.ledger.lock().unwrap();
        HostDaemon::run_startup_recovery(&mut ledger, bridge.as_ref()).unwrap();
    }
    *bridge.restore_window_ok.lock().unwrap() = true;
    daemon.list_window_summaries().unwrap();
    let calls = bridge.calls.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .filter(|call| *call == "undo_font:500:101:-2")
            .count(),
        1
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| *call == "restore_window:101")
            .count(),
        2
    );
}

#[test]
fn refuses_handshake_and_window_move_if_permissions_missing() {
    for (screen_recording, accessibility, missing) in [
        (false, true, "screen_recording"),
        (true, false, "accessibility"),
        (false, false, "screen_recording"),
    ] {
        let store = LedgerStore::open_in_memory().unwrap();
        let bridge = Arc::new(MockBridge::new(BridgePermissions {
            screen_recording,
            accessibility,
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
        assert!(matches!(res, Err(DaemonError::PermissionDenied(name)) if name == missing));
        assert!(bridge.calls.lock().unwrap().is_empty());
    }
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
            clicks: None,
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
fn a_picture_mode_said_again_does_not_start_the_capture_over() {
    let bridge = Arc::new(MockBridge::new(BridgePermissions {
        screen_recording: true,
        accessibility: true,
        screen_locked: false,
    }));
    let store = LedgerStore::open_in_memory().unwrap();
    let mut daemon = HostDaemon::new(store, HostIdentity::generate(), bridge.clone());
    let told = || {
        bridge
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.starts_with("video_mode:"))
            .cloned()
            .collect::<Vec<_>>()
    };
    let choose = |daemon: &mut HostDaemon, mode| {
        daemon
            .handle_control_message(&ControlMessage::VideoMode { mode })
            .unwrap();
    };
    daemon.begin_peer().unwrap();
    // Every connection starts on auto.
    choose(&mut daemon, VideoMode::Auto);
    choose(&mut daemon, VideoMode::Sharp);
    choose(&mut daemon, VideoMode::Sharp);
    assert_eq!(told(), ["video_mode:Sharp"]);

    // The next connection starts on auto again, so the same choice is news to it.
    daemon.begin_peer().unwrap();
    choose(&mut daemon, VideoMode::Sharp);
    assert_eq!(told(), ["video_mode:Sharp", "video_mode:Sharp"]);
}

#[test]
fn only_a_mac_controller_gets_a_picture_without_the_pointer() {
    for virtual_display in [false, true] {
        let bridge = Arc::new(MockBridge::new(BridgePermissions {
            screen_recording: true,
            accessibility: true,
            screen_locked: false,
        }));
        let store = LedgerStore::open_in_memory().unwrap();
        let mut daemon = HostDaemon::new(store, HostIdentity::generate(), bridge.clone());
        for (device, platform) in [
            ("mac", DevicePlatform::MacOs),
            ("ipad", DevicePlatform::IpadOs),
            ("mac", DevicePlatform::MacOs),
            ("phone", DevicePlatform::Ios),
        ] {
            let viewport = ViewportSpec {
                width: 2388,
                height: 1668,
                scale: 2.0,
                orientation: Orientation::Landscape,
                virtual_display,
            };
            daemon
                .handle_handshake(device.into(), platform, viewport, 1_000, true)
                .unwrap();
            daemon.session.on_ice_state(false, 1_100, true, false, true);
        }
        let pictures = bridge.captured_pointer.lock().unwrap().clone();
        assert_eq!(pictures, [false, true, false, true], "{virtual_display}");
    }
}

#[test]
fn rotating_a_connected_phone_preserves_the_relay_session() {
    let store = LedgerStore::open_in_memory().unwrap();
    let bridge = Arc::new(MockBridge::new(BridgePermissions {
        screen_recording: true,
        accessibility: true,
        screen_locked: false,
    }));
    let mut daemon = HostDaemon::new(store, HostIdentity::generate(), bridge.clone());
    let mut viewport = ViewportSpec {
        width: 1320,
        height: 2868,
        scale: 3.0,
        orientation: Orientation::Portrait,
        virtual_display: true,
    };
    daemon
        .handle_handshake(
            "iphone-1".into(),
            DevicePlatform::Ios,
            viewport.clone(),
            1_000,
            true,
        )
        .unwrap();
    daemon.session.on_ice_state(false, 1_100, true, true, true);

    viewport.width = 2868;
    viewport.height = 1320;
    viewport.orientation = Orientation::Landscape;
    let directive = daemon
        .handle_handshake(
            "iphone-1".into(),
            DevicePlatform::Ios,
            viewport,
            2_000,
            true,
        )
        .unwrap();
    assert_eq!(directive, SessionDirective::Wait);
    assert!(matches!(
        daemon.session.state(),
        SessionState::Active {
            path: ConnectionPath::Relayed,
            ..
        }
    ));
    assert!(daemon.session.can_inject_input());
    let calls = bridge.calls.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.starts_with("create_virtual_display:"))
            .count(),
        1
    );
    assert!(calls.iter().any(|c| c == "reshape_virtual_display:99:1140"));
    assert!(calls.iter().any(|c| c == "reconfigure_media:99:2280x1050"));
}

#[test]
fn app_catalog_and_launch_require_the_active_unlocked_controller() {
    let store = LedgerStore::open_in_memory().unwrap();
    let bridge = Arc::new(MockBridge::new(BridgePermissions {
        screen_recording: true,
        accessibility: true,
        screen_locked: false,
    }));
    let mut daemon = HostDaemon::new(store, HostIdentity::generate(), bridge.clone());
    assert!(matches!(
        daemon.list_apps_for_controller("iphone-1"),
        Err(DaemonError::Auth(_))
    ));
    let viewport = ViewportSpec {
        width: 1320,
        height: 2868,
        scale: 3.0,
        orientation: Orientation::Portrait,
        virtual_display: true,
    };
    daemon
        .handle_handshake(
            "iphone-1".into(),
            DevicePlatform::Ios,
            viewport.clone(),
            1_000,
            true,
        )
        .unwrap();
    daemon.session.on_ice_state(false, 1_100, true, false, true);

    assert!(matches!(
        daemon.launch_app_for_controller("other-device", "org.example.Safari"),
        Err(DaemonError::Auth(_))
    ));
    assert!(
        !bridge
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.starts_with("launch_app:"))
    );
    let apps = daemon.list_apps_for_controller("iphone-1").unwrap();
    assert_eq!(apps[0].app_id, "org.example.Safari");
    let pid = daemon
        .launch_app_for_controller("iphone-1", &apps[0].app_id)
        .unwrap();
    let windows = daemon.list_windows_for_controller("iphone-1").unwrap();
    assert_eq!(
        windows
            .iter()
            .find(|window| window.pid == pid)
            .map(|window| window.window_id),
        Some(101)
    );
    daemon.handle_switch_window(101, 2, 2_000).unwrap();
    assert!(
        bridge
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c == "move_window:500:101:99:2")
    );

    bridge.permissions.lock().unwrap().screen_locked = true;
    assert!(matches!(
        daemon.list_apps_for_controller("iphone-1"),
        Err(DaemonError::SessionLocked)
    ));
    bridge.permissions.lock().unwrap().screen_locked = false;
    daemon
        .handle_handshake(
            "ipad-2".into(),
            DevicePlatform::IpadOs,
            viewport,
            2_000,
            true,
        )
        .unwrap();
    assert!(matches!(
        daemon.launch_app_for_controller("iphone-1", "org.example.Safari"),
        Err(DaemonError::Auth(_))
    ));
}

fn mac_that_shows_its_lock_screen(locked: bool) -> (HostDaemon, Arc<MockBridge>) {
    let bridge = Arc::new(MockBridge::new(BridgePermissions {
        screen_recording: true,
        accessibility: true,
        screen_locked: locked,
    }));
    *bridge.lock_screen.lock().unwrap() = true;
    let store = LedgerStore::open_in_memory().unwrap();
    let daemon = HostDaemon::new(store, HostIdentity::generate(), bridge.clone());
    (daemon, bridge)
}

fn connect_tablet(daemon: &mut HostDaemon, device: &str, portrait: bool) -> Vec<ControlMessage> {
    let (width, height, orientation) = if portrait {
        (1668, 2388, Orientation::Portrait)
    } else {
        (2388, 1668, Orientation::Landscape)
    };
    let viewport = ViewportSpec {
        width,
        height,
        scale: 2.0,
        orientation,
        virtual_display: true,
    };
    daemon
        .handle_handshake(device.into(), DevicePlatform::IpadOs, viewport, 1_000, true)
        .unwrap();
    daemon.on_peer_ready(1_100)
}

fn calls_starting_with(bridge: &MockBridge, prefix: &str) -> Vec<String> {
    let calls = bridge.calls.lock().unwrap();
    calls
        .iter()
        .filter(|c| c.starts_with(prefix))
        .cloned()
        .collect()
}

const LOCKED: ControlMessage = ControlMessage::SessionLocked {
    locked: true,
    controllable: true,
};
const UNLOCKED: ControlMessage = ControlMessage::SessionLocked {
    locked: false,
    controllable: false,
};

#[test]
fn a_locked_mac_is_controlled_through_its_lock_screen_until_it_is_unlocked() {
    let (mut daemon, bridge) = mac_that_shows_its_lock_screen(true);
    assert_eq!(
        connect_tablet(&mut daemon, "ipad", false),
        [LOCKED, ControlMessage::TakesUnlock]
    );
    // A virtual display is black while the Mac is locked.
    assert_eq!(
        calls_starting_with(&bridge, "start_media:"),
        ["start_media:0:5120x2880"]
    );
    assert!(calls_starting_with(&bridge, "create_virtual_display:").is_empty());

    assert!(daemon.accepts_input());
    daemon
        .handle_control_message(&ControlMessage::TextCommit { text: "pw".into() })
        .unwrap();
    daemon
        .handle_pointer_message(&PointerMessage::MouseMove { x: 0.5, y: 0.5 })
        .unwrap();
    let typed = calls_starting_with(&bridge, "inject:");
    assert_eq!(typed[0], r#"inject:UnicodeText("pw")"#);
    assert!(typed[1].contains("x: 1280.0, y: 720.0"), "{typed:?}");

    // What works on the desktop waits until there is one.
    assert!(daemon.list_apps_for_controller("ipad").is_err());
    daemon
        .handle_control_message(&ControlMessage::ClipboardText { text: "x".into() })
        .unwrap();
    assert!(calls_starting_with(&bridge, "set_clipboard:").is_empty());
    assert_eq!(
        daemon.set_privacy_screen("ipad", true),
        Some(ControlMessage::PrivacyScreen {
            enabled: true,
            at_the_mac: false
        })
    );

    // Turning the tablet keeps the lock screen, and counts once unlocked.
    connect_tablet(&mut daemon, "ipad", true);
    assert_eq!(calls_starting_with(&bridge, "start_media:").len(), 1);
    assert_eq!(daemon.poll_lock_state().unwrap(), None);

    bridge.permissions.lock().unwrap().screen_locked = false;
    assert_eq!(daemon.poll_lock_state().unwrap(), Some(UNLOCKED));
    assert_eq!(
        calls_starting_with(&bridge, "create_virtual_display:").len(),
        1
    );
    assert_eq!(calls_starting_with(&bridge, "start_media:99:").len(), 1);
    assert!(daemon.accepts_input());
}

#[test]
fn locking_a_shared_mac_moves_the_picture_to_its_lock_screen_and_back() {
    let (mut daemon, bridge) = mac_that_shows_its_lock_screen(false);
    assert_eq!(
        connect_tablet(&mut daemon, "ipad", false),
        [ControlMessage::TakesUnlock]
    );
    assert_eq!(calls_starting_with(&bridge, "start_media:99:").len(), 1);

    // The stream of the virtual display can end with the lock: nobody stopped it.
    bridge.permissions.lock().unwrap().screen_locked = true;
    *bridge.desktop_active.lock().unwrap() = Some(false);
    bridge.calls.lock().unwrap().clear();
    assert_eq!(daemon.poll_lock_state().unwrap(), Some(LOCKED));
    assert_eq!(
        calls_starting_with(&bridge, "start_media:"),
        ["start_media:0:5120x2880"]
    );
    assert!(calls_starting_with(&bridge, "retire_virtual_display:").is_empty());
    assert!(calls_starting_with(&bridge, "restore_window:").is_empty());

    // Nor can anyone stop one that ends while locked, so it starts again.
    bridge.calls.lock().unwrap().clear();
    assert_eq!(daemon.poll_lock_state().unwrap(), None);
    assert_eq!(calls_starting_with(&bridge, "start_media:0:").len(), 1);
    *bridge.desktop_active.lock().unwrap() = Some(true);
    bridge.calls.lock().unwrap().clear();
    assert_eq!(daemon.poll_lock_state().unwrap(), None);
    assert!(calls_starting_with(&bridge, "start_media:").is_empty());

    bridge.permissions.lock().unwrap().screen_locked = false;
    assert_eq!(daemon.poll_lock_state().unwrap(), Some(UNLOCKED));
    assert_eq!(
        calls_starting_with(&bridge, "reconfigure_media:99:").len(),
        1
    );
    daemon
        .handle_pointer_message(&PointerMessage::MouseMove { x: 0.0, y: 0.0 })
        .unwrap();
    let moved = calls_starting_with(&bridge, "inject:");
    assert!(
        moved.last().unwrap().contains("x: 2560.0, y: 0.0"),
        "{moved:?}"
    );
}

#[test]
fn a_mac_that_locks_while_its_controller_is_away_keeps_the_session() {
    let (mut daemon, bridge) = mac_that_shows_its_lock_screen(false);
    connect_tablet(&mut daemon, "ipad", false);
    daemon.on_peer_disconnected(2_000).unwrap();
    bridge.permissions.lock().unwrap().screen_locked = true;
    *bridge.desktop_active.lock().unwrap() = Some(false);
    bridge.calls.lock().unwrap().clear();
    assert_eq!(daemon.poll_lock_state().unwrap(), None);
    assert!(calls_starting_with(&bridge, "start_media:").is_empty());

    assert_eq!(
        connect_tablet(&mut daemon, "ipad", false),
        [LOCKED, ControlMessage::TakesUnlock]
    );
    assert_eq!(calls_starting_with(&bridge, "start_media:0:").len(), 1);

    // Another device that takes over is told as much.
    assert_eq!(
        connect_tablet(&mut daemon, "phone", false),
        [LOCKED, ControlMessage::TakesUnlock]
    );
    assert!(daemon.accepts_input());
}

#[test]
fn a_window_pair_on_a_locked_mac_stays_view_only_when_its_screen_is_turned() {
    let (mut d, bridge, targets) = ipad_session();
    *bridge.lock_screen.lock().unwrap() = true;
    d.open_window_pair("ipad", 1, targets).unwrap();
    bridge.permissions.lock().unwrap().screen_locked = true;
    assert_eq!(
        d.poll_lock_state().unwrap(),
        Some(ControlMessage::SessionLocked {
            locked: true,
            controllable: false
        })
    );
    assert_eq!(
        connect_tablet(&mut d, "ipad", true),
        [ControlMessage::TakesUnlock]
    );
    assert!(!d.accepts_input());
    assert_eq!(d.poll_lock_state().unwrap(), None);
}

#[test]
fn only_the_controller_of_an_unlocked_session_shares_the_clipboard() {
    let (mut daemon, bridge) = mac_that_shows_its_lock_screen(false);
    assert!(!daemon.shares_clipboard_with("ipad"));
    connect_tablet(&mut daemon, "ipad", false);
    assert!(daemon.shares_clipboard_with("ipad"));
    assert!(!daemon.shares_clipboard_with("phone"));
    lock(&mut daemon, &bridge, true);
    assert!(!daemon.shares_clipboard_with("ipad"));
    lock(&mut daemon, &bridge, false);
    assert!(daemon.shares_clipboard_with("ipad"));
    daemon.end_session_and_restore().unwrap();
    assert!(!daemon.shares_clipboard_with("ipad"));
}

#[test]
fn the_privacy_screen_lasts_as_long_as_the_session_it_was_asked_in() {
    let (mut daemon, bridge) = mac_that_shows_its_lock_screen(false);
    let on = Some(ControlMessage::PrivacyScreen {
        enabled: true,
        at_the_mac: false,
    });
    connect_tablet(&mut daemon, "ipad", false);
    assert_eq!(daemon.set_privacy_screen("someone-else", true), None);
    assert_eq!(daemon.set_privacy_screen("ipad", true), on);

    // A lost link may be back in a moment: the screens stay dark for it.
    daemon.on_peer_disconnected(2_000).unwrap();
    assert_eq!(calls_starting_with(&bridge, "privacy:"), ["privacy:true"]);
    let ready = connect_tablet(&mut daemon, "ipad", false);
    assert_eq!(
        ready,
        [
            ControlMessage::TakesUnlock,
            ControlMessage::PrivacyScreen {
                enabled: true,
                at_the_mac: false
            }
        ]
    );

    // Another device starts with them lit.
    assert_eq!(
        connect_tablet(&mut daemon, "phone", false),
        [ControlMessage::TakesUnlock]
    );
    assert_eq!(
        calls_starting_with(&bridge, "privacy:").last().unwrap(),
        "privacy:false"
    );

    assert_eq!(daemon.set_privacy_screen("phone", true), on);
    daemon.end_session_and_restore().unwrap();
    assert_eq!(
        calls_starting_with(&bridge, "privacy:").last().unwrap(),
        "privacy:false"
    );

    *bridge.privacy_ok.lock().unwrap() = false;
    connect_tablet(&mut daemon, "phone", false);
    assert_eq!(
        daemon.set_privacy_screen("phone", true),
        Some(ControlMessage::PrivacyScreen {
            enabled: false,
            at_the_mac: false
        })
    );
}

#[test]
fn a_privacy_screen_the_bridge_no_longer_holds_is_put_back_or_reported() {
    let (mut daemon, bridge) = mac_that_shows_its_lock_screen(false);
    connect_tablet(&mut daemon, "ipad", false);
    daemon.set_privacy_screen("ipad", true);
    assert_eq!(daemon.restore_privacy_screen(), None);
    assert_eq!(calls_starting_with(&bridge, "privacy:"), ["privacy:true"]);

    *bridge.privacy_dropped.lock().unwrap() = true;
    assert_eq!(daemon.restore_privacy_screen(), None);
    assert_eq!(
        calls_starting_with(&bridge, "privacy:"),
        ["privacy:true"; 2]
    );

    *bridge.privacy_ok.lock().unwrap() = false;
    assert_eq!(
        daemon.restore_privacy_screen(),
        Some(ControlMessage::PrivacyScreen {
            enabled: false,
            at_the_mac: false
        })
    );
    assert_eq!(daemon.restore_privacy_screen(), None);
}

#[test]
fn a_handshake_that_sees_the_lock_change_first_still_tells_the_controller() {
    let (mut daemon, bridge) = mac_that_shows_its_lock_screen(true);
    connect_tablet(&mut daemon, "ipad", false);
    // Unlocked, and the controller turns its screen before the next status check.
    bridge.permissions.lock().unwrap().screen_locked = false;
    assert_eq!(
        connect_tablet(&mut daemon, "ipad", true),
        [UNLOCKED, ControlMessage::TakesUnlock]
    );
    assert_eq!(daemon.poll_lock_state().unwrap(), None);

    let (mut d, bridge, targets) = ipad_session();
    *bridge.lock_screen.lock().unwrap() = true;
    d.open_window_pair("ipad", 1, targets).unwrap();
    bridge.permissions.lock().unwrap().screen_locked = true;
    assert_eq!(
        connect_tablet(&mut d, "ipad", true),
        [
            ControlMessage::SessionLocked {
                locked: true,
                controllable: false
            },
            ControlMessage::TakesUnlock,
        ]
    );
    assert!(!d.accepts_input());
    assert_eq!(d.poll_lock_state().unwrap(), None);
}

#[test]
fn a_lock_and_unlock_while_its_controller_is_away_end_nothing() {
    let (mut daemon, bridge) = mac_that_shows_its_lock_screen(false);
    connect_tablet(&mut daemon, "ipad", false);
    daemon.on_peer_disconnected(2_000).unwrap();
    // The lock ends the stream of the virtual display, and nobody is there to stop anything.
    bridge.permissions.lock().unwrap().screen_locked = true;
    *bridge.desktop_active.lock().unwrap() = Some(false);
    assert_eq!(daemon.poll_lock_state().unwrap(), None);
    bridge.permissions.lock().unwrap().screen_locked = false;
    bridge.calls.lock().unwrap().clear();
    assert_eq!(daemon.poll_lock_state().unwrap(), None);
    assert_eq!(
        calls_starting_with(&bridge, "reconfigure_media:99:").len(),
        1
    );

    // A stop made after that is a person's.
    *bridge.desktop_active.lock().unwrap() = Some(false);
    assert!(matches!(
        daemon.poll_lock_state(),
        Err(DaemonError::CaptureStopped)
    ));
}

#[test]
fn unlocking_at_the_mac_itself_lights_its_screens_again() {
    let off = Some(ControlMessage::PrivacyScreen {
        enabled: false,
        at_the_mac: true,
    });
    let (mut daemon, bridge) = mac_that_shows_its_lock_screen(false);
    let lock = |daemon: &mut HostDaemon, locked: bool| {
        bridge.permissions.lock().unwrap().screen_locked = locked;
        daemon.poll_lock_state().unwrap();
    };
    connect_tablet(&mut daemon, "ipad", false);
    daemon.set_privacy_screen("ipad", true);

    // The controller types the password: the screens stay black.
    lock(&mut daemon, true);
    daemon
        .handle_control_message(&ControlMessage::TextCommit { text: "pw".into() })
        .unwrap();
    lock(&mut daemon, false);
    assert_eq!(daemon.restore_privacy_screen(), None);
    assert_eq!(calls_starting_with(&bridge, "privacy:"), ["privacy:true"]);

    // Nothing came from the controller, so someone at this Mac did.
    lock(&mut daemon, true);
    daemon
        .handle_pointer_message(&PointerMessage::MouseMove { x: 0.5, y: 0.5 })
        .unwrap();
    lock(&mut daemon, false);
    assert_eq!(daemon.restore_privacy_screen(), off);
    assert_eq!(daemon.restore_privacy_screen(), None);
    assert_eq!(
        calls_starting_with(&bridge, "privacy:"),
        ["privacy:true", "privacy:false"]
    );
}

#[test]
fn screens_that_would_not_light_up_are_tried_again() {
    let (mut daemon, bridge) = mac_that_shows_its_lock_screen(false);
    connect_tablet(&mut daemon, "ipad", false);
    daemon.set_privacy_screen("ipad", true);
    *bridge.privacy_ok.lock().unwrap() = false;
    daemon.end_session_and_restore().unwrap();
    *bridge.privacy_ok.lock().unwrap() = true;
    bridge.calls.lock().unwrap().clear();
    assert_eq!(daemon.restore_privacy_screen(), None);
    assert_eq!(daemon.restore_privacy_screen(), None);
    assert_eq!(calls_starting_with(&bridge, "privacy:"), ["privacy:false"]);
}

/// Has the bridge report the lock, and the daemon read it.
fn lock(daemon: &mut HostDaemon, bridge: &MockBridge, locked: bool) {
    bridge.permissions.lock().unwrap().screen_locked = locked;
    daemon.poll_lock_state().unwrap();
}

#[test]
fn unlocking_at_the_mac_while_its_controller_is_away_lights_its_screens() {
    let (mut daemon, bridge) = mac_that_shows_its_lock_screen(false);
    connect_tablet(&mut daemon, "ipad", false);
    daemon.set_privacy_screen("ipad", true);
    daemon.on_peer_disconnected(2_000).unwrap();
    for locked in [true, false] {
        lock(&mut daemon, &bridge, locked);
        // Nobody is there to hear of it yet.
        assert_eq!(daemon.restore_privacy_screen(), None);
    }
    assert_eq!(
        calls_starting_with(&bridge, "privacy:"),
        ["privacy:true", "privacy:false"]
    );
    assert_eq!(
        connect_tablet(&mut daemon, "ipad", false),
        [
            ControlMessage::TakesUnlock,
            ControlMessage::PrivacyScreen {
                enabled: false,
                at_the_mac: true
            }
        ]
    );
    assert_eq!(daemon.restore_privacy_screen(), None);
}

#[test]
fn input_the_lock_may_have_overtaken_keeps_the_screens_black() {
    let (mut daemon, bridge) = mac_that_shows_its_lock_screen(false);
    connect_tablet(&mut daemon, "ipad", false);
    daemon.set_privacy_screen("ipad", true);
    let password = ControlMessage::TextCommit { text: "pw".into() };
    // The Mac has locked and the password arrives before a status check saw the lock.
    bridge.permissions.lock().unwrap().screen_locked = true;
    daemon.handle_control_message(&password).unwrap();
    daemon.poll_lock_state().unwrap();
    lock(&mut daemon, &bridge, false);
    assert_eq!(daemon.restore_privacy_screen(), None);
    assert_eq!(calls_starting_with(&bridge, "privacy:"), ["privacy:true"]);

    // What was typed before a check saw the Mac unlocked counts for nothing.
    daemon.handle_control_message(&password).unwrap();
    lock(&mut daemon, &bridge, false);
    lock(&mut daemon, &bridge, true);
    lock(&mut daemon, &bridge, false);
    assert_eq!(
        daemon.restore_privacy_screen(),
        Some(ControlMessage::PrivacyScreen {
            enabled: false,
            at_the_mac: true
        })
    );
}

#[test]
fn screens_not_covered_again_for_a_returning_controller_are_blamed_on_nobody() {
    let (mut daemon, bridge) = mac_that_shows_its_lock_screen(false);
    connect_tablet(&mut daemon, "ipad", false);
    daemon.set_privacy_screen("ipad", true);
    daemon.on_peer_disconnected(2_000).unwrap();
    *bridge.privacy_ok.lock().unwrap() = false;
    assert_eq!(
        connect_tablet(&mut daemon, "ipad", false),
        [
            ControlMessage::TakesUnlock,
            ControlMessage::PrivacyScreen {
                enabled: false,
                at_the_mac: false
            }
        ]
    );
}

#[test]
fn screens_that_stay_black_are_not_reported_lit() {
    let (mut daemon, bridge) = mac_that_shows_its_lock_screen(false);
    connect_tablet(&mut daemon, "ipad", false);
    daemon.set_privacy_screen("ipad", true);
    *bridge.privacy_ok.lock().unwrap() = false;
    // Someone unlocks at the Mac, and the bridge fails to light the screens.
    lock(&mut daemon, &bridge, true);
    lock(&mut daemon, &bridge, false);
    assert_eq!(daemon.restore_privacy_screen(), None);
    assert_eq!(
        daemon.set_privacy_screen("ipad", false),
        Some(ControlMessage::PrivacyScreen {
            enabled: true,
            at_the_mac: false
        })
    );
    *bridge.privacy_ok.lock().unwrap() = true;
    assert_eq!(
        daemon.restore_privacy_screen(),
        Some(ControlMessage::PrivacyScreen {
            enabled: false,
            at_the_mac: false
        })
    );
}

#[test]
fn a_bridge_with_no_covers_up_is_not_asked_forever_to_take_them_down() {
    let (mut daemon, bridge) = mac_that_shows_its_lock_screen(false);
    connect_tablet(&mut daemon, "ipad", false);
    *bridge.privacy_ok.lock().unwrap() = false;
    *bridge.privacy_dropped.lock().unwrap() = true;
    daemon.set_privacy_screen("ipad", true);
    bridge.calls.lock().unwrap().clear();
    for _ in 0..3 {
        assert_eq!(daemon.restore_privacy_screen(), None);
    }
    assert_eq!(calls_starting_with(&bridge, "privacy:"), ["privacy:false"]);
}

#[test]
fn what_an_ended_session_typed_keeps_no_later_screens_black() {
    let (mut daemon, bridge) = mac_that_shows_its_lock_screen(false);
    connect_tablet(&mut daemon, "ipad", false);
    daemon
        .handle_control_message(&ControlMessage::TextCommit { text: "hi".into() })
        .unwrap();
    daemon.end_session_and_restore().unwrap();
    // It locks while nobody is connected, and is found locked.
    bridge.permissions.lock().unwrap().screen_locked = true;
    connect_tablet(&mut daemon, "ipad", false);
    daemon.set_privacy_screen("ipad", true);
    lock(&mut daemon, &bridge, false);
    assert_eq!(
        daemon.restore_privacy_screen(),
        Some(ControlMessage::PrivacyScreen {
            enabled: false,
            at_the_mac: true
        })
    );
}

#[test]
fn screens_asked_to_light_are_lit_once_the_bridge_manages() {
    let (mut daemon, bridge) = mac_that_shows_its_lock_screen(false);
    connect_tablet(&mut daemon, "ipad", false);
    daemon.set_privacy_screen("ipad", true);
    *bridge.privacy_ok.lock().unwrap() = false;
    assert_eq!(
        daemon.set_privacy_screen("ipad", false),
        Some(ControlMessage::PrivacyScreen {
            enabled: true,
            at_the_mac: false
        })
    );
    *bridge.privacy_ok.lock().unwrap() = true;
    assert_eq!(
        daemon.restore_privacy_screen(),
        Some(ControlMessage::PrivacyScreen {
            enabled: false,
            at_the_mac: false
        })
    );
    assert_eq!(
        calls_starting_with(&bridge, "privacy:"),
        ["privacy:true", "privacy:false", "privacy:false"]
    );
}

fn phone_session_with_two_windows() -> (HostDaemon, Arc<MockBridge>) {
    let store = LedgerStore::open_in_memory().unwrap();
    let bridge = Arc::new(MockBridge::new(BridgePermissions {
        screen_recording: true,
        accessibility: true,
        screen_locked: false,
    }));
    let mut second = bridge.windows.lock().unwrap()[0].clone();
    second.window_id = 102;
    second.pid = 600;
    second.title = "Second".into();
    bridge.windows.lock().unwrap().push(second);
    let mut daemon = HostDaemon::new(store, HostIdentity::generate(), bridge.clone());
    let viewport = ViewportSpec {
        width: 1320,
        height: 2868,
        scale: 3.0,
        orientation: Orientation::Portrait,
        virtual_display: true,
    };
    daemon
        .handle_handshake(
            "iphone-1".into(),
            DevicePlatform::Ios,
            viewport,
            1_000,
            true,
        )
        .unwrap();
    daemon.session.on_ice_state(false, 1_100, true, false, true);
    (daemon, bridge)
}

fn ipad_session() -> (HostDaemon, Arc<MockBridge>, [PairWindow; 2]) {
    let (mut daemon, bridge) = phone_session_with_two_windows();
    let viewport = ViewportSpec {
        width: 2388,
        height: 1668,
        scale: 2.0,
        orientation: Orientation::Landscape,
        virtual_display: true,
    };
    daemon
        .handle_handshake("ipad".into(), DevicePlatform::IpadOs, viewport, 2000, true)
        .unwrap();
    daemon.session.on_ice_state(false, 2100, true, false, true);
    let first = PairWindow {
        pid: 500,
        window_id: 101,
        width: 590,
        height: 740,
    };
    (
        daemon,
        bridge,
        [
            first,
            PairWindow {
                pid: 600,
                window_id: 102,
                ..first
            },
        ],
    )
}

#[test]
fn ipad_pair_routes_only_confirmed_text_to_the_last_tapped_window() {
    let (mut d, bridge, targets) = ipad_session();
    assert!(d.open_window_pair("another-device", 1, targets).is_err());
    let mut stale = targets;
    stale[1].pid = 501;
    assert!(d.open_window_pair("ipad", 1, stale).is_err());
    d.open_window_pair("ipad", 1, targets).unwrap();
    *bridge.desktop_active.lock().unwrap() = Some(false);
    assert_eq!(d.poll_lock_state().unwrap(), None);
    let tap = PairAction::Tap {
        x: 0.5,
        y: 0.25,
        button: MouseButtonKind::Left,
    };
    let text = PairAction::Text {
        text: "你好".into(),
    };
    assert!(d.handle_pair_input("ipad", 1, 101, &text).is_err());
    d.handle_pair_input("ipad", 1, 101, &tap).unwrap();
    d.handle_pair_input("ipad", 1, 101, &text).unwrap();
    d.handle_pair_input("ipad", 1, 102, &tap).unwrap();
    assert!(d.handle_pair_input("ipad", 1, 101, &text).is_err());
    assert!(d.handle_pair_input("ipad", 2, 102, &text).is_err());
    assert!(d.handle_pair_input("ipad", 1, 103, &tap).is_err());
    assert!(
        d.handle_control_message(&ControlMessage::TextCommit {
            text: "你好".into()
        })
        .is_err()
    );
    assert!(
        d.handle_pointer_message(&PointerMessage::MouseMove { x: 0.2, y: 0.4 })
            .is_err()
    );
    assert!(d.close_window_pair("ipad", 2).is_err());
    d.close_window_pair("ipad", 1).unwrap();
    assert!(d.handle_pair_input("ipad", 1, 102, &text).is_err());
    let calls = bridge.calls.lock().unwrap();
    assert_eq!(calls.iter().filter(|c| c.contains("你好")).count(), 1);
    assert!(
        calls
            .iter()
            .any(|c| c.starts_with("pair_input:500:101:Text"))
    );
    assert!(calls.iter().any(|c| c == "start_pair:99:101:102"));
    for id in [101, 102] {
        assert!(calls.contains(&format!("restore_window:{id}")));
    }
    assert!(d.active_rect.is_some());
}

#[test]
fn ipad_pair_requires_a_fresh_tap_after_unlock_and_stops_during_grace() {
    let (mut d, bridge, targets) = ipad_session();
    d.open_window_pair("ipad", 8, targets).unwrap();
    let tap = PairAction::Tap {
        x: 0.5,
        y: 0.5,
        button: MouseButtonKind::Left,
    };
    d.handle_pair_input("ipad", 8, 101, &tap).unwrap();
    assert!(
        d.launch_app_for_controller("ipad", "org.example.Safari")
            .is_err()
    );
    bridge.permissions.lock().unwrap().screen_locked = true;
    d.poll_lock_state().unwrap();
    bridge.permissions.lock().unwrap().screen_locked = false;
    d.poll_lock_state().unwrap();
    let text = PairAction::Text {
        text: "绝不串窗".into(),
    };
    assert!(d.handle_pair_input("ipad", 8, 101, &text).is_err());
    d.handle_pair_input("ipad", 8, 102, &tap).unwrap();
    d.on_peer_disconnected(3_000).unwrap();
    assert!(d.handle_pair_input("ipad", 8, 102, &text).is_err());
    assert_eq!(
        bridge.calls.lock().unwrap().last().map(String::as_str),
        Some("stop_media")
    );
    assert!(d.tick_grace(60_000).unwrap());
    assert_eq!(d.active_virtual_display, None);
    let calls = bridge.calls.lock().unwrap();
    assert!(!calls.iter().any(|c| c.contains("绝不串窗")));
    for id in [101, 102] {
        assert!(calls.contains(&format!("restore_window:{id}")));
    }
}

#[test]
fn a_pair_the_person_stopped_is_not_cleared_away_by_the_next_peer() {
    let (mut d, bridge, targets) = ipad_session();
    d.open_window_pair("ipad", 6, targets).unwrap();
    // The person stops sharing, and a new offer arrives before any status check.
    *bridge.pair_stopped.lock().unwrap() = true;
    bridge.calls.lock().unwrap().clear();
    d.begin_peer().unwrap();
    let viewport = ViewportSpec {
        width: 2388,
        height: 1668,
        scale: 2.0,
        orientation: Orientation::Landscape,
        virtual_display: true,
    };
    assert!(matches!(
        d.handle_handshake("ipad".into(), DevicePlatform::IpadOs, viewport, 3000, true),
        Err(DaemonError::CaptureStopped)
    ));
    assert!(matches!(
        d.poll_lock_state(),
        Err(DaemonError::CaptureStopped)
    ));
    let calls = bridge.calls.lock().unwrap();
    assert!(
        !calls.iter().any(|c| c.starts_with("start_media")),
        "{calls:?}"
    );
}

#[test]
fn ipad_pair_rolls_back_partial_capture_and_invalidates_on_peer_change() {
    let (mut d, bridge, targets) = ipad_session();
    *bridge.window_capture_ok.lock().unwrap() = false;
    assert!(d.open_window_pair("ipad", 4, targets).is_err());
    for id in [101, 102] {
        assert!(
            bridge
                .calls
                .lock()
                .unwrap()
                .contains(&format!("restore_window:{id}"))
        );
    }
    *bridge.window_capture_ok.lock().unwrap() = true;
    d.open_window_pair("ipad", 5, targets).unwrap();
    bridge.calls.lock().unwrap().clear();
    d.begin_peer().unwrap();
    assert_eq!(
        bridge.calls.lock().unwrap().first().map(String::as_str),
        Some("stop_media")
    );
    assert_eq!(d.active_virtual_display, None);
    assert!(
        d.handle_pair_input(
            "ipad",
            5,
            101,
            &PairAction::Tap {
                x: 0.1,
                y: 0.2,
                button: MouseButtonKind::Left
            }
        )
        .is_err()
    );
    d.end_session_and_restore().unwrap();
    assert!(
        d.ledger
            .lock()
            .unwrap()
            .build_recovery_plan()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn window_capture_routes_input_only_to_the_selected_window() {
    let store = LedgerStore::open_in_memory().unwrap();
    let bridge = Arc::new(MockBridge::new(BridgePermissions {
        screen_recording: true,
        accessibility: true,
        screen_locked: false,
    }));
    *bridge.window_capture.lock().unwrap() = true;
    let mut second = bridge.windows.lock().unwrap()[0].clone();
    second.window_id = 102;
    second.pid = 600;
    bridge.windows.lock().unwrap().push(second);
    let mut daemon = HostDaemon::new(store, HostIdentity::generate(), bridge.clone());
    let viewport = ViewportSpec {
        width: 1320,
        height: 2868,
        scale: 3.0,
        orientation: Orientation::Portrait,
        virtual_display: true,
    };
    daemon
        .handle_handshake("phone".into(), DevicePlatform::Ios, viewport, 1_000, true)
        .unwrap();
    daemon.session.on_ice_state(false, 1_100, true, false, true);
    let pointer = PointerMessage::MouseMove { x: 0.25, y: 0.5 };
    assert!(daemon.handle_pointer_message(&pointer).is_err());
    assert_eq!(daemon.active_virtual_display, None);
    assert!(
        daemon
            .ledger
            .lock()
            .unwrap()
            .build_recovery_plan()
            .unwrap()
            .is_empty()
    );

    daemon.handle_switch_window(101, 0, 2_000).unwrap();
    daemon.handle_pointer_message(&pointer).unwrap();
    daemon
        .handle_control_message(&ControlMessage::MouseButton {
            x: 0.25,
            y: 0.5,
            button: MouseButtonKind::Left,
            action: KeyAction::Down,
            clicks: None,
        })
        .unwrap();
    assert!(bridge.calls.lock().unwrap().iter().any(|call| {
        call == "window_input:500:101:Move { x: 16384.0, y: 32768.0, dragged_button: None }"
    }));

    *bridge.window_capture_ok.lock().unwrap() = false;
    assert!(daemon.handle_switch_window(102, 0, 2_001).is_err());
    assert!(bridge.calls.lock().unwrap().iter().any(|call| {
        call.contains("window_input:500:101:Button") && call.contains("pressed: false")
    }));
    assert!(daemon.handle_pointer_message(&pointer).is_err());
}

#[test]
fn minimum_window_width_expands_the_virtual_display_and_video() {
    let (mut daemon, bridge) = phone_session_with_two_windows();
    *bridge.minimum_window_size.lock().unwrap() = (900.0, 400.0);
    let before = bridge.calls.lock().unwrap().len();

    daemon.handle_switch_window(101, 2, 2_000).unwrap();

    assert_eq!(daemon.active_rect.unwrap().width, 900.0);
    let calls = bridge.calls.lock().unwrap();
    assert_eq!(
        &calls[before..],
        [
            "move_window:500:101:99:2",
            "reshape_virtual_display:99:900",
            "reconfigure_media:99:1800x3910",
            "move_window:500:101:99:0",
        ]
    );
}

#[test]
fn failed_virtual_display_reshape_blocks_input_until_bounds_are_restored() {
    for rotate in [true, false] {
        let (mut daemon, bridge) = phone_session_with_two_windows();
        let pointer = PointerMessage::MouseMove { x: 0.5, y: 0.5 };
        daemon.handle_pointer_message(&pointer).unwrap();
        let injected_before = bridge
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.starts_with("inject:"))
            .count();
        assert_eq!(injected_before, 1);
        *bridge.reshape_ok.lock().unwrap() = false;
        let viewport = ViewportSpec {
            width: 2868,
            height: 1320,
            scale: 3.0,
            orientation: Orientation::Landscape,
            virtual_display: true,
        };

        let result = if rotate {
            daemon
                .handle_handshake(
                    "iphone-1".into(),
                    DevicePlatform::Ios,
                    viewport.clone(),
                    2_000,
                    true,
                )
                .map(|_| ())
        } else {
            *bridge.minimum_window_size.lock().unwrap() = (900.0, 400.0);
            daemon.handle_switch_window(101, 0, 2_000)
        };
        assert!(result.is_err());
        assert!(daemon.active_rect.is_none());
        assert!(daemon.handle_switch_window(102, 0, 2_001).is_err());
        assert!(daemon.active_rect.is_none());
        assert!(daemon.handle_pointer_message(&pointer).is_err());
        assert!(
            daemon
                .handle_control_message(&ControlMessage::MouseButton {
                    x: 0.5,
                    y: 0.5,
                    button: MouseButtonKind::Left,
                    action: KeyAction::Down,
                    clicks: None,
                })
                .is_err()
        );
        assert_eq!(
            bridge
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| call.starts_with("inject:"))
                .count(),
            injected_before
        );

        *bridge.reshape_ok.lock().unwrap() = true;
        daemon
            .handle_handshake(
                "iphone-1".into(),
                DevicePlatform::Ios,
                viewport,
                2_001,
                true,
            )
            .unwrap();
        daemon.handle_pointer_message(&pointer).unwrap();
        assert_eq!(
            bridge
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| call.starts_with("inject:"))
                .count(),
            injected_before + 1
        );
    }
}

#[test]
fn failed_move_rolls_back_only_a_known_unsent_font_adjustment() {
    use openuu_core::ledger::RecoveryStep;

    let (mut daemon, bridge) = phone_session_with_two_windows();
    daemon.handle_switch_window(101, 2, 2_000).unwrap();
    *bridge.move_ok.lock().unwrap() = false;
    assert!(daemon.handle_switch_window(101, -1, 2_001).is_err());
    let plan = daemon.ledger.lock().unwrap().build_recovery_plan().unwrap();
    assert!(plan.iter().any(|step| matches!(
        step,
        RecoveryStep::UndoFontDelta {
            pid: 500,
            window_id: 101,
            steps: -2,
        }
    )));

    *bridge.move_error.lock().unwrap() = true;
    assert!(daemon.handle_switch_window(101, -1, 2_002).is_err());
    let plan = daemon.ledger.lock().unwrap().build_recovery_plan().unwrap();
    assert!(plan.iter().any(|step| matches!(
        step,
        RecoveryStep::UndoFontDelta {
            pid: 500,
            window_id: 101,
            steps: -1,
        }
    )));
}

#[test]
fn rotating_a_phone_refits_the_selected_window() {
    let (mut daemon, bridge) = phone_session_with_two_windows();
    daemon.handle_switch_window(101, 2, 2_000).unwrap();
    let before = bridge.calls.lock().unwrap().len();
    let viewport = ViewportSpec {
        width: 2868,
        height: 1320,
        scale: 3.0,
        orientation: Orientation::Landscape,
        virtual_display: true,
    };

    daemon
        .handle_handshake(
            "iphone-1".into(),
            DevicePlatform::Ios,
            viewport,
            2_001,
            true,
        )
        .unwrap();

    let calls = bridge.calls.lock().unwrap();
    assert_eq!(
        &calls[before..],
        [
            "reshape_virtual_display:99:1140",
            "reconfigure_media:99:2280x1050",
            "move_window:500:101:99:0",
        ]
    );
    let windows = bridge.windows.lock().unwrap();
    assert!(
        windows
            .iter()
            .any(|window| window.window_id == 101 && window.is_on_virtual_display)
    );
}

#[test]
fn window_larger_than_all_virtual_modes_returns_an_error() {
    let (mut daemon, bridge) = phone_session_with_two_windows();
    *bridge.minimum_window_size.lock().unwrap() = (2_000.0, 400.0);

    assert!(daemon.handle_switch_window(101, 0, 2_000).is_err());
    assert!(daemon.ledger.lock().unwrap().build_recovery_plan().unwrap().iter().any(|step| matches!(
        step,
        openuu_core::ledger::RecoveryStep::RestoreWindowFrame(record) if record.window_id == 101
    )));
}

#[test]
fn delayed_disconnect_from_a_replaced_peer_does_not_end_the_current_session() {
    let (mut daemon, bridge) = phone_session_with_two_windows();
    let old_peer = daemon.begin_peer().unwrap();
    let current_peer = daemon.begin_peer().unwrap();
    let before = bridge.calls.lock().unwrap().len();

    daemon.on_peer_disconnected_for(old_peer, 2_000).unwrap();
    assert!(daemon.session.can_inject_input());
    assert_eq!(bridge.calls.lock().unwrap().len(), before);

    daemon
        .on_peer_disconnected_for(current_peer, 2_001)
        .unwrap();
    assert!(matches!(
        daemon.session.state(),
        SessionState::GracePeriod { .. }
    ));
}

#[test]
fn idle_lock_ticks_do_not_query_macos_or_restart_a_stopped_bridge() {
    let bridge = Arc::new(MockBridge::new(BridgePermissions {
        screen_recording: true,
        accessibility: true,
        screen_locked: false,
    }));
    let mut daemon = HostDaemon::new(
        LedgerStore::open_in_memory().unwrap(),
        HostIdentity::generate(),
        bridge.clone(),
    );
    for _ in 0..120 {
        assert_eq!(daemon.poll_lock_state().unwrap(), None);
    }
    assert_eq!(
        bridge
            .permission_checks
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    assert!(bridge.calls.lock().unwrap().is_empty());
}

#[test]
fn ending_an_active_session_stops_input_and_idle_permission_checks() {
    let (mut daemon, bridge) = phone_session_with_two_windows();
    assert!(daemon.session.can_inject_input());
    daemon.end_session_and_restore().unwrap();
    let checks = || {
        bridge
            .permission_checks
            .load(std::sync::atomic::Ordering::Relaxed)
    };
    let before = checks();
    for _ in 0..120 {
        assert_eq!(daemon.poll_lock_state().unwrap(), None);
    }
    assert_eq!(checks() - before, 0);
    assert!(!daemon.session.can_inject_input());
}

#[test]
fn duplicate_display_requests_do_not_restart_capture_or_bypass_permissions() {
    let (mut daemon, bridge) = phone_session_with_two_windows();
    let mut viewport = ViewportSpec {
        width: 1320,
        height: 2868,
        scale: 3.0,
        orientation: Orientation::Portrait,
        virtual_display: true,
    };
    let handshake = |d: &mut HostDaemon, v: &ViewportSpec| {
        d.handle_handshake(
            "iphone-1".into(),
            DevicePlatform::Ios,
            v.clone(),
            2100,
            true,
        )
    };
    let restore = ControlMessage::RestorePhysicalDisplay { display_id: None };
    bridge.calls.lock().unwrap().clear();
    handshake(&mut daemon, &viewport).unwrap();
    daemon.handle_control_message(&restore).unwrap();
    daemon.handle_control_message(&restore).unwrap();
    viewport.virtual_display = false;
    handshake(&mut daemon, &viewport).unwrap();
    handshake(&mut daemon, &viewport).unwrap();
    let calls = bridge.calls.lock().unwrap().clone();
    assert_eq!(
        calls
            .iter()
            .filter(|op| op.starts_with("start_media:"))
            .count(),
        1,
        "{calls:?}"
    );
    assert_eq!(calls.iter().filter(|op| *op == "stop_media").count(), 1);
    assert!(
        !calls
            .iter()
            .any(|op| op.starts_with("reshape_virtual_display:"))
    );
    bridge.permissions.lock().unwrap().accessibility = false;
    assert!(handshake(&mut daemon, &viewport).is_err());
    assert!(daemon.handle_control_message(&restore).is_err());
    bridge.permissions.lock().unwrap().accessibility = true;
    *bridge.desktop_active.lock().unwrap() = Some(false);
    assert!(matches!(
        handshake(&mut daemon, &viewport),
        Err(DaemonError::CaptureStopped)
    ));
    assert!(matches!(
        daemon.handle_control_message(&restore),
        Err(DaemonError::CaptureStopped)
    ));
    // A resize can clear the input bounds before macOS reports the stop.
    daemon.active_rect = None;
    assert!(matches!(
        daemon.poll_lock_state(),
        Err(DaemonError::CaptureStopped)
    ));
    daemon.begin_peer().unwrap();
    handshake(&mut daemon, &viewport).unwrap();
    assert_eq!(
        bridge
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|op| op.starts_with("start_media:"))
            .count(),
        2
    );
}

#[test]
fn a_capture_that_fails_to_start_is_not_taken_for_a_stop() {
    for virtual_display in [false, true] {
        let (mut daemon, bridge) = phone_session_with_two_windows();
        let mut viewport = ViewportSpec {
            width: 1320,
            height: 2868,
            scale: 3.0,
            orientation: Orientation::Portrait,
            virtual_display: false,
        };
        let handshake = |d: &mut HostDaemon, v: &ViewportSpec| {
            d.handle_handshake(
                "iphone-1".into(),
                DevicePlatform::Ios,
                v.clone(),
                2_000,
                true,
            )
        };
        handshake(&mut daemon, &viewport).unwrap();

        // The next connection's handshake replaces that capture, and its own never starts.
        daemon.begin_peer().unwrap();
        viewport.virtual_display = virtual_display;
        *bridge.start_ok.lock().unwrap() = false;
        assert!(handshake(&mut daemon, &viewport).is_err());
        *bridge.desktop_active.lock().unwrap() = Some(false);
        assert!(
            daemon.poll_lock_state().is_ok(),
            "virtual: {virtual_display}"
        );
    }
}

#[test]
fn physical_viewport_handshake_restores_the_previous_virtual_display() {
    let (mut daemon, bridge) = phone_session_with_two_windows();
    daemon.handle_switch_window(101, 0, 2_000).unwrap();
    let viewport = ViewportSpec {
        width: 1320,
        height: 2868,
        scale: 3.0,
        orientation: Orientation::Portrait,
        virtual_display: false,
    };
    let before = bridge.calls.lock().unwrap().len();

    let directive = daemon
        .handle_handshake(
            "iphone-1".into(),
            DevicePlatform::Ios,
            viewport,
            2_001,
            true,
        )
        .unwrap();

    assert_eq!(directive, SessionDirective::Wait);
    assert_eq!(daemon.active_controller_id.as_deref(), Some("iphone-1"));
    assert!(daemon.session.can_inject_input());
    assert_eq!(daemon.active_virtual_display, None);
    let calls = bridge.calls.lock().unwrap();
    assert!(
        calls[before..]
            .iter()
            .any(|call| call == "restore_window:101")
    );
    assert!(
        calls[before..]
            .iter()
            .any(|call| call == "start_media:0:5120x2880")
    );
}

#[test]
fn switching_to_physical_display_keeps_the_controller_and_restarts_media() {
    let (mut daemon, bridge) = phone_session_with_two_windows();
    daemon.handle_switch_window(101, 0, 2_000).unwrap();
    let before = bridge.calls.lock().unwrap().len();

    daemon
        .handle_control_message(&ControlMessage::RestorePhysicalDisplay { display_id: None })
        .unwrap();

    assert_eq!(daemon.active_controller_id.as_deref(), Some("iphone-1"));
    assert!(daemon.session.can_inject_input());
    assert_eq!(daemon.active_virtual_display, None);
    assert_eq!(daemon.active_rect.unwrap().width, 2560.0);
    assert_eq!(
        daemon
            .launch_app_for_controller("iphone-1", "org.example.Safari")
            .unwrap(),
        500
    );
    let calls = bridge.calls.lock().unwrap();
    let new_calls = &calls[before..];
    assert!(new_calls.iter().any(|call| call == "stop_media"));
    assert!(new_calls.iter().any(|call| call == "restore_window:101"));
    assert!(
        new_calls
            .iter()
            .any(|call| call == "retire_virtual_display:99")
    );
    assert!(
        new_calls
            .iter()
            .any(|call| call == "start_media:0:5120x2880")
    );
}

#[test]
fn switching_from_physical_screen_recreates_virtual_display_with_latest_viewport() {
    let (mut daemon, bridge) = phone_session_with_two_windows();
    daemon
        .handle_control_message(&ControlMessage::RestorePhysicalDisplay { display_id: None })
        .unwrap();
    let viewport = ViewportSpec {
        width: 2868,
        height: 1320,
        scale: 3.0,
        orientation: Orientation::Landscape,
        virtual_display: false,
    };
    daemon
        .handle_handshake(
            "iphone-1".into(),
            DevicePlatform::Ios,
            viewport,
            2_000,
            true,
        )
        .unwrap();
    assert_eq!(daemon.active_virtual_display, None);
    let before = bridge.calls.lock().unwrap().len();

    daemon.handle_switch_window(101, 0, 2_001).unwrap();

    assert_eq!(daemon.active_virtual_display, Some(99));
    assert!(daemon.session.can_inject_input());
    assert!(
        bridge
            .windows
            .lock()
            .unwrap()
            .iter()
            .any(|w| w.window_id == 101 && w.is_on_virtual_display)
    );
    let calls = bridge.calls.lock().unwrap();
    assert!(
        calls[before..]
            .iter()
            .any(|call| call == "create_virtual_display:1140")
    );
    assert!(
        calls[before..]
            .iter()
            .any(|call| call == "move_window:500:101:99:0")
    );
}

#[test]
fn switching_windows_restores_the_previous_window_before_moving_the_next() {
    let (mut daemon, bridge) = phone_session_with_two_windows();
    daemon.handle_switch_window(101, 2, 2_000).unwrap();
    let before = bridge.calls.lock().unwrap().len();
    daemon.handle_switch_window(102, 2, 2_001).unwrap();
    let calls = bridge.calls.lock().unwrap();
    assert_eq!(
        &calls[before..],
        [
            "restore_window:101",
            "undo_font:500:101:-2",
            "move_window:600:102:99:2"
        ]
    );
    let plan = daemon.ledger.lock().unwrap().build_recovery_plan().unwrap();
    assert!(!plan.iter().any(|step| matches!(step, openuu_core::ledger::RecoveryStep::RestoreWindowFrame(record) if record.window_id == 101)));
    assert!(plan.iter().any(|step| matches!(step, openuu_core::ledger::RecoveryStep::RestoreWindowFrame(record) if record.window_id == 102)));
}

#[test]
fn switching_continues_if_the_previous_window_cannot_be_restored() {
    let (mut daemon, bridge) = phone_session_with_two_windows();
    daemon.handle_switch_window(101, 2, 2_000).unwrap();
    *bridge.restore_window_ok.lock().unwrap() = false;
    let before = bridge.calls.lock().unwrap().len();
    // A window that cannot be moved back (a hung app) must not block the
    // switch: the user would be unable to select any window at all.
    daemon.handle_switch_window(102, 2, 2_001).unwrap();
    let calls = bridge.calls.lock().unwrap();
    assert_eq!(calls[before], "restore_window:101");
    assert!(
        calls.iter().any(|call| *call == "move_window:600:102:99:2"),
        "the requested window must still be moved onto the virtual display"
    );
    // The window that could not be restored stays on record, so it is
    // restored on a later pass.
    let plan = daemon.ledger.lock().unwrap().build_recovery_plan().unwrap();
    assert!(plan.iter().any(|step| matches!(step, openuu_core::ledger::RecoveryStep::RestoreWindowFrame(record) if record.window_id == 101)));
}

#[test]
fn hidden_window_restoration_is_retried_after_a_temporary_failure() {
    let (mut daemon, bridge) = phone_session_with_two_windows();
    daemon.handle_switch_window(101, 2, 2_000).unwrap();
    let mut reopened = bridge.windows.lock().unwrap()[0].clone();
    bridge
        .windows
        .lock()
        .unwrap()
        .retain(|window| window.window_id != 101);
    daemon.handle_switch_window(102, 2, 2_001).unwrap();

    reopened.width = 540.0;
    reopened.height = 1140.0;
    bridge.windows.lock().unwrap().push(reopened);
    *bridge.restore_window_ok.lock().unwrap() = false;
    daemon.list_window_summaries().unwrap();
    *bridge.restore_window_ok.lock().unwrap() = true;
    daemon.list_window_summaries().unwrap();

    let calls = bridge.calls.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .filter(|call| *call == "restore_window:101")
            .count(),
        2
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| *call == "undo_font:500:101:-2")
            .count(),
        1
    );
}

#[test]
fn a_same_size_window_does_not_claim_another_windows_deferred_restore() {
    let (mut daemon, bridge) = phone_session_with_two_windows();
    daemon.handle_switch_window(101, 2, 2_000).unwrap();
    let mut other = bridge.windows.lock().unwrap()[0].clone();
    other.window_id = 103;
    bridge
        .windows
        .lock()
        .unwrap()
        .retain(|window| window.window_id != 101);
    daemon.handle_switch_window(102, 2, 2_001).unwrap();
    let before = bridge.calls.lock().unwrap().len();
    bridge.windows.lock().unwrap().push(other);

    daemon.list_window_summaries().unwrap();

    let calls = bridge.calls.lock().unwrap();
    assert!(
        !calls[before..]
            .iter()
            .any(|call| call == "restore_window:103")
    );
    assert!(
        !calls[before..]
            .iter()
            .any(|call| call == "undo_font:500:103:-2")
    );
}

#[test]
fn reused_window_ids_do_not_overwrite_another_process_recovery_record() {
    let (mut daemon, bridge) = phone_session_with_two_windows();
    daemon.handle_switch_window(101, 2, 2_000).unwrap();
    bridge
        .windows
        .lock()
        .unwrap()
        .retain(|window| window.window_id != 101);
    daemon.handle_switch_window(102, 0, 2_001).unwrap();

    let mut replacement = bridge.windows.lock().unwrap()[0].clone();
    replacement.window_id = 101;
    replacement.pid = 700;
    bridge.windows.lock().unwrap().push(replacement);
    daemon.handle_switch_window(101, 1, 2_002).unwrap();
    bridge
        .windows
        .lock()
        .unwrap()
        .retain(|window| window.window_id != 101);
    daemon.handle_switch_window(102, 0, 2_003).unwrap();

    let ledger = daemon.ledger.lock().unwrap();
    assert!(
        ledger
            .find_deferred_window_by_identity(500, 101)
            .unwrap()
            .is_some()
    );
    assert!(
        ledger
            .find_deferred_window_by_identity(700, 101)
            .unwrap()
            .is_some()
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
            clicks: None,
        })
        .unwrap();

    // Screen locks mid-session: must emit SessionLocked(true), release button, and block input.
    bridge.permissions.lock().unwrap().screen_locked = true;
    assert_eq!(
        daemon.poll_lock_state().unwrap(),
        Some(ControlMessage::SessionLocked {
            locked: true,
            controllable: false
        })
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

    async fn receive_control(rx: &mut tokio::sync::mpsc::Receiver<String>) -> ControlMessage {
        tokio::time::timeout(std::time::Duration::from_secs(4), async {
            loop {
                let raw = rx.recv().await.expect("control channel closed");
                let message: ControlMessage =
                    serde_json::from_str(&raw).expect("invalid control message");
                if !matches!(&message, ControlMessage::PathReport { .. }) {
                    return message;
                }
            }
        })
        .await
        .expect("timed out waiting for control response")
    }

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
        resume: false,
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

    let win_list = receive_control(&mut msg_rx).await;
    assert!(matches!(
        win_list,
        ControlMessage::WindowList { windows, .. } if windows.len() == 1
    ));

    ctrl_dc
        .send(
            &serde_json::to_vec(&ControlMessage::RequestApps { request_id: 7 })
                .unwrap()
                .into(),
        )
        .await
        .unwrap();
    let apps = receive_control(&mut msg_rx).await;
    assert!(matches!(
        apps,
        ControlMessage::AppList { request_id: 7, apps, done: true, error: None }
            if apps.len() == 1 && apps[0].app_id == "org.example.Safari"
    ));

    ctrl_dc
        .send(
            &serde_json::to_vec(&ControlMessage::LaunchApp {
                request_id: 8,
                app_id: "org.example.Safari".into(),
            })
            .unwrap()
            .into(),
        )
        .await
        .unwrap();
    let launched = receive_control(&mut msg_rx).await;
    assert!(matches!(
        launched,
        ControlMessage::AppLaunchResult {
            request_id: 8,
            pid: Some(500),
            error: None,
            ..
        }
    ));

    // iPhone sends text frames on the ordered control channel, not iPad pair actions.
    ctrl_dc
        .send_text(r#"{"type":"switch_window","window_id":101,"font_delta":2}"#)
        .await
        .unwrap();
    assert!(matches!(
        receive_control(&mut msg_rx).await,
        ControlMessage::WindowList { windows, .. }
            if windows.iter().any(|w| w.window_id == 101 && w.is_on_virtual_display)
    ));
    ctrl_dc
        .send_text(r#"{"type":"text_commit","text":"你好，Mac 👋"}"#)
        .await
        .unwrap();
    ctrl_dc
        .send(
            &serde_json::to_vec(&ControlMessage::RequestWindows)
                .unwrap()
                .into(),
        )
        .await
        .unwrap();
    let refreshed = receive_control(&mut msg_rx).await;
    assert!(matches!(
        refreshed,
        ControlMessage::WindowList { windows, .. } if windows.iter().any(|window| window.pid == 500)
    ));
    // The later window-list response is a barrier for the preceding text commit.
    assert_eq!(
        bridge
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.starts_with("inject:UnicodeText"))
            .map(String::as_str)
            .collect::<Vec<_>>(),
        [r#"inject:UnicodeText("你好，Mac 👋")"#]
    );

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

#[cfg(unix)]
#[tokio::test]
async fn private_codes_require_both_permissions_and_expire_on_lock_or_revocation() {
    use openuu_core::service::ServiceSettings;
    use openuu_hostd::HostDaemonConfig;
    use openuu_hostd::runtime::serve_control_socket;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;
    async fn request(stream: &mut UnixStream, op: &str) -> serde_json::Value {
        stream
            .write_all(format!("{{\"op\":\"{op}\"}}\n").as_bytes())
            .await
            .unwrap();
        let mut data = String::new();
        BufReader::new(stream).read_line(&mut data).await.unwrap();
        serde_json::from_str(&data).unwrap()
    }
    let dir = std::env::temp_dir().join(format!("ou-gate-{}", rand::random::<u64>()));
    let mut profile = ServiceSettings::new("https://example.org", &"x".repeat(32)).unwrap();
    profile.sharing = true;
    ServiceSettings::update(&dir, |_| Ok(profile)).unwrap();
    let ready = BridgePermissions {
        screen_recording: true,
        accessibility: true,
        screen_locked: false,
    };
    let bridge = Arc::new(MockBridge::new(ready));
    let daemon = Arc::new(Mutex::new(HostDaemon::new(
        LedgerStore::open_in_memory().unwrap(),
        HostIdentity::generate(),
        bridge.clone(),
    )));
    daemon.lock().unwrap().service_online = true;
    let cfg = HostDaemonConfig {
        data_dir: dir.clone(),
        signal_url: "wss://example.org/ws".into(),
        host_id: "test".into(),
        host_name: "Test Mac".into(),
        bridge_bin: Default::default(),
        helper_bin: Default::default(),
    };
    let path = dir.join("hostd.sock");
    let server = tokio::spawn({
        let path = path.clone();
        let daemon = daemon.clone();
        async move { serve_control_socket(&path, daemon, cfg).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !path.exists() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let mut socket = UnixStream::connect(path).await.unwrap();
    for denied in [
        BridgePermissions {
            screen_recording: false,
            ..ready
        },
        BridgePermissions {
            accessibility: false,
            ..ready
        },
        BridgePermissions {
            screen_locked: true,
            ..ready
        },
    ] {
        *bridge.permissions.lock().unwrap() = ready;
        assert_eq!(request(&mut socket, "new_service_code").await["ok"], true);
        let waiting = request(&mut socket, "service_status").await;
        assert_eq!(waiting["publishing"], true);
        assert!(waiting["code"].is_null());
        daemon.lock().unwrap().pairing_published = true;
        assert_eq!(
            request(&mut socket, "service_status").await["code"]
                .as_str()
                .unwrap()
                .len(),
            8
        );
        *bridge.permissions.lock().unwrap() = denied;
        daemon.lock().unwrap().poll_lock_state().unwrap();
        let status = request(&mut socket, "service_status").await;
        assert_eq!(status["screen_locked"], denied.screen_locked);
        assert!(status["code"].is_null());
        assert_eq!(status["publishing"], false);
        assert!(request(&mut socket, "new_service_code").await["error"].is_string());
        assert!(daemon.lock().unwrap().current_pairing.is_none());
    }
    drop(socket);
    server.abort();
    let _ = server.await;
    std::fs::remove_dir_all(dir).unwrap();
}

/// Turning something on that other devices reach directly is the moment someone is at the Mac to
/// answer the local network question.
#[cfg(unix)]
#[tokio::test]
async fn turning_sharing_or_the_device_network_on_asks_for_the_local_network() {
    use openuu_core::service::ServiceSettings;
    use openuu_hostd::HostDaemonConfig;
    use openuu_hostd::runtime::serve_control_socket;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    static ASKED: AtomicUsize = AtomicUsize::new(0);

    let dir = std::env::temp_dir().join(format!("ou-ask-{}", rand::random::<u64>()));
    let sharing = |on: bool| {
        let mut profile = ServiceSettings::new("https://example.org", &"x".repeat(32)).unwrap();
        profile.sharing = on;
        ServiceSettings::update(&dir, |_| Ok(profile)).unwrap();
    };
    sharing(false);
    let bridge = Arc::new(MockBridge::new(BridgePermissions {
        screen_recording: true,
        accessibility: true,
        screen_locked: false,
    }));
    let mut daemon = HostDaemon::new(
        LedgerStore::open_in_memory().unwrap(),
        HostIdentity::generate(),
        bridge,
    );
    daemon.ask_local_network = || {
        ASKED.fetch_add(1, Ordering::SeqCst);
    };
    let cfg = HostDaemonConfig {
        data_dir: dir.clone(),
        signal_url: "wss://example.org/ws".into(),
        host_id: "test".into(),
        host_name: "Test Mac".into(),
        bridge_bin: Default::default(),
        helper_bin: Default::default(),
    };
    let path = dir.join("hostd.sock");
    let server = tokio::spawn({
        let path = path.clone();
        let daemon = Arc::new(Mutex::new(daemon));
        async move { serve_control_socket(&path, daemon, cfg).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !path.exists() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let mut socket = UnixStream::connect(path).await.unwrap();
    /// How often it had asked once the request was answered.
    async fn after(socket: &mut UnixStream, request: &str) -> usize {
        socket
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        BufReader::new(socket)
            .read_line(&mut String::new())
            .await
            .unwrap();
        ASKED.load(Ordering::SeqCst)
    }

    // Looking changes nothing, and neither does turning things off.
    for request in [
        r#"{"op":"status"}"#,
        r#"{"op":"reload_service"}"#,
        r#"{"op":"set_sharing_enabled","enabled":false}"#,
        r#"{"op":"network_set_auto","enabled":false}"#,
        r#"{"op":"network_set_ssh","enabled":false}"#,
    ] {
        assert_eq!(after(&mut socket, request).await, 0, "{request}");
    }
    // A private service switches sharing in its settings, which are then read again.
    sharing(true);
    for (asked, request) in [
        r#"{"op":"reload_service"}"#,
        r#"{"op":"set_sharing_enabled","enabled":true}"#,
        r#"{"op":"network_set_auto","enabled":true}"#,
        r#"{"op":"network_set_ssh","enabled":true}"#,
        r#"{"op":"network_allow","peer_id":"studio"}"#,
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(after(&mut socket, request).await, asked + 1, "{request}");
    }

    server.abort();
    let _ = server.await;
    std::fs::remove_dir_all(dir).unwrap();
}

/// The fields and codes the interface relies on, see section 8 of
/// docs/superpowers/specs/2026-12-24-trusted-network-design.md.
#[cfg(unix)]
#[tokio::test]
async fn control_socket_manages_the_trusted_device_network() {
    use openuu_core::ledger::TrustedDeviceRecord;
    use openuu_core::service::ServiceSettings;
    use openuu_hostd::HostDaemonConfig;
    use openuu_hostd::network::{NetworkConfig, NetworkService};
    use openuu_hostd::runtime::{load_or_create_controller_identity, serve_control_socket};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::UnixStream;

    async fn request(stream: &mut UnixStream, request: Value) -> Value {
        let line = format!("{request}\n");
        stream.write_all(line.as_bytes()).await.unwrap();
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply).await.unwrap();
        serde_json::from_str(&reply).unwrap()
    }
    fn fields(value: &Value) -> Vec<&str> {
        let object = value.as_object().unwrap();
        let mut names: Vec<_> = object.keys().map(String::as_str).collect();
        names.sort_unstable();
        names
    }

    let dir = std::env::temp_dir().join(format!("ou-net-{:x}", rand::random::<u64>()));
    let set_sharing = |sharing| {
        ServiceSettings::update(&dir, |old| {
            let new = || ServiceSettings::new("http://127.0.0.1:1", &"x".repeat(32));
            let mut settings = old.map_or_else(new, Ok)?;
            settings.sharing = sharing;
            Ok(settings)
        })
        .unwrap()
    };
    let scope = set_sharing(true).trust_prefix();
    let mut ledger = LedgerStore::open_in_memory().unwrap();
    ledger
        .upsert_trusted_device(&TrustedDeviceRecord {
            device_id: format!("{scope}studio"),
            name: "Studio".into(),
            platform: DevicePlatform::MacOs,
            pubkey_pem: HostIdentity::generate().public_key_bytes().to_vec(),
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
    let daemon = HostDaemon::new(ledger, HostIdentity::generate(), bridge);
    let network = NetworkService::start(
        NetworkConfig {
            data_dir: dir.clone(),
            name: "This Mac".into(),
            proxy_port: 0,
            addresses: Vec::new,
        },
        &daemon.identity,
        load_or_create_controller_identity(&dir).unwrap(),
        Arc::clone(&daemon.ledger),
    )
    .unwrap();
    let daemon = Arc::new(Mutex::new(daemon));
    let cfg = HostDaemonConfig {
        data_dir: dir.clone(),
        signal_url: "ws://127.0.0.1:1/ws".into(),
        host_id: "test".into(),
        host_name: "Test Mac".into(),
        bridge_bin: Default::default(),
        helper_bin: Default::default(),
    };
    let path = dir.join("hostd.sock");
    let server = tokio::spawn({
        let (path, daemon) = (path.clone(), Arc::clone(&daemon));
        async move { serve_control_socket(&path, daemon, cfg).await }
    });
    while !path.exists() {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let mut socket = UnixStream::connect(&path).await.unwrap();
    let socket = &mut socket;
    let status = json!({"op": "network_status"});
    assert_eq!(
        request(socket, status.clone()).await,
        json!({"error": "network_unavailable"})
    );
    daemon.lock().unwrap().network = Some(Arc::new(network));

    let reply = request(socket, status.clone()).await;
    assert_eq!(fields(&reply), ["network"]);
    let network = &reply["network"];
    assert_eq!(
        fields(network),
        [
            "address",
            "auto_allow",
            "peers",
            "proxy",
            "proxy_error",
            "relay",
            "sharing",
            "ssh"
        ]
    );
    assert_eq!(network["ssh"], false);
    assert_eq!(
        (&network["relay"], &network["sharing"]),
        (&json!("off"), &json!(true))
    );
    assert_eq!(network["auto_allow"], false);
    let peer = &network["peers"][0];
    assert_eq!(
        fields(peer),
        [
            "address",
            "allowed",
            "device_id",
            "fingerprint",
            "forwards",
            "host_id",
            "hostname",
            "name",
            "path",
            "peer_id",
            "platform",
            "ports",
            "rtt_ms",
            "state",
        ]
    );
    assert_eq!(
        (&peer["name"], &peer["platform"]),
        (&json!("Studio"), &json!("mac_os"))
    );
    assert_eq!(
        (&peer["device_id"], &peer["host_id"]),
        (&json!("studio"), &Value::Null)
    );
    assert_eq!(
        (&peer["allowed"], &peer["state"]),
        (&json!(false), &json!("not_allowed"))
    );
    let id = peer["peer_id"].clone();

    let ok = json!({"ok": true});
    // SSH needs no permission to be asked for here, and only the other side's to work.
    let reply = request(socket, json!({"op": "network_ssh_forward", "peer_id": id})).await;
    let ssh_port = reply["local_port"].as_u64().unwrap();
    let peer = request(socket, status.clone()).await["network"]["peers"][0].clone();
    assert_eq!(peer["allowed"], false);
    assert_eq!(
        peer["forwards"],
        json!([{"local_port": ssh_port, "remote_port": 22, "error": null}])
    );
    let remove = json!({"op": "network_remove_forward", "local_port": ssh_port});
    assert_eq!(request(socket, remove).await, ok);
    for enabled in [true, false] {
        let set_ssh = json!({"op": "network_set_ssh", "enabled": enabled});
        assert_eq!(request(socket, set_ssh).await, ok);
        let network = request(socket, status.clone()).await["network"].clone();
        assert_eq!(network["ssh"], enabled);
    }
    let forward = json!({"op": "network_add_forward", "peer_id": id, "remote_port": 445});
    assert_eq!(
        request(socket, forward.clone()).await,
        json!({"error": "not_allowed"})
    );
    let allow = json!({"op": "network_allow", "peer_id": id, "ports": [22, 445]});
    assert_eq!(request(socket, allow).await, ok);
    let reply = request(socket, forward).await;
    let local_port = reply["local_port"].as_u64().unwrap();
    let peer = request(socket, status.clone()).await["network"]["peers"][0].clone();
    assert_eq!(
        (&peer["allowed"], &peer["state"]),
        (&json!(true), &json!("waiting"))
    );
    assert_eq!(peer["ports"], json!([22, 445]));
    assert_eq!(
        peer["forwards"],
        json!([{"local_port": local_port, "remote_port": 445, "error": null}])
    );
    let remove = json!({"op": "network_remove_forward", "local_port": local_port});
    assert_eq!(request(socket, remove.clone()).await, ok);
    assert_eq!(request(socket, remove).await, json!({"ok": false}));

    let set_auto = json!({"op": "network_set_auto", "enabled": true});
    assert_eq!(request(socket, set_auto).await, ok);
    let revoke = json!({"op": "network_revoke", "peer_id": id});
    assert_eq!(request(socket, revoke).await, ok);
    let network = request(socket, status.clone()).await["network"].clone();
    assert_eq!(network["auto_allow"], true);
    assert_eq!(network["peers"][0]["allowed"], false);
    let unknown = json!({"op": "network_allow", "peer_id": "unknown"});
    assert_eq!(
        request(socket, unknown).await,
        json!({"error": "unknown_device"})
    );

    // Commands that existed before take effect on the network before they
    // answer.
    let allow = json!({"op": "network_allow", "peer_id": id});
    assert_eq!(request(socket, allow).await, ok);
    set_sharing(false);
    assert_eq!(request(socket, json!({"op": "reload_service"})).await, ok);
    let network = request(socket, status.clone()).await["network"].clone();
    assert_eq!(network["sharing"], false);
    assert_eq!(network["peers"][0]["allowed"], true);
    let revoke = json!({"op": "revoke_device", "device_id": "studio"});
    assert_eq!(request(socket, revoke).await, ok);
    let network = request(socket, status.clone()).await["network"].clone();
    assert_eq!(network["peers"], json!([]));

    // A pairing that the app has just written down is there at the next question.
    let key = HostIdentity::generate().public_key_bytes();
    ServiceSettings::update(&dir, |old| {
        let mut settings = old.unwrap();
        settings.hosts.push(openuu_core::service::PairedHost {
            host_id: openuu_core::service::private_host_id(&key),
            host_name: "Studio".into(),
            host_pubkey_b64: base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                key,
            ),
            fingerprint: openuu_core::auth::PinnedHost::from_pubkey(key).fingerprint,
            signal_url: settings.signal_url.clone(),
            device_id: "this".into(),
        });
        Ok(settings)
    })
    .unwrap();
    let network = request(socket, status).await["network"].clone();
    assert_eq!(network["peers"].as_array().map(Vec::len), Some(1));

    server.abort();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn control_socket_bind_account_persists_binding_and_blocks_legacy_pairing() {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use openuu_core::account::{DeviceCapabilities, DeviceCertParams, DeviceCertificate, OwnerId};
    use openuu_core::auth::{DeviceSubkeyVerifyingKey, MasterIdentity};
    use openuu_core::service::ServiceSettings;
    use openuu_hostd::HostDaemonConfig;
    use openuu_hostd::network::{NetworkConfig, NetworkService};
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
    let mut daemon = HostDaemon::new(store, host_identity, bridge);
    let network = NetworkService::start(
        NetworkConfig {
            data_dir: tmp_dir.clone(),
            name: "This Mac".into(),
            proxy_port: 0,
            addresses: Vec::new,
        },
        &daemon.identity,
        MasterIdentity::generate(),
        Arc::clone(&daemon.ledger),
    )
    .unwrap();
    let network = Arc::new(network);
    daemon.network = Some(Arc::clone(&network));
    let daemon = Arc::new(Mutex::new(daemon));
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

    // Framing (shared by the Unix and Windows transports): one reply line per
    // request line; a malformed line yields an {"error":...} reply on the same
    // connection, which must stay usable for well-formed requests afterwards.
    stream.write_all(b"not-json\n").await.unwrap();
    let mut error_reply = String::new();
    BufReader::new(&mut stream)
        .read_line(&mut error_reply)
        .await
        .unwrap();
    assert!(
        error_reply.contains("\"error\""),
        "malformed line must get an Error reply, got {error_reply:?}"
    );

    async fn rpc(stream: &mut UnixStream, req: &ControlSocketRequest) -> ControlSocketResponse {
        let mut line = serde_json::to_string(req).unwrap();
        line.push('\n');
        stream.write_all(line.as_bytes()).await.unwrap();
        let mut buf = String::new();
        let mut reader = BufReader::new(stream);
        reader.read_line(&mut buf).await.unwrap();
        serde_json::from_str(buf.trim()).unwrap()
    }

    // A private service is in use, and a device on it may reach this one.
    let settings = ServiceSettings::update(&tmp_dir, |_| {
        Ok(ServiceSettings::new("http://127.0.0.1:1", &"x".repeat(32))?)
    })
    .unwrap();
    let paired = openuu_core::ledger::TrustedDeviceRecord {
        device_id: format!("{}studio", settings.trust_prefix()),
        name: "Studio".into(),
        platform: DevicePlatform::MacOs,
        pubkey_pem: HostIdentity::generate().public_key_bytes().to_vec(),
        created_at: 1,
        last_seen_at: 1,
        revoked: false,
    };
    let mut ledger = LedgerStore::open(&tmp_dir.join("openuu.sqlite")).unwrap();
    ledger.upsert_trusted_device(&paired).unwrap();
    drop(ledger);
    network.refresh();
    network.set_auto(true).unwrap();
    assert!(network.status().peers[0].allowed && network.status().proxy.is_some());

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
    // Private pairings do not count in the account mode, from this moment on.
    let status = network.status();
    assert_eq!((status.peers, status.proxy), (vec![], None));
    // The rest is about a device that never used a private service.
    std::fs::remove_file(tmp_dir.join(openuu_core::service::SERVICE_FILE)).unwrap();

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

/// A controller in a session with a private-service host whose signaling link can be cut.
mod signaling_outage {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use futures_util::{SinkExt as _, StreamExt as _};
    use openuu_core::auth::{MasterIdentity, device_auth_transcript};
    use openuu_core::ledger::TrustedDeviceRecord;
    use openuu_core::protocol::{EndReason, SignalMessage};
    use openuu_core::service::{SERVICE_KEY_HEADER, ServiceSettings, private_host_id};
    use openuu_hostd::HostDaemonConfig;
    use openuu_hostd::bridge_ipc::MediaEvent;
    use openuu_server::testsupport::TestDatabase;
    use openuu_server::{AppState, SignalConfig, build_private_router};
    use tokio::sync::{broadcast, mpsc};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
    use webrtc::api::APIBuilder;
    use webrtc::api::media_engine::MediaEngine;
    use webrtc::data_channel::RTCDataChannel;
    use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
    use webrtc::peer_connection::RTCPeerConnection;
    use webrtc::peer_connection::configuration::RTCConfiguration;
    use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
    use webrtc::rtp_transceiver::RTCRtpTransceiverInit;
    use webrtc::rtp_transceiver::rtp_codec::RTPCodecType;
    use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;

    use super::*;

    const SERVICE_KEY: &str = "outage-test-service-key-0001";

    struct Rig {
        link: common::CuttableLink,
        data_dir: std::path::PathBuf,
        daemon: Arc<Mutex<HostDaemon>>,
        bridge: Arc<MockBridge>,
        trusted_id: String,
        media_tx: broadcast::Sender<MediaEvent>,
        pc: Arc<RTCPeerConnection>,
        control: Arc<RTCDataChannel>,
        pointer: Arc<RTCDataChannel>,
        messages: mpsc::UnboundedReceiver<ControlMessage>,
        video_packets: Arc<AtomicUsize>,
        _db: TestDatabase,
    }

    async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
    }

    impl Rig {
        async fn connected() -> Self {
            let db = TestDatabase::new().await;
            let cfg = SignalConfig {
                bind_addr: "127.0.0.1:0".parse().unwrap(),
                stun_urls: Vec::new(),
                turn_urls: Vec::new(),
                turn_shared_secret: None,
                turn_ttl_secs: 600,
                database_url: db.database_url().to_string(),
                webauthn: openuu_server::webauthn::WebAuthnConfig::default(),
                allow_legacy_mode: true,
                trust_proxy_headers: false,
            };
            let listener = tokio::net::TcpListener::bind(cfg.bind_addr).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let router =
                build_private_router(AppState::new(cfg).await.unwrap(), SERVICE_KEY.into());
            tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let link = common::CuttableLink::to(addr).await;

            let data_dir =
                std::env::temp_dir().join(format!("ou-outage-{:x}", rand::random::<u64>()));
            let mut profile =
                ServiceSettings::new(&format!("http://{}", link.addr), SERVICE_KEY).unwrap();
            profile.sharing = true;
            ServiceSettings::update(&data_dir, |_| Ok(profile.clone())).unwrap();
            let identity = HostIdentity::generate();
            let host_id = private_host_id(&identity.public_key_bytes());
            let controller = MasterIdentity::generate();
            let trusted_id = format!("{}iphone-1", profile.trust_prefix());
            let mut ledger = LedgerStore::open_in_memory().unwrap();
            ledger
                .upsert_trusted_device(&TrustedDeviceRecord {
                    device_id: trusted_id.clone(),
                    name: "iPhone".into(),
                    platform: DevicePlatform::Ios,
                    pubkey_pem: controller.public_key_bytes().to_vec(),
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
                ledger,
                identity,
                bridge.clone(),
            )));
            let (media_tx, _) = broadcast::channel(64);
            let config = HostDaemonConfig {
                data_dir: data_dir.clone(),
                signal_url: "ws://127.0.0.1:1/ws".into(),
                host_id: "unused".into(),
                host_name: "Test Mac".into(),
                bridge_bin: Default::default(),
                helper_bin: Default::default(),
            };
            let (host, media) = (daemon.clone(), media_tx.clone());
            tokio::spawn(async move {
                // As hostd runs it: start over whenever the loop returns.
                loop {
                    let _ = openuu_hostd::webrtc_peer::run_signaling_loop(
                        host.clone(),
                        config.clone(),
                        media.clone(),
                    )
                    .await;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            });
            eventually("the host is registered", || {
                daemon.lock().unwrap().service_online
            })
            .await;

            let mut request = format!("ws://{addr}/ws").into_client_request().unwrap();
            request
                .headers_mut()
                .insert(SERVICE_KEY_HEADER, SERVICE_KEY.parse().unwrap());
            let (mut ws, _) = tokio_tungstenite::connect_async(request).await.unwrap();

            let mut engine = MediaEngine::default();
            engine.register_default_codecs().unwrap();
            let api = APIBuilder::new().with_media_engine(engine).build();
            let pc = Arc::new(
                api.new_peer_connection(RTCConfiguration::default())
                    .await
                    .unwrap(),
            );
            let receive = RTCRtpTransceiverInit {
                direction: RTCRtpTransceiverDirection::Recvonly,
                send_encodings: Vec::new(),
            };
            pc.add_transceiver_from_kind(RTPCodecType::Video, Some(receive))
                .await
                .unwrap();
            let video_packets = Arc::new(AtomicUsize::new(0));
            let received = video_packets.clone();
            pc.on_track(Box::new(move |track, _, _| {
                let received = received.clone();
                tokio::spawn(async move {
                    while track.read_rtp().await.is_ok() {
                        received.fetch_add(1, Ordering::SeqCst);
                    }
                });
                Box::pin(async {})
            }));
            let control = pc.create_data_channel("control", None).await.unwrap();
            let pointer = pc.create_data_channel("pointer", None).await.unwrap();
            let (message_tx, messages) = mpsc::unbounded_channel();
            control.on_message(Box::new(move |message| {
                if let Ok(message) = ControlMessage::decode_checked(&message.data) {
                    let _ = message_tx.send(message);
                }
                Box::pin(async {})
            }));
            let (candidate_tx, mut candidates) = mpsc::unbounded_channel();
            let to_host = host_id.clone();
            pc.on_ice_candidate(Box::new(move |candidate| {
                if let Some(candidate) = candidate.and_then(|c| c.to_json().ok()) {
                    let _ = candidate_tx.send(SignalMessage::IceCandidate {
                        host_id: to_host.clone(),
                        device_id: "iphone-1".into(),
                        candidate: candidate.candidate,
                        sdp_mid: candidate.sdp_mid,
                        sdp_mline_index: candidate.sdp_mline_index,
                    });
                }
                Box::pin(async {})
            }));

            let send = |signal: &SignalMessage| {
                Message::Text(serde_json::to_string(signal).unwrap().into())
            };
            ws.send(send(&SignalMessage::ConnectHello {
                host_id: host_id.clone(),
                device_id: "iphone-1".into(),
                device_cert_json: None,
                known_revocation_seq: None,
                resume: false,
            }))
            .await
            .unwrap();
            let deadline = tokio::time::sleep(Duration::from_secs(10));
            tokio::pin!(deadline);
            while control.ready_state()
                != webrtc::data_channel::data_channel_state::RTCDataChannelState::Open
            {
                tokio::select! {
                    _ = &mut deadline => panic!("the control channel did not open"),
                    _ = tokio::time::sleep(Duration::from_millis(20)) => {}
                    Some(candidate) = candidates.recv() => ws.send(send(&candidate)).await.unwrap(),
                    Some(Ok(Message::Text(text))) = ws.next() => {
                        match serde_json::from_str::<SignalMessage>(&text).unwrap() {
                            SignalMessage::ConnectChallenge { nonce_b64, .. } => {
                                let nonce: [u8; 32] =
                                    STANDARD.decode(&nonce_b64).unwrap().try_into().unwrap();
                                let proof =
                                    controller.sign(&device_auth_transcript("iphone-1", &nonce));
                                ws.send(send(&SignalMessage::ConnectResponse {
                                    host_id: host_id.clone(),
                                    device_id: "iphone-1".into(),
                                    nonce_b64,
                                    device_sig_b64: STANDARD.encode(proof),
                                }))
                                .await
                                .unwrap();
                                let offer = pc.create_offer(None).await.unwrap();
                                pc.set_local_description(offer.clone()).await.unwrap();
                                ws.send(send(&SignalMessage::Offer {
                                    host_id: host_id.clone(),
                                    device_id: "iphone-1".into(),
                                    sdp: offer.sdp,
                                }))
                                .await
                                .unwrap();
                            }
                            SignalMessage::Answer { sdp, .. } => pc
                                .set_remote_description(RTCSessionDescription::answer(sdp).unwrap())
                                .await
                                .unwrap(),
                            SignalMessage::IceCandidate {
                                candidate, sdp_mid, sdp_mline_index, ..
                            } => {
                                let _ = pc
                                    .add_ice_candidate(RTCIceCandidateInit {
                                        candidate,
                                        sdp_mid,
                                        sdp_mline_index,
                                        username_fragment: None,
                                    })
                                    .await;
                            }
                            SignalMessage::Error { code, message, .. } => panic!("{code}: {message}"),
                            _ => {}
                        }
                    }
                }
            }
            let handshake = ControlMessage::Handshake {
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
            control
                .send(&serde_json::to_vec(&handshake).unwrap().into())
                .await
                .unwrap();
            let mut rig = Self {
                link,
                data_dir,
                daemon,
                bridge,
                trusted_id,
                media_tx,
                pc,
                control,
                pointer,
                messages,
                video_packets,
                _db: db,
            };
            assert!(matches!(
                rig.next_message().await,
                ControlMessage::WindowList { .. }
            ));
            rig
        }

        async fn next_message(&mut self) -> ControlMessage {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match self.messages.recv().await.expect("control channel closed") {
                        ControlMessage::PathReport { .. } => {}
                        message => return message,
                    }
                }
            })
            .await
            .expect("no control message")
        }

        fn pointer_moves(&self) -> usize {
            let calls = self.bridge.calls.lock().unwrap();
            calls
                .iter()
                .filter(|c| c.starts_with("inject:Move"))
                .count()
        }

        async fn move_pointer(&self) {
            // A closed channel shows as a pointer that never moves.
            let movement = PointerMessage::MouseMove { x: 0.5, y: 0.5 };
            let _ = self
                .pointer
                .send(&serde_json::to_vec(&movement).unwrap().into())
                .await;
        }

        async fn assert_controlling(&self) {
            let moves = self.pointer_moves();
            tokio::time::timeout(Duration::from_secs(10), async {
                while self.pointer_moves() == moves {
                    self.move_pointer().await;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .expect("the pointer did not move");
        }

        async fn cut_signaling(&self) {
            self.link.cut();
            eventually("the host notices", || {
                !self.daemon.lock().unwrap().service_online
            })
            .await;
        }

        async fn assert_session_ended(&self) {
            eventually("the session ends", || {
                self.daemon.lock().unwrap().active_controller_id.is_none()
                    && (self.bridge.calls.lock().unwrap().iter())
                        .any(|c| c == "retire_virtual_display:99")
            })
            .await;
            let moves = self.pointer_moves();
            let _ = self
                .control
                .send(
                    &serde_json::to_vec(&ControlMessage::RequestWindows)
                        .unwrap()
                        .into(),
                )
                .await;
            let _ = self
                .pointer
                .send(
                    &serde_json::to_vec(&PointerMessage::MouseMove { x: 0.1, y: 0.1 })
                        .unwrap()
                        .into(),
                )
                .await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(self.pointer_moves(), moves, "input after the session ended");
        }
    }

    #[tokio::test]
    async fn a_live_session_outlives_the_signaling_service_and_stays_gated() {
        let mut rig = Rig::connected().await;
        rig.cut_signaling().await;

        rig.assert_controlling().await;
        let packets = rig.video_packets.load(Ordering::SeqCst);
        let mut pts_us = 0;
        eventually("the picture keeps coming", || {
            pts_us += 16_666;
            let _ = rig.media_tx.send(MediaEvent::VideoH264 {
                pts_us,
                annex_b: vec![0, 0, 0, 1, 0x61, 0x11],
            });
            rig.video_packets.load(Ordering::SeqCst) > packets + 3
        })
        .await;

        // A locked Mac still takes no input.
        rig.bridge.permissions.lock().unwrap().screen_locked = true;
        assert_eq!(
            rig.next_message().await,
            ControlMessage::SessionLocked {
                locked: true,
                controllable: false
            }
        );
        let moves = rig.pointer_moves();
        rig.move_pointer().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(rig.pointer_moves(), moves, "input reached a locked Mac");
        rig.bridge.permissions.lock().unwrap().screen_locked = false;
        assert_eq!(
            rig.next_message().await,
            ControlMessage::SessionLocked {
                locked: false,
                controllable: false
            }
        );

        // The host registers again, and it is still the same session.
        rig.link.restore();
        eventually("the host is back", || {
            rig.daemon.lock().unwrap().service_online
        })
        .await;
        rig.assert_controlling().await;
        assert!(
            !(rig.bridge.calls.lock().unwrap().iter()).any(|c| c == "retire_virtual_display:99")
        );

        rig.cut_signaling().await;
        {
            let daemon = rig.daemon.lock().unwrap();
            assert!((daemon.ledger.lock().unwrap().revoke_device(&rig.trusted_id)).unwrap());
            daemon.session_abort_notify.notify_waiters();
        }
        rig.assert_session_ended().await;
        rig.pc.close().await.unwrap();
    }

    #[tokio::test]
    async fn sharing_switched_off_during_a_signaling_outage_ends_the_session() {
        let mut rig = Rig::connected().await;
        rig.cut_signaling().await;
        rig.assert_controlling().await;
        let set_sharing = |rig: &Rig, sharing| {
            ServiceSettings::update(&rig.data_dir, |old| {
                let mut settings = old.unwrap();
                settings.sharing = sharing;
                Ok(settings)
            })
            .unwrap();
            rig.daemon
                .lock()
                .unwrap()
                .account_reload_notify
                .notify_waiters();
        };
        set_sharing(&rig, false);
        rig.assert_session_ended().await;
        // The controller hears why, so that it does not come back by itself.
        assert_eq!(
            rig.next_message().await,
            ControlMessage::SessionEnded {
                reason: EndReason::CaptureStopped
            }
        );

        // Should it try all the same once sharing is on again, the host still remembers, across
        // the reload that started its signaling over.
        rig.link.restore();
        tokio::time::sleep(Duration::from_millis(500)).await;
        set_sharing(&rig, true);
        eventually("the host is back", || {
            rig.daemon.lock().unwrap().service_online
        })
        .await;
        let mut request = format!("ws://{}/ws", rig.link.addr)
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert(SERVICE_KEY_HEADER, SERVICE_KEY.parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        let identity = rig.daemon.lock().unwrap().identity.public_key_bytes();
        let hello = SignalMessage::ConnectHello {
            host_id: private_host_id(&identity),
            device_id: "iphone-1".into(),
            device_cert_json: None,
            known_revocation_seq: None,
            resume: true,
        };
        ws.send(Message::Text(serde_json::to_string(&hello).unwrap().into()))
            .await
            .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let reply: SignalMessage = serde_json::from_str(reply.to_text().unwrap()).unwrap();
        assert!(
            matches!(&reply, SignalMessage::Error { code, .. } if code == "sharing_stopped"),
            "{reply:?}"
        );
        rig.pc.close().await.unwrap();
    }
}
