//! Capture session lifecycle: Graphics Capture item for one HWND, a
//! free-threaded frame pool, a dedicated capture thread, and the hardware
//! encoder. Only the target window's content is captured; other windows are
//! never composited into the frame.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::Win32::UI::WindowsAndMessaging::IsWindow;
use windows::core::{IInspectable, Interface, factory};

use crate::encoder::H264Encoder;
use crate::lifecycle;
use crate::limits;
use crate::retention::RetainedFrame;
use crate::{CaptureError, CaptureEvent, CaptureOptions, FrameClock, FrameGate, SessionShared};

/// How long the capture thread waits for new frames before re-checking the
/// window liveness and the stop flag.
const IDLE_POLL: Duration = Duration::from_millis(200);

/// Total buffers in the WGC frame pool. More buffers absorb encoder hiccups;
/// too many add latency.
const FRAME_POOL_BUFFERS: i32 = 3;

/// Delay before rebuilding a generation after a resize. It throttles resize
/// storms and the "window has no size yet" case (minimized window) so the
/// rebuild loop cannot spin.
const RESIZE_REBUILD_DELAY: Duration = Duration::from_millis(100);

pub(crate) fn run_session(
    hwnd_value: isize,
    item: Option<GraphicsCaptureItem>,
    options: CaptureOptions,
    shared: Arc<SessionShared>,
    on_event: Arc<dyn Fn(CaptureEvent) + Send + Sync>,
) {
    let com_initialised = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
    // Graphics Capture is WinRT: the thread needs a WinRT apartment, not only
    // a COM one. windows-core maps every success code (including S_FALSE) to
    // Ok, so a successful initialization is always paired with RoUninitialize
    // below; real failures abort the session instead of continuing without
    // WinRT.
    match unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
        Ok(()) => {}
        Err(err) => {
            on_event(CaptureEvent::Error(
                CaptureError::GraphicsCaptureUnavailable(format!("RoInitialize: {err}")),
            ));
            if com_initialised {
                unsafe { CoUninitialize() };
            }
            return;
        }
    }
    // Everything run_inner touches (the pre-bound item if any, frame pool,
    // session and event handlers) is dropped inside run_inner before it
    // returns, so no WinRT object outlives the apartment teardown below.
    let outcome = run_inner(hwnd_value, item, &options, &shared, &on_event);
    let stop_requested = shared.stop.load(Ordering::Relaxed);
    if let Err(err) = outcome {
        if !stop_requested {
            on_event(CaptureEvent::Error(err));
        }
    } else if let Some(err) = shared.take_reason() {
        if !stop_requested {
            on_event(CaptureEvent::Error(err));
        }
    }
    unsafe { RoUninitialize() };
    if com_initialised {
        unsafe { CoUninitialize() };
    }
}

/// Fails when the bridge thread has no interactive desktop: services run in
/// session 0 where window capture is not available.
pub(crate) fn ensure_interactive_desktop() -> Result<(), CaptureError> {
    let mut session_id = 0u32;
    if unsafe {
        windows::Win32::System::RemoteDesktop::ProcessIdToSessionId(
            std::process::id(),
            &mut session_id,
        )
    }
    .is_err()
        || session_id == 0
    {
        return Err(CaptureError::GraphicsCaptureUnavailable(
            "bridge runs outside an interactive user session (session 0)".into(),
        ));
    }
    Ok(())
}

