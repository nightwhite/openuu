use std::collections::HashMap;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use openuu_core::clipboard::Clip;
use openuu_core::input::{DisplayRect, InjectedAction};
use openuu_core::ledger::{PlacedWindowRecord, SavedDisplayModeRecord};
use openuu_core::protocol::{AppSummary, MouseButtonKind, PairAction, PairWindow, VideoMode};
use openuu_core::virtual_display::DisplayModePlan;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::{BridgePermissions, DaemonError, SystemBridge, WINDOW_INPUT_EXTENT, WindowSnapshot};

/// Reading or putting back a large picture takes longer than other requests.
const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub enum MediaEvent {
    VideoH264 {
        pts_us: i64,
        annex_b: Vec<u8>,
    },
    SecondaryH264 {
        pts_us: i64,
        annex_b: Vec<u8>,
    },
    /// A frame of the lossless screen stream.
    Screen {
        pts_us: i64,
        frame: Vec<u8>,
    },
    AudioOpus {
        pts_us: i64,
        opus: Vec<u8>,
    },
    Error(String),
}

#[derive(Debug, Deserialize)]
struct RawBridgeResponse {
    id: u64,
    ok: bool,
    data: Option<Value>,
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawBridgeEvent {
    event: String,
    pts_us: Option<String>,
    h264_b64: Option<String>,
    opus_b64: Option<String>,
    data_b64: Option<String>,
    error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BridgeModeSpec {
    width: i64,
    height: i64,
    refresh_rate: f64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BridgeSavedMode {
    #[serde(rename = "displayID")]
    display_id: u32,
    width: i64,
    height: i64,
    pixel_width: i64,
    pixel_height: i64,
    refresh_rate: f64,
    #[serde(rename = "ioModeID")]
    io_mode_id: i32,
    permanently: bool,
}

struct BridgeProcess {
    stdin: ChildStdin,
    child: Child,
    lacks_recording: bool,
}

pub struct SubprocessSystemBridge {
    bridge_bin: PathBuf,
    helper_bin: PathBuf,
    process: Mutex<BridgeProcess>,
    pending: Arc<Mutex<HashMap<u64, mpsc::Sender<RawBridgeResponse>>>>,
    /// Held during a status check. One can restart the bridge, which would leave another unanswered.
    checking: Mutex<()>,
    next_id: AtomicU64,
    /// What the bridge was last told, to say again to one that replaces it.
    keep_awake: AtomicBool,
    video_mode: Mutex<VideoMode>,
    screen_codec: AtomicBool,
    /// The desktop capture ended without anyone stopping it: the bridge was replaced, or the
    /// system ended the capture. Cleared once it captures again.
    capture_lost: AtomicBool,
    /// The person stopped the window pair's pictures, as the last status check saw it.
    pair_stopped: AtomicBool,
    privacy_dropped: AtomicBool,
    pub media_tx: broadcast::Sender<MediaEvent>,
}

impl SubprocessSystemBridge {
    pub fn spawn(bridge_bin: &Path, helper_bin: &Path) -> Result<Self, DaemonError> {
        let pending: Arc<Mutex<HashMap<u64, mpsc::Sender<RawBridgeResponse>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (media_tx, _) = broadcast::channel(64);
        let process = Self::start_child(bridge_bin, helper_bin, &pending, &media_tx)?;

        Ok(Self {
            bridge_bin: bridge_bin.to_path_buf(),
            helper_bin: helper_bin.to_path_buf(),
            process: Mutex::new(process),
            pending,
            checking: Mutex::new(()),
            next_id: AtomicU64::new(1),
            keep_awake: AtomicBool::new(false),
            video_mode: Mutex::default(),
            screen_codec: AtomicBool::new(false),
            capture_lost: AtomicBool::new(false),
            pair_stopped: AtomicBool::new(false),
            privacy_dropped: AtomicBool::new(false),
            media_tx,
        })
    }

    fn start_child(
        bridge_bin: &Path,
        helper_bin: &Path,
        pending: &Arc<Mutex<HashMap<u64, mpsc::Sender<RawBridgeResponse>>>>,
        media_tx: &broadcast::Sender<MediaEvent>,
    ) -> Result<BridgeProcess, DaemonError> {
        let mut child = Command::new(bridge_bin)
            .arg("--helper")
            .arg(helper_bin)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| DaemonError::Bridge(format!("failed to spawn bridge: {e}")))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| DaemonError::Bridge("missing bridge stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| DaemonError::Bridge("missing bridge stdout".into()))?;

        let pending_reader = Arc::clone(pending);
        let media_reader = media_tx.clone();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                if line.trim().is_empty() {
                    continue;
                }
                if let Ok(resp) = serde_json::from_str::<RawBridgeResponse>(&line) {
                    if let Some(tx) = pending_reader.lock().unwrap().remove(&resp.id) {
                        let _ = tx.send(resp);
                    }
                } else if let Ok(ev) = serde_json::from_str::<RawBridgeEvent>(&line) {
                    match ev.event.as_str() {
                        "video_frame" | "video_frame_secondary" => {
                            if let (Some(pts), Some(b64)) = (ev.pts_us, ev.h264_b64)
                                && let (Ok(pts_us), Ok(annex_b)) =
                                    (pts.parse::<i64>(), STANDARD.decode(b64))
                            {
                                let _ = media_reader.send(if ev.event == "video_frame_secondary" {
                                    MediaEvent::SecondaryH264 { pts_us, annex_b }
                                } else {
                                    MediaEvent::VideoH264 { pts_us, annex_b }
                                });
                            }
                        }
                        "screen_frame" => {
                            if let (Some(pts), Some(b64)) = (ev.pts_us, ev.data_b64)
                                && let (Ok(pts_us), Ok(frame)) =
                                    (pts.parse::<i64>(), STANDARD.decode(b64))
                            {
                                let _ = media_reader.send(MediaEvent::Screen { pts_us, frame });
                            }
                        }
                        "audio_opus" => {
                            if let (Some(pts), Some(b64)) = (ev.pts_us, ev.opus_b64)
                                && let (Ok(pts_us), Ok(opus)) =
                                    (pts.parse::<i64>(), STANDARD.decode(b64))
                            {
                                let _ = media_reader.send(MediaEvent::AudioOpus { pts_us, opus });
                            }
                        }
                        "media_error" => {
                            if let Some(err) = ev.error {
                                let _ = media_reader.send(MediaEvent::Error(err));
                            }
                        }
                        _ => {}
                    }
                }
            }
        });

        Ok(BridgeProcess {
            stdin,
            child,
            lacks_recording: false,
        })
    }

