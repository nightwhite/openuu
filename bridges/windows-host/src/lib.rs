//! Windows application discovery and launch bridge for openuu.
//!
//! The bridge is a long-lived process that runs **inside the interactive
//! Windows user session** (the session that owns the visible desktop). It
//! speaks the same line-oriented JSON IPC as the macOS bridge:
//!
//! * request: one JSON object per line, `{"id": <u64>, "op": "<op>", ...}`
//! * response: one JSON object per line, `{"id": <u64>, "ok": <bool>, "data": <any|null>, "error": <string|null>}`
//!
//! # Operations
//!
//! | op           | request fields | success `data`                                |
//! |--------------|----------------|-----------------------------------------------|
//! | `list_apps`  | –              | `[{ "appId": "...", "name": "...", "running": bool }]` |
//! | `launch_app` | `appId`        | positive integer PID                        |
//!
//! `launch_app` accepts **only** an `appId` that the current manifest
//! contains. The executable that is started is always taken from the local
//! manifest; the request can never carry a path, a command line or arguments.
//!
//! # App identity
//!
//! `appId` hashes only local launch identity: the resolved target and the
//! arguments, working directory, show state and shell-link flags for a Win32
//! shortcut, or the AUMID and local activation arguments for a packaged app.
//! Full paths, AUMIDs and local arguments stay local and do not appear in IPC.
//!
//! A successful `launch_app` response uses the existing hostd/macOS format:
//! `data` is a positive integer PID, not an object.
//!
//! # Real support limits
//!
//! * The IPC result is a PID, not a window ID. `launch_app` succeeds only when
//!   exactly one visible top-level window with provable target identity exists
//!   and its owner PID owns no other visible top-level window. Otherwise the
//!   bridge returns an explicit ambiguous/missing error; it never guesses.
//! * Provable identity means the window owner's executable path equals the
//!   shortcut target (Win32), or the window's `PKEY_AppUserModel_ID` property
//!   or owner-process AUMID equals the target AUMID (packaged apps). Process
//!   ancestry is not identity: unknown child processes (updaters, helper
//!   browsers spawned by a launcher) and shared executable names are never
//!   accepted as the launched application.
//! * **Already running applications** are reported with `running: true` when a
//!   live process matches the manifest entry. Windows may reuse it or open a
//!   second instance. An already-running window is only adopted when the
//!   activation API itself returned the owning PID (packaged-app reuse); a
//!   single-instance/DDE Win32 launch without a new identity window reports
//!   that no provable target window was found.
//! * **Store / UWP applications** are discovered from the virtual AppsFolder
//!   shell namespace and activated through `IApplicationActivationManager`.
//!   The window's AppUserModelID property identifies the target when the
//!   frame window is owned by ApplicationFrameHost rather than by the app
//!   process. A Start Menu shortcut for the same AUMID shares the packaged
//!   app identity when it has the same local activation arguments.
//! * **Multi-process applications** (browsers, Office, Electron apps) can
//!   launch a helper or hand the request to another process. Only windows
//!   whose owner process image path (Win32) or window/owner AUMID (packaged)
//!   matches the manifest entry count; if that does not narrow to one
//!   exclusive window before the six second timeout, the bridge returns an
//!   error instead of a launcher PID. A window may still close after the
//!   response.
//! * **Single-instance / DDE launches** may succeed without Windows returning
//!   a process handle. Without a new identity-matching window there is no
//!   provable link to this launch, so the bridge returns an explicit error
//!   rather than adopting an old window by executable name.
//! * **Elevated applications** can trigger Windows' elevation flow or fail with
//!   `ERROR_ELEVATION_REQUIRED` (740). The bridge does not supply credentials;
//!   success requires a confirmed, exclusive visible window owner PID.
//! * **Protected processes** whose executable path and AUMID are inaccessible
//!   cannot be proven to own the target window and are ignored during launch
//!   resolution; `running` may be false.

use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};

pub mod catalog;
pub mod clipboard;
pub mod input;
pub mod manifest;
pub mod platform;
pub mod protocol;

#[cfg(windows)]
pub mod win;

pub use manifest::{AppEntry, RawShortcut, RunningProcess, Scope};
pub use platform::HostPlatform;
pub use protocol::{AppEntryView, BridgeRequest, BridgeResponse, WindowEntryView};

use serde::Serialize;