fn run_inner(
    hwnd_value: isize,
    item: Option<GraphicsCaptureItem>,
    options: &CaptureOptions,
    shared: &Arc<SessionShared>,
    on_event: &Arc<dyn Fn(CaptureEvent) + Send + Sync>,
) -> Result<(), CaptureError> {
    ensure_interactive_desktop()?;
    let hwnd = HWND(hwnd_value as *mut core::ffi::c_void);
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return Err(CaptureError::InvalidWindow);
    }

    let feature_levels = [D3D_FEATURE_LEVEL_11_0];
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            windows::Win32::Foundation::HMODULE::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }
    .map_err(|err| CaptureError::D3d11(format!("D3D11CreateDevice: {err}")))?;
    let device =
        device.ok_or_else(|| CaptureError::D3d11("D3D11CreateDevice returned no device".into()))?;
    let context = context
        .ok_or_else(|| CaptureError::D3d11("D3D11CreateDevice returned no context".into()))?;

    let dxgi_device: IDXGIDevice = device
        .cast()
        .map_err(|err| CaptureError::D3d11(format!("device -> IDXGIDevice: {err}")))?;
    let inspectable =
        unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }.map_err(|err| {
            CaptureError::D3d11(format!("CreateDirect3D11DeviceFromDXGIDevice: {err}"))
        })?;
    let capture_device: IDirect3DDevice = inspectable
        .cast()
        .map_err(|err| CaptureError::D3d11(format!("IInspectable -> IDirect3DDevice: {err}")))?;

    // Bind to the window: either an item the caller already created (so a
    // recycled HWND value can never silently select a different window
    // between listing and capture), or a fresh CreateForWindow binding.
    let item: GraphicsCaptureItem = match item {
        Some(item) => item,
        None => {
            let interop: IGraphicsCaptureItemInterop =
                factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                    .map_err(|err| CaptureError::GraphicsCaptureUnavailable(format!("{err}")))?;
            unsafe { interop.CreateForWindow(hwnd) }.map_err(|err| {
                CaptureError::GraphicsCaptureUnavailable(format!("CreateForWindow: {err}"))
            })?
        }
    };

    // The FrameClock is shared across generations so timestamps stay
    // monotonic even when a resize rebuilds the pipeline.
    let mut clock = FrameClock::new();
    loop {
        // A rebuild must never outlive a stop request or a destroyed window:
        // without these checks a zero-sized (minimized) window would rebuild
        // forever and CaptureSession::drop would wait for a thread that never
        // returns.
        if let Some(reason) = lifecycle::end_reason(
            shared.stop.load(Ordering::Relaxed),
            unsafe { IsWindow(Some(hwnd)) }.as_bool(),
        ) {
            return Err(reason);
        }
        let outcome = run_pipeline(
            &device,
            &context,
            &capture_device,
            &item,
            hwnd,
            options,
            shared,
            on_event,
            &mut clock,
        );
        // Re-check after the generation: a stop request during the generation
        // wins over a rebuild, and a window that died meanwhile ends the
        // session instead of being rebuilt.
        if let Some(reason) = lifecycle::end_reason(
            shared.stop.load(Ordering::Relaxed),
            unsafe { IsWindow(Some(hwnd)) }.as_bool(),
        ) {
            return Err(reason);
        }
        if lifecycle::should_rebuild(&outcome) {
            // The user resized the window (or the window has no size yet):
            // rebuild pool, capture session and encoder for the new size
            // instead of stopping the stream. The wait is interruptible:
            // CaptureSession::stop wakes the condvar this waits on. The
            // rebuild contract is documented on run_pipeline.
            shared.wait_timeout(RESIZE_REBUILD_DELAY);
            continue;
        }
        return outcome;
    }
}