    /// Replaces the bridge. Its captures ended with it, so tell a session that shows windows.
    fn restart(&self, process: &mut BridgeProcess) -> Result<(), DaemonError> {
        *process = Self::start_child(
            &self.bridge_bin,
            &self.helper_bin,
            &self.pending,
            &self.media_tx,
        )?;
        self.capture_lost.store(true, Ordering::Relaxed);
        let mode = *self.video_mode.lock().unwrap();
        for (holds, mut said) in [
            (
                self.keep_awake.load(Ordering::Relaxed),
                json!({"op": "keep_awake", "enabled": true}),
            ),
            (
                mode != VideoMode::default(),
                json!({"op": "set_video_mode", "mode": mode}),
            ),
            (
                self.screen_codec.load(Ordering::Relaxed),
                json!({"op": "set_screen_codec", "enabled": true}),
            ),
        ] {
            if holds {
                // A bridge that does not take this has ended, and the next write finds that out.
                said["id"] = json!(self.next_id.fetch_add(1, Ordering::Relaxed));
                let _ = writeln!(process.stdin, "{said}").and_then(|()| process.stdin.flush());
            }
        }
        let stopped = MediaEvent::Error("the capture program restarted".into());
        let _ = self.media_tx.send(stopped);
        Ok(())
    }

    fn write_line_supervised(&self, line: &str) -> Result<(), DaemonError> {
        let mut proc = self.process.lock().unwrap();
        let needs_restart = matches!(proc.child.try_wait(), Ok(Some(_)) | Err(_));
        if needs_restart {
            self.restart(&mut proc)?;
        }
        if let Err(err) = proc
            .stdin
            .write_all(line.as_bytes())
            .and_then(|_| proc.stdin.flush())
        {
            self.restart(&mut proc)?;
            proc.stdin
                .write_all(line.as_bytes())
                .and_then(|_| proc.stdin.flush())
                .map_err(|_| DaemonError::Bridge(err.to_string()))?;
        }
        Ok(())
    }

    fn send_fire_and_forget(&self, mut payload: Value) -> Result<(), DaemonError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        payload["id"] = json!(id);
        let mut line =
            serde_json::to_string(&payload).map_err(|e| DaemonError::Bridge(e.to_string()))?;
        line.push('\n');
        self.write_line_supervised(&line)
    }

    fn call(&self, payload: Value) -> Result<Option<Value>, DaemonError> {
        self.call_with_timeout(payload, Duration::from_secs(12))
    }

    fn call_with_timeout(
        &self,
        mut payload: Value,
        timeout: Duration,
    ) -> Result<Option<Value>, DaemonError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        payload["id"] = json!(id);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);

        let mut line =
            serde_json::to_string(&payload).map_err(|e| DaemonError::Bridge(e.to_string()))?;
        line.push('\n');
        if let Err(e) = self.write_line_supervised(&line) {
            self.pending.lock().unwrap().remove(&id);
            return Err(e);
        }

        let resp = rx.recv_timeout(timeout).map_err(|e| {
            self.pending.lock().unwrap().remove(&id);
            DaemonError::Bridge(format!("bridge call timeout: {e}"))
        })?;
        if resp.ok {
            Ok(resp.data)
        } else {
            Err(DaemonError::Bridge(
                resp.error.unwrap_or_else(|| "bridge call failed".into()),
            ))
        }
    }
}

fn window_action_request(pid: i32, window_id: u32, action: &InjectedAction) -> Value {
    let normalized = |coordinate: f64| (coordinate / WINDOW_INPUT_EXTENT).clamp(0.0, 1.0);
    let action = match action {
        InjectedAction::Move { x, y, .. } => json!({
            "type": "move", "x": normalized(*x), "y": normalized(*y),
        }),
        InjectedAction::Button {
            x,
            y,
            button,
            pressed,
            ..
        } => json!({
            "type": "button", "x": normalized(*x), "y": normalized(*y),
            "button": match button {
                MouseButtonKind::Left => "left",
                MouseButtonKind::Right => "right",
                MouseButtonKind::Middle => "middle",
            },
            "down": pressed,
        }),
        InjectedAction::Wheel {
            dx, dy, precise, ..
        } => json!({
            "type": "wheel", "dx": dx, "dy": dy, "precise": precise,
        }),
        // The Windows bridge takes no text with a key. Composed text arrives on its own.
        InjectedAction::Key {
            key_code,
            modifiers,
            down,
            ..
        } => json!({
            "type": "key", "keyCode": key_code, "modifiers": modifiers, "down": down,
        }),
        InjectedAction::UnicodeText(text) => json!({"type": "text", "text": text}),
    };
    json!({"op": "inject_window_action", "pid": pid, "windowID": window_id, "action": action})
}

fn input_request(action: &InjectedAction) -> Value {
    match action {
        InjectedAction::Move { x, y, .. } => json!({"op": "inject_move", "x": x, "y": y}),
        InjectedAction::Button {
            x,
            y,
            button,
            pressed,
            clicks,
        } => json!({
            "op": "inject_button",
            "x": x,
            "y": y,
            "button": match button {
                MouseButtonKind::Left => "left",
                MouseButtonKind::Right => "right",
                MouseButtonKind::Middle => "middle",
            },
            "down": pressed,
            "clicks": clicks,
        }),
        InjectedAction::Wheel {
            dx,
            dy,
            precise,
            scale,
        } => {
            let points = scale.unwrap_or(1.0);
            json!({
                "op": "inject_wheel",
                "dx": dx * points,
                "dy": dy * points,
                "precise": precise,
                // Otherwise the bridge scales them by the picture it sends.
                "points": scale.is_some(),
            })
        }
        InjectedAction::Key {
            key_code,
            modifiers,
            down,
            text,
        } => json!({
            "op": "inject_key",
            "keyCode": key_code,
            "modifiers": modifiers,
            "down": down,
            "text": text,
        }),
        InjectedAction::UnicodeText(text) => json!({"op": "inject_text", "text": text}),
    }
}

fn modes_from_plan(plan: &DisplayModePlan) -> (Vec<BridgeModeSpec>, i64, u32, u32) {
    let modes: Vec<BridgeModeSpec> = plan
        .registration_order
        .iter()
        .map(|m| BridgeModeSpec {
            width: m.width as i64,
            height: m.height as i64,
            refresh_rate: 60.0,
        })
        .collect();
    let target_h = ((plan.base_width as f64) * plan.ratio).round() as i64;
    let max_w = plan
        .registration_order
        .iter()
        .map(|m| m.width * 2)
        .max()
        .unwrap_or((plan.base_width * 2).max(1080));
    let max_h = plan
        .registration_order
        .iter()
        .map(|m| m.height * 2)
        .max()
        .unwrap_or(((target_h.max(525) as u32) * 2).max(1900));
    (modes, target_h, max_w, max_h)
}

