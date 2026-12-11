//! Single-window H.264 capture for openuu's Windows host bridge.
//!
//! Input is one HWND; output is a callback delivering H.264 Annex-B frames
//! with monotonic microsecond timestamps. The implementation path is
//! Windows Graphics Capture (window-only by construction) plus a D3D11 Video
//! Processor color conversion and a hardware Media Foundation H.264 encoder:
//!
//! 1. the WGC free-threaded frame pool hands over BGRA8 GPU textures,
//! 2. one `VideoProcessorBlt` per frame converts BGRA8 to NV12 on the GPU,
//! 3. one hardware `IMFTransform::ProcessInput` encodes the NV12 surface
//!    without any CPU image read-back; the only CPU touch is the compressed
//!    byte stream handed to the callback.
//!
//! There is no fallback: no screen capture, no software encoder, no
//! synthesized frames. Missing platform capability (no Graphics Capture, no
//! hardware H.264 MFT, invalid window, window closed, window resized) is
//! reported as [`CaptureError`].
//!
//! # Negotiated profile
//!
//! The host daemon negotiates `profile-level-id=42e01f` with the peer
//! (Constrained Baseline, level 3.1). The encoder therefore asks the
//! hardware MFT for that profile explicitly (`MF_MT_MPEG2_PROFILE` =
//! `eAVEncH264VProfile_ConstrainedBase`, `MF_MT_MPEG2_LEVEL` =
//! `eAVEncH264VLevel3_1`), reads back what the MFT accepted and rejects an
//! accepted profile outside the contract, and finally verifies the first
//! encoded access unit of every encoder generation: it must be a keyframe
//! carrying a sequence parameter set whose `profile_idc` is baseline with
//! `constraint_set1_flag` set and whose `level_idc` is at most 31. A stream
//! that does not match is a hard error instead of being sent to the peer.
//!
//! Level 3.1 allows 3600 macroblocks per frame and 108000 macroblocks per
//! second (16x16 pixels per macroblock), caps each frame side at 169
//! macroblocks (2704 pixels), and caps the bitrate at 14000 kbit/s. Windows
//! larger or longer than that are **scaled down** to the largest even-sized
//! frame with the same aspect ratio that fits the limits at the session's
//! frame rate — the picture is scaled by the video processor, not cropped,
//! and smaller windows are never enlarged. A 1920x1080 window is therefore
//! encoded at roughly 1280x720; when the negotiated level is raised later,
//! the limit has to be raised with it.
//!
//! Runtime behaviour and hardware encoding are NOT verified: this crate has
//! only been compiled with `cargo check --target x86_64-pc-windows-gnu` on a
//! non-Windows machine. Exercise it on a real Windows 10 1803+ / 11 session
//! before trusting the pixel pipeline.

pub mod lifecycle;
pub mod limits;
pub mod retention;
pub mod timing;

pub use timing::{FrameClock, FrameGate};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde::Serialize;
use std::fmt;

/// Frames and failures delivered to the capture callback.
#[derive(Clone, Debug)]
pub enum CaptureEvent {
    /// One encoded H.264 Annex-B access unit with its monotonic timestamp.
    Frame { pts_us: i64, annex_b: Vec<u8> },
    /// A capture or encoder failure. The session stops after this event.
    Error(CaptureError),
}

/// Bridge wire format of a frame event; field order is the contract.
#[derive(Serialize)]
struct BridgeFrameEvent<'a> {
    event: &'static str,
    pts_us: String,
    h264_b64: &'a str,
}

/// Bridge wire format of an error event; field order is the contract.
#[derive(Serialize)]
struct BridgeErrorEvent {
    event: &'static str,
    error: String,
}

impl CaptureEvent {
    /// JSON line in the existing openuu bridge event format
    /// (`video_frame` / `media_error`), or `None` for non-bridge events.
    /// Serialisation goes through serde_json so every control character in an
    /// OS error string is escaped correctly.
    pub fn bridge_json(&self) -> Option<String> {
        match self {
            CaptureEvent::Frame { pts_us, annex_b } => serde_json::to_string(&BridgeFrameEvent {
                event: "video_frame",
                pts_us: pts_us.to_string(),
                h264_b64: &BASE64_STANDARD.encode(annex_b),
            })
            .ok(),
            CaptureEvent::Error(err) => serde_json::to_string(&BridgeErrorEvent {
                event: "media_error",
                error: err.to_string(),
            })
            .ok(),
        }
    }
}