/// One capture generation: frame pool, capture session and encoder bound to
/// the window's current size. A window resize reports
/// [`CaptureError::WindowResized`] to the caller, which rebuilds the
/// generation; it is not a fatal error.
///
/// Rebuild contract: the old encoder is shut down synchronously in the
/// teardown below — its remaining frames are delivered in order before the
/// MFT is torn down — so neither old-size frames nor old encoder events can
/// leak into the new stream. A freshly created encoder is *expected* to start
/// with an IDR carrying new SPS/PPS (standard MFT behaviour, and how a
/// decoder would learn the new resolution); that expectation is NOT verified
/// on real hardware here and the pipeline neither forces nor checks it.
/// Presentation timestamps stay monotonic across the rebuild because the
/// clock is shared between generations.
fn run_pipeline(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    capture_device: &IDirect3DDevice,
    item: &GraphicsCaptureItem,
    hwnd: HWND,
    options: &CaptureOptions,
    shared: &Arc<SessionShared>,
    on_event: &Arc<dyn Fn(CaptureEvent) + Send + Sync>,
    clock: &mut FrameClock,
) -> Result<(), CaptureError> {
    let initial_size = item.Size().map_err(|err| {
        CaptureError::GraphicsCaptureUnavailable(format!("GraphicsCaptureItem::Size: {err}"))
    })?;
    if initial_size.Width <= 0 || initial_size.Height <= 0 {
        // A minimized or not-yet-mapped window has no size; treat it like a
        // resize so the generation is rebuilt once the window has a size.
        return Err(CaptureError::WindowResized {
            width: initial_size.Width,
            height: initial_size.Height,
        });
    }
    // The peer contract is `profile-level-id=42e01f` (constrained baseline,
    // level 3.1). Level 3.1 allows 3600 macroblocks per frame and 108000
    // macroblocks per second, so the frame-area budget depends on the
    // session's frame-rate cap (an unlimited cap is treated as 60 fps, the
    // practical display bound). A larger window is scaled down — not
    // cropped: the video processor takes the window-sized capture frame and
    // produces the limited size. Windows that already fit keep their size
    // (never enlarged).
    let frame_rate = if options.max_fps == 0 {
        60
    } else {
        options.max_fps.max(1)
    };
    let window_width = initial_size.Width.max(2) as u32;
    let window_height = initial_size.Height.max(2) as u32;
    let (encode_width, encode_height) =
        limits::LevelLimits::level_3_1_at(frame_rate).limit_size(window_width, window_height);

    // Every WGC registration and object of this generation is owned by the
    // guard, so each early exit path (`StartCapture`, encoder construction,
    // the run loop) still unregisters the handlers and closes the session
    // and frame pool.
    let mut guard = GenerationGuard::new(item.clone());

    let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        capture_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        FRAME_POOL_BUFFERS,
        initial_size,
    )
    .map_err(|err| {
        CaptureError::GraphicsCaptureUnavailable(format!("CreateFreeThreaded: {err}"))
    })?;
    guard.arm_pool(frame_pool.clone());
    let session: GraphicsCaptureSession = frame_pool.CreateCaptureSession(item).map_err(|err| {
        CaptureError::GraphicsCaptureUnavailable(format!("CreateCaptureSession: {err}"))
    })?;
    guard.arm_session(session.clone());
    session.SetIsCursorCaptureEnabled(false).map_err(|err| {
        CaptureError::GraphicsCaptureUnavailable(format!("SetIsCursorCaptureEnabled: {err}"))
    })?;

    let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let frame_arrived = {
        let shared = Arc::clone(shared);
        TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |_sender, _args| {
            // Only the wake-up crosses threads here. The frame payloads are
            // taken by the capture thread below via `TryGetNextFrame` (the
            // free-threaded frame pool hands frames to whichever thread
            // asks), so no COM interface pointer ever moves between threads.
            shared.notify();
            Ok(())
        })
    };
    let frame_arrived_token = frame_pool
        .FrameArrived(&frame_arrived)
        .map_err(|err| CaptureError::GraphicsCaptureUnavailable(format!("FrameArrived: {err}")))?;
    guard.arm_frame_handler(frame_arrived_token);

    let item_closed = {
        let closed = Arc::clone(&closed);
        let shared = Arc::clone(shared);
        TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_item, _args| {
            closed.store(true, Ordering::Relaxed);
            shared.set_reason(CaptureError::WindowClosed);
            shared.notify();
            Ok(())
        })
    };
    let item_closed_token = item
        .Closed(&item_closed)
        .map_err(|err| CaptureError::GraphicsCaptureUnavailable(format!("Closed: {err}")))?;
    guard.arm_closed_handler(item_closed_token);

    session
        .StartCapture()
        .map_err(|err| CaptureError::GraphicsCaptureUnavailable(format!("StartCapture: {err}")))?;

    let mut encoder = H264Encoder::new(
        window_width,
        window_height,
        encode_width,
        encode_height,
        options.bitrate_bps,
        options.max_fps,
        device,
        context,
    )?;

    let min_interval_us = if options.max_fps == 0 {
        0
    } else {
        (1_000_000 / options.max_fps.max(1)) as i64
    };
    let mut gate = FrameGate::new(min_interval_us);

    // Newest frame held back because the encoder had no input credit. A frame
    // arriving before the first credit grant must not be discarded: for an
    // otherwise static window it can be the only content ever captured and
    // the stream would stay black even after credits arrive.
    let mut retained: RetainedFrame<(Direct3D11CaptureFrame, ID3D11Texture2D, i64)> =
        RetainedFrame::default();

    // Newest frame the encoder accepted. A pending keyframe request on a
    // static window has nothing new to consume the armed force-key-frame
    // property, so this capture is resubmitted; at most one is kept. Its
    // original timestamp is reused on purpose: duplicating capture content
    // must not jump the presentation time forward.
    let mut latest_accepted: Option<(Direct3D11CaptureFrame, ID3D11Texture2D, i64)> = None;
    // Set when the encoder was armed for a keyframe and no submission has
    // consumed the property yet.
    let mut keyframe_awaiting_submission = false;

    let run = (|| -> Result<(), CaptureError> {
        loop {
            if shared.stop.load(Ordering::Relaxed) {
                return Err(CaptureError::Stopped);
            }
            if closed.load(Ordering::Relaxed) || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                return Err(CaptureError::WindowClosed);
            }
            if let Err(reason) = shared.peek_reason() {
                return Err(reason);
            }

            // Take the keyframe request before any submission of this
            // iteration, so the very next frame the encoder accepts is the
            // one encoded as IDR. Arming is a plain codec parameter write on
            // the capture thread; the property stays latched inside the MFT
            // until one submitted frame consumes it.
            if shared.keyframe_requested.swap(false, Ordering::Relaxed) {
                // A PLI is best-effort: a vendor MFT may not implement this
                // optional codec property, and a transient COM failure must
                // not tear down an otherwise healthy capture generation.
                match encoder.force_keyframe() {
                    Ok(()) => keyframe_awaiting_submission = true,
                    Err(err) => {
                        eprintln!("[openuu-windows-host] force keyframe failed: {err}");
                    }
                }
            }

            // Pump the encoder BEFORE submitting new frames, outside the
            // frame loop: this banks METransformNeedInput input credits for
            // the submissions below and emits finished output even on
            // iterations with zero new frames (a static window would starve
            // output forever otherwise). There is no MFT-side wake-up into
            // this thread, so while idle the 200 ms wait below bounds the
            // output latency.
            encoder.drain(&mut |pts_us, annex_b| {
                on_event(CaptureEvent::Frame {
                    pts_us,
                    annex_b: annex_b.to_vec(),
                });
            })?;

            let mut accepted_any = false;

            // Retry the retained frame first: the credit banked in the drain
            // above is exactly what this retry consumes, and the frame may be
            // a static window's only content.
            if let Some((retained_frame, texture, ts_us)) = retained.take() {
                if encoder.submit_bgra(&texture, ts_us)? {
                    latest_accepted = Some((retained_frame, texture, ts_us));
                    accepted_any = true;
                } else {
                    retained.hold((retained_frame, texture, ts_us));
                }
            }

            // Take every queued frame on the capture thread: the
            // free-threaded frame pool hands its next frame to whichever
            // thread calls TryGetNextFrame, so the loop below drains it
            // until empty and then waits for the next FrameArrived wake-up.
            loop {
                let Ok(frame) = frame_pool.TryGetNextFrame() else {
                    break;
                };
                let size = frame.ContentSize().map_err(|err| {
                    CaptureError::GraphicsCaptureUnavailable(format!("ContentSize: {err}"))
                })?;
                if size.Width != initial_size.Width || size.Height != initial_size.Height {
                    return Err(CaptureError::WindowResized {
                        width: size.Width,
                        height: size.Height,
                    });
                }
                let tick = frame
                    .SystemRelativeTime()
                    .map_err(|err| {
                        CaptureError::GraphicsCaptureUnavailable(format!(
                            "SystemRelativeTime: {err}"
                        ))
                    })?
                    .Duration;
                let ts_us = clock.timestamp_us(tick);
                if !gate.allow(ts_us) {
                    continue;
                }
                let surface = frame.Surface().map_err(|err| {
                    CaptureError::GraphicsCaptureUnavailable(format!("Surface: {err}"))
                })?;
                let access: IDirect3DDxgiInterfaceAccess = surface
                    .cast()
                    .map_err(|err| CaptureError::D3d11(format!("surface -> interop: {err}")))?;
                let texture: ID3D11Texture2D = unsafe { access.GetInterface() }
                    .map_err(|err| CaptureError::D3d11(format!("surface -> texture: {err}")))?;
                let desc = unsafe { texture_desc(&texture) }?;
                if desc.Width < window_width || desc.Height < window_height {
                    return Err(CaptureError::WindowResized {
                        width: desc.Width as i32,
                        height: desc.Height as i32,
                    });
                }
                // Ok(false) = no input credit yet or the input queue was
                // momentarily full; keep the newest frame (frame object plus
                // its texture stay GPU-resident, no CPU readback) and retry
                // after the next credit event instead of dropping content a
                // static window may never repeat.
                if encoder.submit_bgra(&texture, ts_us)? {
                    // A newer frame was accepted; an older retained frame must
                    // never be submitted after it (that would replay stale
                    // content backwards in time).
                    retained.clear();
                    latest_accepted = Some((frame, texture, ts_us));
                    accepted_any = true;
                } else {
                    retained.hold((frame, texture, ts_us));
                }
            }

            if accepted_any {
                // Any accepted submission consumed the armed property. When a
                // fresh frame was accepted in this very iteration it — and
                // not a stale duplicate — is what carries the forced IDR.
                keyframe_awaiting_submission = false;
            } else if keyframe_awaiting_submission
                && let Some((_, texture, ts_us)) = latest_accepted.as_ref()
            {
                // Nothing new was accepted: on a static window no further WGC
                // frames will arrive, so the newest accepted capture is
                // resubmitted to consume the request. A failed attempt keeps
                // the flag set and is retried after the next credit event.
                if encoder.submit_bgra(texture, *ts_us)? {
                    keyframe_awaiting_submission = false;
                }
            }

            shared.wait_timeout(IDLE_POLL);
        }
    })();

    // The encoder's remaining frames are delivered in order before its MFT
    // is torn down. The guard releases the WGC registrations and objects when
    // this scope ends — on every exit path, including early returns.
    let stop_result = encoder.shutdown(&mut |pts_us, annex_b| {
        on_event(CaptureEvent::Frame {
            pts_us,
            annex_b: annex_b.to_vec(),
        });
    });
    shared.notify();

    // A resize sentinel must not swallow a real teardown failure: the
    // shutdown error is reported in that case so repeated captures stay
    // honest about encoder problems.
    match (run, stop_result) {
        (Err(CaptureError::WindowResized { .. }), Err(error)) => Err(error),
        (Err(error), _) => Err(error),
        (Ok(()), result) => result,
    }
}