impl SystemBridge for SubprocessSystemBridge {
    fn check_permissions(&self) -> Result<BridgePermissions, DaemonError> {
        self.check_session_status()
            .map(|(permissions, _)| permissions)
    }

    fn check_session_status(&self) -> Result<(BridgePermissions, Option<bool>), DaemonError> {
        let _checking = self.checking.lock().unwrap();
        let val = self
            .call(json!({"op": "check_permissions"}))?
            .ok_or_else(|| DaemonError::Bridge("missing check_permissions data".into()))?;
        let active = val["desktopCaptureActive"].as_bool();
        // A bridge that says nothing of one has no privacy screen.
        self.privacy_dropped.store(
            val["privacyScreen"].as_bool() != Some(true),
            Ordering::Relaxed,
        );
        if val["captureEndedBySystem"].as_bool() == Some(true) {
            self.capture_lost.store(true, Ordering::Relaxed);
        }
        let pair_stopped = val["pairStoppedByUser"].as_bool() == Some(true);
        self.pair_stopped.store(pair_stopped, Ordering::Relaxed);
        let permissions: BridgePermissions =
            serde_json::from_value(val).map_err(|e| DaemonError::Bridge(e.to_string()))?;
        let mut process = self.process.lock().unwrap();
        if process.lacks_recording && permissions.screen_recording {
            // macOS may refuse the picture to a process that was running before access was granted.
            let _ = process.child.kill();
            let _ = process.child.wait();
            self.restart(&mut process)?;
        }
        process.lacks_recording = !permissions.screen_recording;
        Ok((permissions, active))
    }

    fn list_display_modes(&self) -> Result<Vec<SavedDisplayModeRecord>, DaemonError> {
        let val = self
            .call(json!({"op": "list_display_modes"}))?
            .unwrap_or_else(|| json!([]));
        let list: Vec<BridgeSavedMode> =
            serde_json::from_value(val).map_err(|e| DaemonError::Bridge(e.to_string()))?;
        Ok(list
            .into_iter()
            .map(|m| SavedDisplayModeRecord {
                display_id: m.display_id,
                mode_json: serde_json::to_string(&m).unwrap_or_default(),
                saved_at: 0,
            })
            .collect())
    }

    fn list_apps(&self) -> Result<Vec<AppSummary>, DaemonError> {
        let value = self
            .call(json!({"op": "list_apps"}))?
            .ok_or_else(|| DaemonError::Bridge("missing application list".into()))?;
        serde_json::from_value(value).map_err(|e| DaemonError::Bridge(e.to_string()))
    }