/// Why a capture session stopped or refused to start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureError {
    /// The current OS is not Windows; the bridge was built for Windows hosts.
    UnsupportedPlatform,
    /// Windows Graphics Capture is unavailable (Windows 10 1803+ required).
    GraphicsCaptureUnavailable(String),
    /// The HWND is no longer a window (or was already invalid at start).
    InvalidWindow,
    /// The captured window was closed while the session was running.
    WindowClosed,
    /// The window was resized; the encoder is bound to the initial size.
    /// Internal signal only: the pipeline is rebuilt for the new size, so
    /// this variant is not delivered to callers while the rebuild succeeds.
    WindowResized { width: i32, height: i32 },
    /// No hardware H.264 Media Foundation transform was found.
    HardwareEncoderUnavailable,
    /// A Direct3D 11 / DXGI call failed.
    D3d11(String),
    /// A Media Foundation call failed.
    MediaFoundation(String),
    /// [`CaptureSession::stop`] was called; no error event is emitted.
    Stopped,
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedPlatform => write!(f, "window capture requires Windows"),
            Self::GraphicsCaptureUnavailable(detail) => {
                write!(f, "Windows Graphics Capture unavailable: {detail}")
            }
            Self::InvalidWindow => write!(f, "target window handle is invalid"),
            Self::WindowClosed => write!(f, "captured window was closed"),
            Self::WindowResized { width, height } => {
                write!(f, "captured window was resized to {width}x{height}")
            }
            Self::HardwareEncoderUnavailable => {
                write!(f, "no hardware H.264 Media Foundation encoder found")
            }
            Self::D3d11(detail) => write!(f, "Direct3D 11 failure: {detail}"),
            Self::MediaFoundation(detail) => write!(f, "Media Foundation failure: {detail}"),
            Self::Stopped => write!(f, "capture stopped by the caller"),
        }
    }
}

impl std::error::Error for CaptureError {}

/// Encoder and pacing settings for a capture session.
#[derive(Clone, Debug)]
pub struct CaptureOptions {
    /// Upper bound on encoded frames per second; frames arriving faster are
    /// dropped before the encoder. `0` encodes every frame.
    pub max_fps: u32,
    /// Target average H.264 bitrate in bits per second (CBR).
    pub bitrate_bps: u32,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            max_fps: 30,
            bitrate_bps: 4_000_000,
        }
    }
}

/// A running window capture. Drop it (or call [`CaptureSession::stop`]) to end
/// the session; the callback is not invoked again afterwards.
///
/// # Interface contract
///
/// * **Start**: [`start`](Self::start) binds to the HWND inside the capture
///   thread; [`start_item`](Self::start_item) instead accepts a
///   `GraphicsCaptureItem` the caller already created and retained (the
///   windows crate marks it `Send + Sync`), so a recycled HWND value can not
///   silently select a different window between listing and capture — the
///   retained item's `Closed` event fires on the original window's
///   destruction. Either constructor spawns a dedicated capture thread and
///   returns immediately; it fails only if the thread cannot be spawned.
///   Everything else (device creation, encoder enumeration) happens on the
///   capture thread and is reported through a single `CaptureEvent::Error`
///   callback if it fails. A session never starts a second capture for the
///   same HWND — call `stop` or drop the returned session first.
/// * **Events**: `on_event` is invoked only from the capture thread, serially.
///   `Frame` carries an H.264 Annex-B access unit and a monotonically
///   non-decreasing microsecond timestamp (first delivered frame is at `0`).
///   The frames match the negotiated `profile-level-id=42e01f` (constrained
///   baseline, level 3.1); the encoder output size is limited to what that
///   level allows, so a large window is delivered scaled down. Encoder output
///   is polled every loop iteration and at least every 200 ms, so a static
///   window still delivers the frames the encoder finishes late. After an
///   `Error` event the session is finished; no further events fire.
/// * **Stop**: [`stop`](Self::stop) sets the stop flag and wakes the capture
///   thread; it returns immediately. The thread then tears down the encoder,
///   capture session and frame pool and exits; `Drop` joins it, so dropping a
///   session blocks until the teardown completes. `stop` is idempotent and
///   safe to call from any thread — but never from inside `on_event`.
/// * **Window resize**: the session does not stop when the user resizes the
///   window. Frame pool, capture session and encoder are rebuilt for the new
///   size; the old encoder's remaining frames are delivered in order and the
///   old encoder is torn down first, so neither old-size frames nor old
///   encoder events can leak into the new stream. Presentation timestamps
///   stay monotonic across the rebuild.
///   *Unverified expectation*: a freshly created encoder is expected to emit
///   its first frame as an IDR with new SPS/PPS (standard MFT behaviour,
///   and how a decoder would learn the new resolution). This was **not**
///   confirmed on a real Windows machine, and the pipeline neither forces
///   nor checks it — verify the frames after a resize on real hardware
///   before relying on mid-stream resolution changes.
/// * **HWND destruction**: while running, the capture thread checks
///   `IsWindow(hwnd)` at least every 200 ms and listens to the WGC
///   `GraphicsCaptureItem.Closed` event, which fires as soon as the target
///   window is destroyed; either path ends the session with
///   [`CaptureError::WindowClosed`]. A window that is only minimized or
///   hidden keeps capturing (a minimized window stops producing frames until
///   restored; Windows does not deliver content for minimized windows).
///
/// # Known limitation: HWND value reuse
///
/// The HWND value itself is not tracked across destruction. If a window is
/// closed and Windows allocates a **new** window reusing the same HWND value
/// while the session is still tearing down, the check `IsWindow(old_value)`
/// may succeed again against the unrelated new window. The window is left
/// only when the session is already stopping, and WGC item identity is fixed
/// at `start` (the new window is never *captured* by a stale session), but a
/// caller that wants to capture the replacement window must start a new
/// session with a fresh `GraphicsCaptureItem` binding. There is no API to
/// prove an HWND value was reused in between, so the session reports
/// `WindowClosed` on first detection and does not silently continue.
#[cfg(target_os = "windows")]
pub struct CaptureSession {
    inner: std::sync::Arc<SessionShared>,
    worker: Option<std::thread::JoinHandle<()>>,
}