/// Executes one request and returns the response that has to be written back.
///
/// Errors are transport level failures (the platform could not be queried);
/// they are turned into an `ok: false` response by the caller.
pub fn dispatch(
    platform: &mut dyn HostPlatform,
    request: &BridgeRequest,
) -> Result<BridgeResponse<serde_json::Value>, String> {
    match request.op.as_str() {
        protocol::OP_CHECK_PERMISSIONS => ok_value(request.id, platform.check_permissions()?),
        protocol::OP_LIST_WINDOWS => ok_value(request.id, platform.list_windows()?),
        protocol::OP_START_WINDOW_MEDIA => {
            let pid = request
                .pid
                .filter(|pid| *pid > 0)
                .ok_or("invalid window owner")?;
            let window_id = request
                .window_id
                .filter(|id| *id != 0)
                .ok_or("invalid window ID")?;
            platform.start_window_media(pid, window_id)?;
            ok_value(request.id, true)
        }
        protocol::OP_STOP_MEDIA => {
            platform.stop_media()?;
            ok_value(request.id, true)
        }
        protocol::OP_REQUEST_KEYFRAME => {
            platform.request_keyframe()?;
            ok_value(request.id, true)
        }
        protocol::OP_SET_CLIPBOARD => {
            platform.set_clipboard(request.text.as_deref().ok_or("missing clipboard text")?)?;
            ok_value(request.id, true)
        }
        protocol::OP_INJECT_WINDOW_ACTION => {
            let pid = request
                .pid
                .filter(|pid| *pid > 0)
                .ok_or("invalid window owner")?;
            let window_id = request
                .window_id
                .filter(|id| *id != 0)
                .ok_or("invalid window ID")?;
            let action = request.action.as_ref().ok_or("missing window action")?;
            platform.inject_window_action(pid, window_id, action)?;
            ok_value(request.id, true)
        }
        protocol::OP_RELEASE_STUCK_INPUTS => {
            platform.release_stuck_inputs()?;
            ok_value(request.id, true)
        }
        protocol::OP_LIST_APPS => {
            let manifest = manifest::build_manifest(&platform.discover()?);
            let processes = platform.running_processes()?;
            let flags = manifest::running_flags(&manifest, &processes);
            let views: Vec<AppEntryView> = manifest
                .iter()
                .zip(flags)
                .map(|(entry, running)| AppEntryView {
                    app_id: entry.app_id.clone(),
                    name: entry.name.clone(),
                    running,
                })
                .collect();
            Ok(ok_value(request.id, views)?)
        }
        protocol::OP_LAUNCH_APP => {
            let Some(app_id) = request.app_id.as_deref() else {
                return Ok(BridgeResponse::err(request.id, "missing appId"));
            };
            let manifest = manifest::build_manifest(&platform.discover()?);
            // The executable is always taken from the local manifest, never
            // from the request, so an unknown id can not turn into an
            // arbitrary path launch.
            let Some(entry) = manifest.iter().find(|entry| entry.app_id == app_id) else {
                return Ok(BridgeResponse::err(request.id, "unknown appId"));
            };
            let pid = platform.spawn(entry)?;
            if pid == 0 || pid > i32::MAX as u32 {
                return Ok(BridgeResponse::err(
                    request.id,
                    "Windows returned a PID outside hostd's positive i32 range",
                ));
            }
            Ok(BridgeResponse::ok(
                request.id,
                serde_json::Value::from(pid as i32),
            ))
        }
        other => Ok(BridgeResponse::err(
            request.id,
            format!("unknown op: {other}"),
        )),
    }
}

/// Builds a success response whose payload is any serialisable value.
fn ok_value<T: Serialize>(id: u64, data: T) -> Result<BridgeResponse<serde_json::Value>, String> {
    let value = serde_json::to_value(data).map_err(|err| err.to_string())?;
    Ok(BridgeResponse::ok(id, value))
}

/// Keeps a complete response or media-event line together on the shared pipe.
pub struct SharedWriter<W>(Arc<Mutex<W>>);

impl<W> Clone for SharedWriter<W> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<W> SharedWriter<W> {
    pub fn new(writer: W) -> Self {
        Self(Arc::new(Mutex::new(writer)))
    }
}

impl<W: Write> Write for SharedWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let mut writer = self
            .0
            .lock()
            .map_err(|_| std::io::Error::other("output lock poisoned"))?;
        writer.write_all(bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0
            .lock()
            .map_err(|_| std::io::Error::other("output lock poisoned"))?
            .flush()
    }
}

/// Reads requests line by line and writes one response line per request.
pub fn serve<R: BufRead, W: Write>(
    platform: &mut dyn HostPlatform,
    input: R,
    output: &mut W,
) -> std::io::Result<()> {
    for line in input.lines() {
        let line = line?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let response = match protocol::decode_request(line) {
            Ok(request) => match dispatch(platform, &request) {
                Ok(response) => response,
                Err(err) => BridgeResponse::err(request.id, err),
            },
            Err(err) => BridgeResponse::<serde_json::Value>::err(0, err),
        };
        write_response(output, &response)?;
    }
    Ok(())
}

fn write_response<W: Write, T: Serialize>(
    output: &mut W,
    response: &BridgeResponse<T>,
) -> std::io::Result<()> {
    let mut encoded = serde_json::to_string(response)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    encoded.push('\n');
    output.write_all(encoded.as_bytes())?;
    output.flush()
}

#[cfg(test)]
mod output_tests {
    use super::*;

    struct PartialWriter(Vec<u8>);

    impl Write for PartialWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let len = bytes.len().min(7);
            self.0.extend_from_slice(&bytes[..len]);
            std::thread::yield_now();
            Ok(len)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn concurrent_events_and_replies_stay_on_separate_lines() {
        let writer = SharedWriter::new(PartialWriter(Vec::new()));
        let response = format!("{{\"id\":1,\"data\":\"{}\"}}\n", "r".repeat(512));
        let frame = format!(
            "{{\"event\":\"video_frame\",\"data\":\"{}\"}}\n",
            "v".repeat(4096)
        );
        let mut first = writer.clone();
        let mut second = writer.clone();
        let a = response.clone();
        let b = frame.clone();
        let thread_a = std::thread::spawn(move || first.write_all(a.as_bytes()).unwrap());
        let thread_b = std::thread::spawn(move || second.write_all(b.as_bytes()).unwrap());
        thread_a.join().unwrap();
        thread_b.join().unwrap();
        let bytes = &writer.0.lock().unwrap().0;
        let text = std::str::from_utf8(bytes).unwrap();
        assert!(text == format!("{response}{frame}") || text == format!("{frame}{response}"));
    }
}