    fn launch_app(&self, app_id: &str) -> Result<i32, DaemonError> {
        let value = self
            .call(json!({"op": "launch_app", "appId": app_id}))?
            .ok_or_else(|| DaemonError::Bridge("missing application PID".into()))?;
        value
            .as_i64()
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|pid| *pid > 0)
            .ok_or_else(|| DaemonError::Bridge("invalid application PID".into()))
    }

    fn list_windows(
        &self,
        virtual_display_id: Option<u32>,
    ) -> Result<Vec<WindowSnapshot>, DaemonError> {
        let val = self
            .call(json!({"op": "list_windows", "displayID": virtual_display_id}))?
            .unwrap_or_else(|| json!([]));
        serde_json::from_value(val).map_err(|e| DaemonError::Bridge(e.to_string()))
    }

    fn display_bounds(&self, display_id: u32) -> Result<DisplayRect, DaemonError> {
        let val = self
            .call(json!({"op": "display_bounds", "displayID": display_id}))?
            .ok_or_else(|| DaemonError::Bridge("missing display_bounds data".into()))?;
        serde_json::from_value(val).map_err(|e| DaemonError::Bridge(e.to_string()))
    }

    fn create_virtual_display(
        &self,
        plan: &DisplayModePlan,
        name: &str,
    ) -> Result<u32, DaemonError> {
        let (modes, target_h, max_w, max_h) = modes_from_plan(plan);
        let val = self
            .call(json!({
                "op": "create_virtual_display",
                "name": name,
                "modes": modes,
                "targetWidth": plan.base_width,
                "targetHeight": target_h,
                "maxPixelsWide": max_w,
                "maxPixelsHigh": max_h,
            }))?
            .ok_or_else(|| DaemonError::Bridge("missing display id".into()))?;
        val.as_u64()
            .map(|v| v as u32)
            .ok_or_else(|| DaemonError::Bridge("invalid display id".into()))
    }

    fn reshape_virtual_display(
        &self,
        display_id: u32,
        plan: &DisplayModePlan,
    ) -> Result<(), DaemonError> {
        let (modes, target_h, _, _) = modes_from_plan(plan);
        let val = self
            .call(json!({
                "op": "reshape_virtual_display",
                "displayID": display_id,
                "modes": modes,
                "targetWidth": plan.base_width,
                "targetHeight": target_h,
            }))?
            .unwrap_or(Value::Bool(false));
        if val.as_bool() == Some(true) {
            Ok(())
        } else {
            Err(DaemonError::Bridge("reshape_virtual_display failed".into()))
        }
    }

    fn move_window(
        &self,
        pid: i32,
        window_id: u32,
        display_id: u32,
        bottom_inset: f64,
        font_steps: i32,
    ) -> Result<bool, DaemonError> {
        let val = self
            .call(json!({
                "op": "move_window",
                "pid": pid,
                "windowID": window_id,
                "displayID": display_id,
                "bottomSafeInset": bottom_inset,
                "fontSteps": font_steps,
            }))?
            .unwrap_or(Value::Bool(false));
        Ok(val.as_bool().unwrap_or(false))
    }

    fn undo_font(&self, pid: i32, window_id: u32, steps: i32) -> Result<(), DaemonError> {
        self.call(json!({
            "op": "undo_font",
            "pid": pid,
            "windowID": window_id,
            "fontSteps": steps,
        }))?;
        Ok(())
    }

    fn restore_window(&self, record: &PlacedWindowRecord) -> Result<bool, DaemonError> {
        let val = self
            .call(json!({
                "op": "restore_window",
                "restoreWindow": {
                    "pid": record.pid,
                    "windowID": record.window_id,
                    "origX": record.orig_x,
                    "origY": record.orig_y,
                    "origW": record.orig_w,
                    "origH": record.orig_h,
                    "wasFullscreen": record.was_fullscreen,
                    "wasMinimized": record.was_minimized,
                }
            }))?
            .unwrap_or(Value::Bool(false));
        Ok(val.as_bool().unwrap_or(false))
    }

    fn restore_display_mode(&self, mode: &SavedDisplayModeRecord) -> Result<bool, DaemonError> {
        let parsed: Value = serde_json::from_str(&mode.mode_json)
            .map_err(|e| DaemonError::Bridge(e.to_string()))?;
        let val = self
            .call(json!({
                "op": "restore_display_mode",
                "savedMode": parsed,
            }))?
            .unwrap_or(Value::Bool(false));
        Ok(val.as_bool().unwrap_or(false))
    }

    fn retire_virtual_display(&self, screen_id: u32) -> Result<bool, DaemonError> {
        let val = self
            .call(json!({
                "op": "retire_virtual_display",
                "displayID": screen_id,
            }))?
            .unwrap_or(Value::Bool(false));
        Ok(val.as_bool().unwrap_or(false))
    }

    fn inject_action(&self, action: &InjectedAction) -> Result<(), DaemonError> {
        self.send_fire_and_forget(input_request(action))
    }

    fn inject_at_lock_screen(&self, action: &InjectedAction) -> Result<(), DaemonError> {
        let mut request = input_request(action);
        request["onlyLocked"] = true.into();
        self.send_fire_and_forget(request)
    }

    fn captures_windows(&self) -> bool {
        cfg!(target_os = "windows")
    }

    fn shows_lock_screen(&self) -> bool {
        // The Windows bridge captures single windows, and its secure desktop is out of reach.
        !self.captures_windows()
    }

    fn privacy_screen_dropped(&self) -> bool {
        self.privacy_dropped.load(Ordering::Relaxed)
    }

    fn set_privacy_screen(&self, enabled: bool) -> Result<bool, DaemonError> {
        self.call(json!({"op": "privacy_screen", "enabled": enabled}))?
            .and_then(|data| data.as_bool())
            .ok_or_else(|| DaemonError::Bridge("privacy screen not confirmed".into()))
    }

    fn start_window_pair(
        &self,
        display: u32,
        windows: &[PairWindow; 2],
    ) -> Result<(), DaemonError> {
        let targets = windows.map(|w| {
            json!({
                "pid": w.pid, "windowID": w.window_id, "width": w.width, "height": w.height,
            })
        });
        let ready = self.call(json!({
            "op": "start_window_pair", "displayID": display, "windows": targets,
        }))?;
        if ready != Some(Value::Bool(true)) {
            return Err(DaemonError::Bridge("window pair not ready".into()));
        }
        Ok(())
    }

    fn pair_input(&self, window: &PairWindow, action: &PairAction) -> Result<(), DaemonError> {
        let applied = self.call_with_timeout(json!({
            "op": "pair_input", "pid": window.pid, "windowID": window.window_id, "action": action,
        }), Duration::from_secs(2))?;
        if applied != Some(Value::Bool(true)) {
            return Err(DaemonError::Bridge("window input rejected".into()));
        }
        Ok(())
    }

    fn start_window_media(&self, pid: i32, window_id: u32) -> Result<(), DaemonError> {
        let ready = self.call(json!({
            "op": "start_window_media",
            "pid": pid,
            "windowID": window_id,
        }))?;
        if ready.as_ref().and_then(Value::as_bool) != Some(true) {
            return Err(DaemonError::Bridge(
                "window capture did not become ready".into(),
            ));
        }
        Ok(())
    }

    fn inject_window_action(
        &self,
        pid: i32,
        window_id: u32,
        action: &InjectedAction,
    ) -> Result<(), DaemonError> {
        // Like the macOS path, input injection is fire-and-forget: waiting for
        // the bridge's reply would block the daemon lock for the whole
        // round trip on every click, wheel tick and key press.
        self.send_fire_and_forget(window_action_request(pid, window_id, action))
    }

    fn start_media(&self, display_id: u32, width: u32, height: u32) -> Result<(), DaemonError> {
        self.call(json!({
            "op": "start_media",
            "displayID": display_id,
            "encodeWidth": width,
            "encodeHeight": height,
        }))?;
        self.capture_lost.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn reconfigure_media(
        &self,
        display_id: u32,
        width: u32,
        height: u32,
    ) -> Result<(), DaemonError> {
        self.call(json!({
            "op": "reconfigure_media",
            "displayID": display_id,
            "encodeWidth": width,
            "encodeHeight": height,
        }))?;
        self.capture_lost.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn stop_media(&self) -> Result<(), DaemonError> {
        self.call(json!({"op": "stop_media"}))?;
        Ok(())
    }

    fn capture_lost(&self) -> bool {
        self.capture_lost.load(Ordering::Relaxed)
    }

    fn pair_stopped_by_user(&self) -> bool {
        self.pair_stopped.load(Ordering::Relaxed)
    }

    fn request_keyframe(&self) -> Result<(), DaemonError> {
        // Keep bridge rejections visible so FIR state is not committed for a
        // request that was never accepted. Bound the wait independently of the
        // 12-second control RPC timeout so a wedged bridge cannot stall RTCP
        // reads for that long.
        self.call_with_timeout(
            json!({"op": "request_keyframe"}),
            Duration::from_millis(500),
        )
        .map(|_| ())
    }

    fn reset_video(&self) -> Result<(), DaemonError> {
        // The next controller starts on auto, and has yet to say that it reads the screen stream.
        *self.video_mode.lock().unwrap() = VideoMode::default();
        self.screen_codec.store(false, Ordering::Relaxed);
        self.send_fire_and_forget(json!({"op": "reset_video"}))
    }

    fn set_video_mode(&self, mode: VideoMode) -> Result<(), DaemonError> {
        *self.video_mode.lock().unwrap() = mode;
        self.send_fire_and_forget(json!({"op": "set_video_mode", "mode": mode}))
    }

    fn set_bitrate(&self, bits_per_second: u32) -> Result<(), DaemonError> {
        self.send_fire_and_forget(json!({"op": "set_bitrate", "bitrateBps": bits_per_second}))
    }

    fn show_pointer(&self, visible: bool) -> Result<(), DaemonError> {
        self.send_fire_and_forget(json!({"op": "show_pointer", "visible": visible}))
    }

    fn set_screen_codec(&self, enabled: bool) -> Result<(), DaemonError> {
        self.screen_codec.store(enabled, Ordering::Relaxed);
        self.send_fire_and_forget(json!({"op": "set_screen_codec", "enabled": enabled}))
    }

    fn screen_ack(&self, seq: u32) -> Result<(), DaemonError> {
        self.send_fire_and_forget(json!({"op": "screen_ack", "seq": seq}))
    }

    fn screen_resend(&self, first: u32, last: u32) -> Result<(), DaemonError> {
        self.send_fire_and_forget(json!({"op": "screen_resend", "first": first, "last": last}))
    }

    fn screen_restart(&self) -> Result<(), DaemonError> {
        self.send_fire_and_forget(json!({"op": "screen_restart"}))
    }

    fn set_keep_awake(&self, enabled: bool) -> Result<(), DaemonError> {
        self.keep_awake.store(enabled, Ordering::Relaxed);
        self.send_fire_and_forget(json!({"op": "keep_awake", "enabled": enabled}))
    }

    fn renew_keep_awake(&self) -> Result<(), DaemonError> {
        if !self.keep_awake.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.send_fire_and_forget(json!({"op": "keep_awake", "enabled": true}))
    }

    fn syncs_clipboard(&self) -> bool {
        // Only the Mac bridge reads a clipboard.
        !self.captures_windows()
    }

    fn clipboard_count(&self) -> Result<i64, DaemonError> {
        let count = self.call(json!({"op": "clipboard_count"}))?;
        count
            .and_then(|count| count.as_i64())
            .ok_or_else(|| DaemonError::Bridge("no clipboard count".into()))
    }

    fn clipboard_asks(&self) -> bool {
        let asks = self.call(json!({"op": "clipboard_asks"}));
        matches!(asks, Ok(Some(asks)) if asks == true)
    }

    fn clipboard_read(&self, directory: &Path) -> Result<Option<Clip>, DaemonError> {
        let request = json!({"op": "clipboard_read", "directory": directory});
        self.call_with_timeout(request, CLIPBOARD_TIMEOUT)?
            .filter(|clip| !clip.is_null())
            .map(|clip| {
                serde_json::from_value(clip).map_err(|e| DaemonError::Bridge(e.to_string()))
            })
            .transpose()
    }

    fn clipboard_write(&self, clip: &Clip, count: i64) -> Result<Option<i64>, DaemonError> {
        let request = json!({"op": "clipboard_write", "clip": clip, "count": count});
        let written = self.call_with_timeout(request, CLIPBOARD_TIMEOUT)?;
        Ok(written.and_then(|count| count.as_i64()))
    }

    fn set_clipboard(&self, text: &str) -> Result<(), DaemonError> {
        self.call(json!({"op": "set_clipboard", "text": text}))?;
        Ok(())
    }

    fn release_stuck_inputs_on_recovery(&self) -> Result<(), DaemonError> {
        self.call(json!({"op": "release_stuck_inputs"}))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;

    #[cfg(unix)]
    struct FakeBridgeFixture {
        dir: PathBuf,
        bridge: Option<SubprocessSystemBridge>,
    }

    #[cfg(unix)]
    impl FakeBridgeFixture {
        /// Runs a shell script as the bridge. The script may keep files in the folder it is given.
        fn start(script: impl FnOnce(&Path) -> String) -> Self {
            let name = format!("openuu-bridge-ipc-test-{:x}", rand::random::<u64>());
            let dir = std::env::temp_dir().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let mut fixture = Self { dir, bridge: None };
            let path = fixture.dir.join("fake-bridge.sh");
            // Copied by another process: had this one written the script, a test
            // forking on another thread could hold it open and fail the spawn.
            let draft = fixture.dir.join("fake-bridge.draft");
            std::fs::write(&draft, script(&fixture.dir)).unwrap();
            let copied = std::process::Command::new("cp")
                .args([&draft, &path])
                .status();
            assert!(copied.unwrap().success());
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            fixture.bridge = Some(SubprocessSystemBridge::spawn(&path, &path).unwrap());
            fixture
        }
    }

    #[cfg(unix)]
    impl Drop for FakeBridgeFixture {
        fn drop(&mut self) {
            if let Some(bridge) = self.bridge.take()
                && let Ok(mut proc) = bridge.process.lock()
            {
                let _ = proc.child.kill();
                let _ = proc.child.wait();
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// The canonical window-action wire shapes, shared with the Windows
    /// bridge.
    const EXAMPLES: &str = include_str!("../../../shared/window_action_examples.json");

    /// Every action this daemon sends must be one of the canonical shapes the
    /// bridge decodes.
    ///
    /// The bridge is a separate crate, so the shared file is the only thing
    /// that keeps the two field names in step: a rename on one side would
    /// otherwise make every key press fail to decode there.
    #[test]
    fn sent_window_actions_match_the_shared_wire_contract() {
        let examples: Vec<Value> = serde_json::from_str(EXAMPLES).unwrap();
        let actions = [
            InjectedAction::Move {
                x: WINDOW_INPUT_EXTENT / 2.0,
                y: WINDOW_INPUT_EXTENT / 4.0,
                dragged_button: None,
            },
            InjectedAction::Button {
                x: WINDOW_INPUT_EXTENT / 2.0,
                y: WINDOW_INPUT_EXTENT / 4.0,
                button: MouseButtonKind::Left,
                pressed: true,
                clicks: Some(2),
            },
            // A window on Windows has no points to measure in.
            InjectedAction::Wheel {
                dx: 0.0,
                dy: 3.0,
                precise: true,
                scale: Some(4.0),
            },
            InjectedAction::Key {
                key_code: 55,
                modifiers: 1 << 20,
                down: true,
                text: None,
            },
            InjectedAction::UnicodeText("hello".into()),
        ];
        for action in actions {
            let sent = window_action_request(91, 42, &action)["action"].clone();
            assert!(
                examples.contains(&sent),
                "the action {sent} is not one of the canonical shapes {examples:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn request_keyframe_surfaces_rejections_and_bounds_wait() {
        // Replies exercise both ack success and rejection; a later invocation
        // that is never answered checks the independent 500 ms deadline.
        let fixture = FakeBridgeFixture::start(|dir| {
            format!(
                "#!/bin/sh\nwhile IFS= read -r line; do\n  printf '%s\\n' \"$line\" >> '{}'\n  id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\\([0-9]*\\).*/\\1/p')\n  if [ -f '{}' ]; then\n    :\n  elif [ -f '{}' ]; then\n    printf '{{\"id\":%s,\"ok\":false,\"data\":null,\"error\":\"no capture is active\"}}\\n' \"${{id:-0}}\"\n  else\n    printf '{{\"id\":%s,\"ok\":true,\"data\":true,\"error\":null}}\\n' \"${{id:-0}}\"\n  fi\ndone\n",
                dir.join("stdin.log").display(),
                dir.join("silent").display(),
                dir.join("reject").display()
            )
        });
        let log = fixture.dir.join("stdin.log");
        let reject_flag = fixture.dir.join("reject");
        let bridge = fixture.bridge.as_ref().unwrap();

        bridge.request_keyframe().unwrap();
        std::fs::write(&reject_flag, "1").unwrap();
        let err = bridge
            .request_keyframe()
            .expect_err("bridge rejection must stay visible");
        assert!(err.to_string().contains("no capture is active"), "{err}");

        // An unresponsive bridge must fail within one second, not the normal
        // 12-second control RPC timeout, leaving the FIR sequence retryable.
        std::fs::write(fixture.dir.join("silent"), "1").unwrap();
        let started = std::time::Instant::now();
        let err = bridge
            .request_keyframe()
            .expect_err("unresponsive bridge must time out");
        assert!(err.to_string().contains("bridge call timeout"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        assert!(bridge.pending.lock().unwrap().is_empty());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        let recorded = loop {
            if let Ok(recorded) = std::fs::read_to_string(&log)
                && recorded.contains("\"op\":\"request_keyframe\"")
            {
                break recorded;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "expected request_keyframe line before deadline"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert!(
            recorded.contains("\"op\":\"request_keyframe\""),
            "{recorded}"
        );
        assert!(bridge.pending.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_turn_measured_in_points_is_not_scaled_again_by_the_bridge() {
        let fixture = FakeBridgeFixture::start(|dir| {
            format!("#!/bin/sh\ncat >> '{}'\n", dir.join("stdin.log").display())
        });
        let bridge = fixture.bridge.as_ref().unwrap();
        let turn = |scale| InjectedAction::Wheel {
            dx: 1.5,
            dy: -3.0,
            precise: true,
            scale,
        };
        bridge.inject_action(&turn(None)).unwrap();
        bridge.inject_action(&turn(Some(4.0))).unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let sent = loop {
            let log = std::fs::read_to_string(fixture.dir.join("stdin.log")).unwrap_or_default();
            let turns: Vec<Value> = log
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .filter(|sent: &Value| sent["op"] == "inject_wheel")
                .collect();
            if turns.len() == 2 {
                break turns;
            }
            assert!(std::time::Instant::now() < deadline, "{log}");
            std::thread::sleep(Duration::from_millis(10));
        };
        let expected = [(1.5, -3.0, false), (6.0, -12.0, true)];
        for (sent, (dx, dy, points)) in sent.iter().zip(expected) {
            assert_eq!(sent["dx"], json!(dx));
            assert_eq!(sent["dy"], json!(dy));
            assert_eq!(sent["precise"], json!(true));
            assert_eq!(sent["points"], json!(points));
        }
    }

    #[cfg(unix)]
    #[test]
    fn what_is_for_the_lock_screen_alone_is_marked_for_the_bridge() {
        let fixture = FakeBridgeFixture::start(|dir| {
            format!("#!/bin/sh\ncat >> '{}'\n", dir.join("stdin.log").display())
        });
        let bridge = fixture.bridge.as_ref().unwrap();
        let password = InjectedAction::UnicodeText("hunter2".into());
        let key = InjectedAction::Key {
            key_code: 0x24,
            modifiers: 0,
            down: true,
            text: None,
        };
        bridge.inject_action(&password).unwrap();
        bridge.inject_at_lock_screen(&password).unwrap();
        bridge.inject_at_lock_screen(&key).unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let sent = loop {
            let log = std::fs::read_to_string(fixture.dir.join("stdin.log")).unwrap_or_default();
            let sent: Vec<Value> = log
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .filter(|sent: &Value| sent["op"].as_str().unwrap().starts_with("inject_"))
                .collect();
            if sent.len() == 3 {
                break sent;
            }
            assert!(std::time::Instant::now() < deadline, "{log}");
            std::thread::sleep(Duration::from_millis(10));
        };
        let marked = |at: usize, op: &str| (sent[at]["op"] == op, &sent[at]["onlyLocked"]);
        assert_eq!(marked(0, "inject_text"), (true, &Value::Null));
        assert_eq!(marked(1, "inject_text"), (true, &json!(true)));
        assert_eq!(marked(2, "inject_key"), (true, &json!(true)));
        assert_eq!(sent[1]["text"], "hunter2");
        assert_eq!(sent[2]["keyCode"], 0x24);
    }

    #[cfg(unix)]
    #[test]
    fn a_new_bitrate_reaches_the_bridge() {
        let fixture = FakeBridgeFixture::start(|dir| {
            format!("#!/bin/sh\ncat >> '{}'\n", dir.join("stdin.log").display())
        });
        let bridge = fixture.bridge.as_ref().unwrap();
        bridge.set_bitrate(750_000).unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let line = loop {
            let log = std::fs::read_to_string(fixture.dir.join("stdin.log")).unwrap_or_default();
            if log.ends_with('\n') {
                break log;
            }
            assert!(std::time::Instant::now() < deadline, "nothing was sent");
            std::thread::sleep(Duration::from_millis(10));
        };
        let sent: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(sent["op"], "set_bitrate");
        assert_eq!(sent["bitrateBps"], 750_000);

        bridge.set_video_mode(VideoMode::Smooth).unwrap();
        let line = loop {
            let log = std::fs::read_to_string(fixture.dir.join("stdin.log")).unwrap_or_default();
            if log.lines().count() == 2 && log.ends_with('\n') {
                break log.lines().nth(1).unwrap().to_owned();
            }
            assert!(std::time::Instant::now() < deadline, "no mode was sent");
            std::thread::sleep(Duration::from_millis(10));
        };
        let sent: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(sent["op"], "set_video_mode");
        assert_eq!(sent["mode"], "smooth");
    }

    #[cfg(unix)]
    #[test]
    fn what_the_controller_lacks_of_the_screen_stream_is_asked_of_the_bridge() {
        let fixture = FakeBridgeFixture::start(|dir| {
            format!("#!/bin/sh\ncat >> '{}'\n", dir.join("stdin.log").display())
        });
        let bridge = fixture.bridge.as_ref().unwrap();
        bridge.screen_resend(7, u32::MAX).unwrap();
        bridge.screen_restart().unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let log = loop {
            let log = std::fs::read_to_string(fixture.dir.join("stdin.log")).unwrap_or_default();
            if log.lines().count() == 2 && log.ends_with('\n') {
                break log;
            }
            assert!(std::time::Instant::now() < deadline, "only sent: {log:?}");
            std::thread::sleep(Duration::from_millis(10));
        };
        let sent: Vec<Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(sent[0]["op"], "screen_resend");
        assert_eq!(sent[0]["first"], 7);
        assert_eq!(sent[0]["last"], u32::MAX);
        assert_eq!(sent[1]["op"], "screen_restart");
    }

    #[cfg(unix)]
    #[test]
    fn a_bridge_that_replaces_another_is_told_again_to_keep_awake() {
        let fixture = FakeBridgeFixture::start(|dir| {
            format!(
                "#!/bin/sh\nwhile IFS= read -r line; do\n  printf '%s\\n' \"$line\" >> '{}'\ndone\n",
                dir.join("stdin.log").display()
            )
        });
        let bridge = fixture.bridge.as_ref().unwrap();
        let sent = |count: usize| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let log =
                    std::fs::read_to_string(fixture.dir.join("stdin.log")).unwrap_or_default();
                if log.lines().count() >= count && log.ends_with('\n') {
                    let told = |line| {
                        let line: Value = serde_json::from_str(line).unwrap();
                        format!("{} {}", line["op"].as_str().unwrap(), line["enabled"])
                    };
                    break log.lines().map(told).collect::<Vec<_>>();
                }
                assert!(std::time::Instant::now() < deadline, "{log}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let end_bridge = || {
            let mut process = bridge.process.lock().unwrap();
            process.child.kill().unwrap();
            process.child.wait().unwrap();
        };

        bridge.set_keep_awake(true).unwrap();
        sent(1);
        end_bridge();
        // The new one is told on starting, then by the renewal that started it.
        bridge.renew_keep_awake().unwrap();
        assert_eq!(sent(3), ["keep_awake true"; 3]);

        bridge.set_keep_awake(false).unwrap();
        sent(4);
        end_bridge();
        bridge.renew_keep_awake().unwrap();
        bridge.set_bitrate(750_000).unwrap();
        assert_eq!(sent(5)[3..], ["keep_awake false", "set_bitrate null"]);
    }

    /// It can be replaced within a session, on a locked Mac, and the controller says only once what
    /// it reads and which pictures the person there chose.
    #[cfg(unix)]
    #[test]
    fn a_bridge_that_replaces_another_is_told_again_of_the_pictures_until_the_next_peer() {
        let fixture = FakeBridgeFixture::start(|dir| {
            format!(
                "#!/bin/sh\nwhile IFS= read -r line; do\n  printf '%s\\n' \"$line\" >> '{}'\ndone\n",
                dir.join("stdin.log").display()
            )
        });
        let bridge = fixture.bridge.as_ref().unwrap();
        let sent = |count: usize| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let log =
                    std::fs::read_to_string(fixture.dir.join("stdin.log")).unwrap_or_default();
                if log.lines().count() >= count && log.ends_with('\n') {
                    let told = |line| {
                        let line: Value = serde_json::from_str(line).unwrap();
                        let what = line.get("mode").unwrap_or(&line["enabled"]);
                        format!("{} {what}", line["op"].as_str().unwrap())
                    };
                    break log.lines().map(told).collect::<Vec<_>>();
                }
                assert!(std::time::Instant::now() < deadline, "{log}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        // Whatever is written next starts the new one.
        let replace_bridge = || {
            let mut process = bridge.process.lock().unwrap();
            process.child.kill().unwrap();
            process.child.wait().unwrap();
            drop(process);
            bridge.set_bitrate(750_000).unwrap();
        };

        bridge.set_screen_codec(true).unwrap();
        bridge.set_video_mode(VideoMode::Smooth).unwrap();
        sent(2);
        replace_bridge();
        assert_eq!(
            sent(5)[2..],
            [
                "set_video_mode \"smooth\"",
                "set_screen_codec true",
                "set_bitrate null"
            ]
        );

        // The next controller has chosen nothing, and has not said yet what it reads.
        bridge.reset_video().unwrap();
        sent(6);
        replace_bridge();
        assert_eq!(sent(7)[5..], ["reset_video null", "set_bitrate null"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_capture_the_system_ended_was_not_stopped_by_anyone() {
        let fixture = FakeBridgeFixture::start(|_| {
            "#!/bin/sh\nwhile IFS= read -r line; do\n  id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\\([0-9]*\\).*/\\1/p')\n  printf '{\"id\":%s,\"ok\":true,\"data\":{\"screenRecording\":true,\"accessibility\":true,\"screenLocked\":false,\"desktopCaptureActive\":false,\"captureEndedBySystem\":true},\"error\":null}\\n' \"$id\"\ndone\n"
                .into()
        });
        let bridge = fixture.bridge.as_ref().unwrap();
        assert!(!bridge.capture_lost());
        assert_eq!(bridge.check_session_status().unwrap().1, Some(false));
        assert!(bridge.capture_lost());
    }

    #[cfg(unix)]
    #[test]
    fn a_window_pair_the_person_stopped_is_seen_with_the_status() {
        let fixture = FakeBridgeFixture::start(|_| {
            "#!/bin/sh\nwhile IFS= read -r line; do\n  id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\\([0-9]*\\).*/\\1/p')\n  printf '{\"id\":%s,\"ok\":true,\"data\":{\"screenRecording\":true,\"accessibility\":true,\"screenLocked\":false,\"desktopCaptureActive\":false,\"pairStoppedByUser\":true},\"error\":null}\\n' \"$id\"\ndone\n"
                .into()
        });
        let bridge = fixture.bridge.as_ref().unwrap();
        assert!(!bridge.pair_stopped_by_user());
        bridge.check_session_status().unwrap();
        assert!(bridge.pair_stopped_by_user());
    }

    #[cfg(unix)]
    #[test]
    fn a_bridge_says_when_nothing_covers_the_screens() {
        let fixture = FakeBridgeFixture::start(|_| {
            "#!/bin/sh\nwhile IFS= read -r line; do\n  id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\\([0-9]*\\).*/\\1/p')\n  printf '{\"id\":%s,\"ok\":true,\"data\":{\"screenRecording\":true,\"accessibility\":true,\"screenLocked\":false,\"privacyScreen\":false},\"error\":null}\\n' \"$id\"\ndone\n"
                .into()
        });
        let bridge = fixture.bridge.as_ref().unwrap();
        assert!(!bridge.privacy_screen_dropped());
        bridge.check_session_status().unwrap();
        assert!(bridge.privacy_screen_dropped());
    }

    #[cfg(unix)]
    #[test]
    fn a_bridge_with_no_privacy_screen_covers_nothing() {
        // As the Windows bridge answers.
        let fixture = FakeBridgeFixture::start(|_| {
            "#!/bin/sh\nwhile IFS= read -r line; do\n  id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\\([0-9]*\\).*/\\1/p')\n  printf '{\"id\":%s,\"ok\":true,\"data\":{\"screenRecording\":true,\"accessibility\":true,\"screenLocked\":false},\"error\":null}\\n' \"$id\"\ndone\n"
                .into()
        });
        let bridge = fixture.bridge.as_ref().unwrap();
        bridge.check_session_status().unwrap();
        assert!(bridge.privacy_screen_dropped());
    }

    #[cfg(unix)]
    #[test]
    fn a_replaced_bridge_has_lost_the_capture_until_it_captures_again() {
        let fixture = FakeBridgeFixture::start(|_| {
            "#!/bin/sh\nwhile IFS= read -r line; do\n  id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\\([0-9]*\\).*/\\1/p')\n  printf '{\"id\":%s,\"ok\":true,\"data\":true,\"error\":null}\\n' \"$id\"\ndone\n"
                .into()
        });
        let bridge = fixture.bridge.as_ref().unwrap();
        let end_bridge = || {
            let mut process = bridge.process.lock().unwrap();
            process.child.kill().unwrap();
            process.child.wait().unwrap();
        };
        bridge.start_media(0, 2, 2).unwrap();
        assert!(!bridge.capture_lost());

        end_bridge();
        bridge.set_bitrate(750_000).unwrap();
        assert!(bridge.capture_lost());
        bridge.reconfigure_media(0, 2, 2).unwrap();
        assert!(!bridge.capture_lost());

        // The write that finds it gone may be the one that starts the capture.
        end_bridge();
        bridge.start_media(0, 2, 2).unwrap();
        assert!(!bridge.capture_lost());
    }

    #[cfg(unix)]
    #[test]
    fn a_desktop_click_reaches_the_bridge_with_its_count() {
        let fixture = FakeBridgeFixture::start(|dir| {
            format!(
                "#!/bin/sh\nwhile IFS= read -r line; do\n  printf '%s\\n' \"$line\" >> '{}'\ndone\n",
                dir.join("stdin.log").display()
            )
        });
        fixture
            .bridge
            .as_ref()
            .unwrap()
            .inject_action(&InjectedAction::Button {
                x: 12.0,
                y: 34.0,
                button: MouseButtonKind::Left,
                pressed: true,
                clicks: Some(2),
            })
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        let line = loop {
            if let Ok(recorded) = std::fs::read_to_string(fixture.dir.join("stdin.log"))
                && recorded.ends_with('\n')
            {
                break recorded;
            }
            assert!(std::time::Instant::now() < deadline, "no line arrived");
            std::thread::sleep(Duration::from_millis(10));
        };
        let line: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(line["op"], "inject_button");
        assert_eq!(line["clicks"], 2);
    }

    #[cfg(unix)]
    #[test]
    fn a_typing_key_reaches_the_bridge_with_its_text() {
        let fixture = FakeBridgeFixture::start(|dir| {
            format!("#!/bin/sh\ncat >> '{}'\n", dir.join("stdin.log").display())
        });
        fixture
            .bridge
            .as_ref()
            .unwrap()
            .inject_action(&InjectedAction::Key {
                key_code: 16,
                modifiers: 0,
                down: true,
                text: Some("z".into()),
            })
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let line = loop {
            let log = std::fs::read_to_string(fixture.dir.join("stdin.log")).unwrap_or_default();
            if log.ends_with('\n') {
                break log;
            }
            assert!(std::time::Instant::now() < deadline, "no line arrived");
            std::thread::sleep(Duration::from_millis(10));
        };
        let line: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(line["op"], "inject_key");
        assert_eq!(line["keyCode"], 16);
        assert_eq!(line["text"], "z");
    }

    #[cfg(unix)]
    #[test]
    fn newly_granted_screen_recording_restarts_the_bridge_once() {
        let fixture = FakeBridgeFixture::start(|dir| {
            format!(
                "#!/bin/sh\necho start >> '{}'\nwhile IFS= read -r line; do\n  id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\\([0-9]*\\).*/\\1/p')\n  granted=false; [ -f '{}' ] && granted=true\n  sleep 0.2\n  printf '{{\"id\":%s,\"ok\":true,\"data\":{{\"screenRecording\":%s,\"accessibility\":true,\"screenLocked\":false}},\"error\":null}}\\n' \"$id\" \"$granted\"\ndone\n",
                dir.join("starts").display(),
                dir.join("granted").display()
            )
        });
        let bridge = fixture.bridge.as_ref().unwrap();
        let recording = || bridge.check_permissions().unwrap().screen_recording;
        let starts = || {
            let log = std::fs::read_to_string(fixture.dir.join("starts")).unwrap();
            log.lines().count()
        };

        assert!(!recording() && !recording());
        assert_eq!(starts(), 1);
        let mut events = bridge.media_tx.subscribe();
        std::fs::write(fixture.dir.join("granted"), "").unwrap();
        // The app and the service can ask at the same moment.
        std::thread::scope(|scope| {
            let other = scope.spawn(recording);
            assert!(recording() && other.join().unwrap());
        });
        assert!(recording());
        assert_eq!(starts(), 2);
        std::fs::remove_file(fixture.dir.join("granted")).unwrap();
        assert!(!recording());
        assert_eq!(starts(), 2);
        // A session that shows windows has to learn that its pictures ended, once.
        assert!(matches!(events.try_recv(), Ok(MediaEvent::Error(_))));
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn window_input_preserves_target_and_normalizes_coordinates() {
        let button = InjectedAction::Button {
            x: WINDOW_INPUT_EXTENT / 2.0,
            y: WINDOW_INPUT_EXTENT - 1.0,
            button: MouseButtonKind::Right,
            pressed: true,
            clicks: None,
        };
        assert_eq!(
            window_action_request(91, 42, &button),
            json!({
                "op": "inject_window_action", "pid": 91, "windowID": 42,
                "action": {"type": "button", "x": 0.5,
                    "y": 65535.0 / 65536.0, "button": "right", "down": true},
            })
        );
        let key = InjectedAction::Key {
            key_code: 55,
            modifiers: 1 << 20,
            down: false,
            text: None,
        };
        assert_eq!(
            window_action_request(91, 42, &key)["action"],
            json!({"type": "key", "keyCode": 55, "modifiers": 1 << 20, "down": false})
        );
        // A typing key is pressed like any other, so that it can be held and released.
        let typed = InjectedAction::Key {
            key_code: 16,
            modifiers: 0,
            down: true,
            text: Some("z".into()),
        };
        assert_eq!(
            window_action_request(91, 42, &typed)["action"],
            json!({"type": "key", "keyCode": 16, "modifiers": 0, "down": true})
        );
        let composed = InjectedAction::UnicodeText("中".into());
        assert_eq!(
            window_action_request(91, 42, &composed)["action"],
            json!({"type": "text", "text": "中"})
        );
    }
}