/// Releases the WGC registrations and objects of one capture generation on
/// every exit path, including the early `?` returns of the pipeline setup
/// (`StartCapture`, encoder construction). Without it a failure between the
/// handler registration and the normal teardown would leave the handlers
/// registered and the capture session and frame pool open.
struct GenerationGuard {
    frame_pool: Option<Direct3D11CaptureFramePool>,
    session: Option<GraphicsCaptureSession>,
    item: Option<GraphicsCaptureItem>,
    frame_arrived_token: Option<i64>,
    item_closed_token: Option<i64>,
}

impl GenerationGuard {
    fn new(item: GraphicsCaptureItem) -> Self {
        Self {
            frame_pool: None,
            session: None,
            item: Some(item),
            frame_arrived_token: None,
            item_closed_token: None,
        }
    }

    fn arm_pool(&mut self, pool: Direct3D11CaptureFramePool) {
        self.frame_pool = Some(pool);
    }

    fn arm_session(&mut self, session: GraphicsCaptureSession) {
        self.session = Some(session);
    }

    fn arm_frame_handler(&mut self, token: i64) {
        self.frame_arrived_token = Some(token);
    }

    fn arm_closed_handler(&mut self, token: i64) {
        self.item_closed_token = Some(token);
    }
}

impl Drop for GenerationGuard {
    fn drop(&mut self) {
        if let (Some(pool), Some(token)) = (self.frame_pool.as_ref(), self.frame_arrived_token) {
            let _ = pool.RemoveFrameArrived(token);
        }
        if let (Some(item), Some(token)) = (self.item.as_ref(), self.item_closed_token) {
            let _ = item.RemoveClosed(token);
        }
        if let Some(session) = self.session.as_ref() {
            let _ = session.Close();
        }
        if let Some(pool) = self.frame_pool.as_ref() {
            let _ = pool.Close();
        }
    }
}

unsafe fn texture_desc(
    texture: &ID3D11Texture2D,
) -> Result<windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC, CaptureError> {
    let mut desc = windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut desc) };
    Ok(desc)
}