#[cfg(target_os = "windows")]
impl CaptureSession {
    /// Starts capturing `hwnd` (a raw Win32 `HWND` value), creating the
    /// `GraphicsCaptureItem` binding on the capture thread. The callback runs
    /// on the capture thread; keep it fast and never call [`stop`](Self::stop)
    /// from inside it.
    ///
    /// The constructor itself only spawns the capture thread; the return
    /// value therefore reports spawn failures only. Pipeline failures (the
    /// window is not valid, the session is a non-interactive session 0, WGC
    /// is unavailable, no hardware H.264 encoder exists) are delivered as the
    /// first `CaptureEvent::Error` on `on_event` instead, so callers must not
    /// assume frames follow a `start` that returned `Ok`.
    ///
    /// # Errors
    ///
    /// Returns [`CaptureError::D3d11`] with a "spawn capture thread" message
    /// when the capture thread cannot be spawned.
    pub fn start(
        hwnd: isize,
        options: CaptureOptions,
        on_event: std::sync::Arc<dyn Fn(CaptureEvent) + Send + Sync>,
    ) -> Result<Self, CaptureError> {
        Self::spawn_session(hwnd, None, options, on_event)
    }

    /// Starts capturing the window that `item` was already bound to, together
    /// with its `HWND` value (used only for the liveness poll). Use this when
    /// the window registry created the item while listing windows: the
    /// retained item pins the capture to that exact window, so a closed
    /// window reports `WindowClosed` through the item's `Closed` event even
    /// if Windows recycles the HWND value for an unrelated new window before
    /// or during the session. `GraphicsCaptureItem` is `Send + Sync`
    /// (agile WinRT object), so passing it across threads is supported by
    /// the windows crate; the item is still *used* only on the capture
    /// thread. The same failure reporting applies as for [`start`](Self::start).
    ///
    /// # Errors
    ///
    /// Returns [`CaptureError::D3d11`] with a "spawn capture thread" message
    /// when the capture thread cannot be spawned.
    pub fn start_item(
        hwnd: isize,
        item: windows::Graphics::Capture::GraphicsCaptureItem,
        options: CaptureOptions,
        on_event: std::sync::Arc<dyn Fn(CaptureEvent) + Send + Sync>,
    ) -> Result<Self, CaptureError> {
        Self::spawn_session(hwnd, Some(item), options, on_event)
    }

    fn spawn_session(
        hwnd: isize,
        item: Option<windows::Graphics::Capture::GraphicsCaptureItem>,
        options: CaptureOptions,
        on_event: std::sync::Arc<dyn Fn(CaptureEvent) + Send + Sync>,
    ) -> Result<Self, CaptureError> {
        let inner = std::sync::Arc::new(SessionShared::default());
        let worker = {
            let inner = std::sync::Arc::clone(&inner);
            std::thread::Builder::new()
                .name("openuu-window-capture".into())
                .spawn(move || capture::run_session(hwnd, item, options, inner, on_event))
                .map_err(|err| CaptureError::D3d11(format!("spawn capture thread: {err}")))?
        };
        Ok(Self {
            inner,
            worker: Some(worker),
        })
    }

    /// Stops the session. Safe to call multiple times; errors observed before
    /// the stop are left untouched, no `Stopped` event is synthesized. Wakes
    /// the condvar the capture loop waits on, so teardown starts immediately
    /// instead of after the idle poll.
    pub fn stop(&self) {
        self.inner
            .stop
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.inner.notify();
    }

    /// Asks the encoder to emit the next encoded frame as an IDR. Only the
    /// request flag crosses threads here: the capture loop swaps it out,
    /// arms Media Foundation's force-key-frame property itself and wakes
    /// immediately because of the condvar notification, so the forced
    /// keyframe is not delayed by the idle poll. When the window produces no
    /// new frames the loop resubmits the newest accepted capture texture, so
    /// even a static window answers the request. Re-arming an already armed
    /// encoder is harmless: the property is consumed by one submission.
    pub fn request_keyframe(&self) {
        self.inner
            .keyframe_requested
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.inner.notify();
    }
}

#[cfg(target_os = "windows")]
impl Drop for CaptureSession {
    fn drop(&mut self) {
        self.stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(target_os = "windows")]
#[derive(Default)]
pub(crate) struct SessionShared {
    pub(crate) stop: std::sync::atomic::AtomicBool,
    /// Set by `CaptureSession::request_keyframe` from any thread; the capture
    /// loop is the only writer back to false, so a request can never be lost
    /// or consumed twice.
    pub(crate) keyframe_requested: std::sync::atomic::AtomicBool,
    /// Gate held while notifying `wake`, so a notify issued between the
    /// capture loop's predicate check and its wait can not be lost. Every
    /// source of work (WGC frames, window close, `stop`) funnels through
    /// [`notify`](Self::notify) — the single condvar the loop waits on.
    pub(crate) gate: std::sync::Mutex<()>,
    pub(crate) wake: std::sync::Condvar,
    reason: std::sync::Mutex<Option<CaptureError>>,
}

#[cfg(target_os = "windows")]
impl SessionShared {
    /// Wakes the capture loop; safe from any thread, including `stop()`.
    pub(crate) fn notify(&self) {
        if let Ok(_gate) = self.gate.lock() {
            self.wake.notify_all();
        }
    }

    /// Blocks the capture loop until notified or `timeout` elapses. The stop
    /// flag is checked while holding the gate before waiting, so a stop that
    /// arrives between the loop's predicate check and this wait cannot be
    /// missed; other wakeups are bounded by the idle timeout.
    pub(crate) fn wait_timeout(&self, timeout: std::time::Duration) {
        if let Ok(gate) = self.gate.lock() {
            if !self.stop.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = self.wake.wait_timeout(gate, timeout);
            }
        }
    }

    pub(crate) fn set_reason(&self, error: CaptureError) {
        if let Ok(mut reason) = self.reason.lock() {
            if reason.is_none() {
                *reason = Some(error);
            }
        }
    }

    pub(crate) fn peek_reason(&self) -> Result<(), CaptureError> {
        match self.reason.lock().as_deref() {
            Ok(Some(error)) => Err(error.clone()),
            _ => Ok(()),
        }
    }

    pub(crate) fn take_reason(&self) -> Option<CaptureError> {
        self.reason.lock().ok().and_then(|mut reason| reason.take())
    }
}

#[cfg(target_os = "windows")]
pub(crate) mod capture;
#[cfg(target_os = "windows")]
pub(crate) mod encoder;

#[cfg(not(target_os = "windows"))]
/// Placeholder mirroring the Windows API so the crate type-checks everywhere.
pub struct CaptureSession;

#[cfg(not(target_os = "windows"))]
impl CaptureSession {
    pub fn start(
        _hwnd: isize,
        _options: CaptureOptions,
        _on_event: std::sync::Arc<dyn Fn(CaptureEvent) + Send + Sync>,
    ) -> Result<Self, CaptureError> {
        Err(CaptureError::UnsupportedPlatform)
    }

    pub fn start_item(
        _hwnd: isize,
        _item: (),
        _options: CaptureOptions,
        _on_event: std::sync::Arc<dyn Fn(CaptureEvent) + Send + Sync>,
    ) -> Result<Self, CaptureError> {
        Err(CaptureError::UnsupportedPlatform)
    }

    pub fn stop(&self) {}

    pub fn request_keyframe(&self) {}
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn request_keyframe_arms_the_flag_until_the_loop_consumes_it() {
        // No worker thread is started: the capture loop's half of the
        // protocol is the swap in `capture::run_pipeline`, tested here by
        // consuming the flag the way the loop does.
        let session = CaptureSession {
            inner: std::sync::Arc::new(SessionShared::default()),
            worker: None,
        };
        assert!(!session.inner.keyframe_requested.load(Ordering::Relaxed));
        session.request_keyframe();
        session.request_keyframe();
        assert!(session.inner.keyframe_requested.load(Ordering::Relaxed));
        // The capture loop takes the request exactly once; a second
        // iteration without a new request must not re-arm the encoder.
        assert!(session.inner.keyframe_requested.swap(false, Ordering::Relaxed));
        assert!(!session.inner.keyframe_requested.swap(false, Ordering::Relaxed));
    }
}
