#![cfg(target_os = "macos")]

use std::collections::HashMap;
use std::ffi::{c_char, c_void};
use std::rc::Rc;
use std::sync::{Mutex, OnceLock};

use nsh_core::JsonValue;
use nsh_platform_macos::{
    ComponentContext, NativeComponent, objc2::rc::Retained, objc2_app_kit::NSView,
};

use crate::mac_ffi;
use crate::view_input::{self, ViewInputEvent};

const NAME: &str = "openuu.video";

/// Native event kinds shared with the Swift side.
const KIND_POINTER_MOVE: u32 = 1;
const KIND_BUTTON: u32 = 2;
const KIND_WHEEL: u32 = 3;
const KIND_KEY: u32 = 4;

static VIDEO_HANDLES: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();

fn handles_map() -> &'static Mutex<HashMap<String, usize>> {
    VIDEO_HANDLES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Receives one native pointer/button/wheel/key event and routes it to the
/// session that owns the view's stream.
extern "C" fn on_native_input(
    kind: u32,
    x: f64,
    y: f64,
    dx: f64,
    dy: f64,
    button: u32,
    down: u32,
    precise: u32,
    key_code: u16,
    modifiers: u64,
    clicks: u32,
    text: *const c_char,
    text_len: usize,
    user_data: *mut c_void,
) {
    let Some(stream_id) = view_input::stream_for_handle(user_data as usize) else {
        return;
    };
    let event = match kind {
        KIND_POINTER_MOVE => ViewInputEvent::PointerMove { x, y },
        KIND_BUTTON => ViewInputEvent::native_button(x, y, button, down, clicks),
        KIND_WHEEL => ViewInputEvent::Wheel {
            dx,
            dy,
            precise: precise != 0,
        },
        KIND_KEY => ViewInputEvent::Key {
            key_code,
            modifiers,
            down: down != 0,
            text: copied_text(text, text_len),
        },
        _ => return,
    };
    view_input::publish(&stream_id, event);
}

/// Receives one composed text event (IME commit) from the native view.
extern "C" fn on_native_text(text: *const c_char, len: usize, user_data: *mut c_void) {
    let Some(text) = copied_text(text, len) else {
        return;
    };
    let Some(stream_id) = view_input::stream_for_handle(user_data as usize) else {
        return;
    };
    view_input::publish(&stream_id, ViewInputEvent::Text { text });
}

/// The text the native side passed, if it passed any.
fn copied_text(text: *const c_char, len: usize) -> Option<String> {
    if text.is_null() || len == 0 {
        return None;
    }
    // SAFETY: the native side passes a live UTF-8 buffer of `len` bytes; the
    // bytes are copied out before the call returns.
    let bytes = unsafe { std::slice::from_raw_parts(text as *const u8, len) };
    std::str::from_utf8(bytes).ok().map(str::to_owned)
}

pub(crate) fn bound_handle(stream_id: &str) -> Option<usize> {
    VIDEO_HANDLES.get()?.lock().unwrap().get(stream_id).copied()
}

pub fn push_annex_b_frame(stream_id: &str, annex_b: &[u8], pts_us: i64) -> bool {
    let Some(handles) = VIDEO_HANDLES.get() else {
        return false;
    };
    let map = handles.lock().unwrap();
    let Some(&addr) = map.get(stream_id) else {
        return false;
    };
    if annex_b.is_empty() {
        return false;
    }
    // Swift copies synchronously and enqueues asynchronously. Keep rebinding
    // serialized with the enqueue, so no old frame can follow a reset.
    unsafe {
        mac_ffi::openuu_mac_video_view_feed_annex_b(
            addr as *mut c_void,
            annex_b.as_ptr(),
            annex_b.len(),
            pts_us,
        );
    }
    true
}

pub fn push_screen_picture(stream_id: &str, pixels: &[u32], width: usize, height: usize) -> bool {
    let Some(handles) = VIDEO_HANDLES.get() else {
        return false;
    };
    let map = handles.lock().unwrap();
    let Some(&addr) = map.get(stream_id) else {
        return false;
    };
    if width == 0 || height == 0 || pixels.len() != width * height {
        return false;
    }
    // Swift copies synchronously and shows asynchronously, in order with the video frames.
    unsafe {
        mac_ffi::openuu_mac_video_view_show_bgra(
            addr as *mut c_void,
            pixels.as_ptr(),
            width,
            height,
        )
    }
}

struct OpenuuVideoView {
    native_handle: *mut c_void,
    view: Retained<NSView>,
    stream_id: String,
    /// Stable handle that carries this view's stream id to the native side.
    input_handle: usize,
}

impl Drop for OpenuuVideoView {
    fn drop(&mut self) {
        if !self.stream_id.is_empty() {
            let mut map = handles_map().lock().unwrap();
            if map.get(&self.stream_id).copied() == Some(self.native_handle as usize) {
                map.remove(&self.stream_id);
            }
        }
        // Detach the native input handler before the view disappears so a late
        // event cannot reach a released handle.
        // SAFETY: the native handle is live until `openuu_mac_video_view_destroy`
        // below, and the call only detaches the callbacks.
        unsafe {
            mac_ffi::openuu_mac_video_view_set_input_handler(
                self.native_handle,
                None,
                None,
                std::ptr::null_mut(),
            );
        }
        view_input::release_handle(self.input_handle);
        unsafe {
            mac_ffi::openuu_mac_video_view_destroy(self.native_handle);
        }
    }
}

impl NativeComponent for OpenuuVideoView {
    fn view(&self) -> Retained<NSView> {
        self.view.clone()
    }

    fn set_prop(&mut self, name: &str, value: Option<&JsonValue>) {
        // True again means whatever had the keyboard over the picture is gone.
        if name == "keyboard" && value.and_then(JsonValue::as_bool) == Some(true) {
            unsafe { mac_ffi::openuu_mac_video_view_take_keyboard(self.native_handle) };
        }
        if name == "streamId" {
            let next_id = value
                .and_then(JsonValue::as_str)
                .unwrap_or_default()
                .to_owned();
            if self.stream_id == next_id {
                return;
            }
            let mut map = handles_map().lock().unwrap();
            if !self.stream_id.is_empty() {
                if map.get(&self.stream_id).copied() == Some(self.native_handle as usize) {
                    map.remove(&self.stream_id);
                }
                // NativeShell can reuse this view when retrying in place.
                unsafe { mac_ffi::openuu_mac_video_view_reset(self.native_handle) };
            }
            self.stream_id = next_id.clone();
            if !self.stream_id.is_empty() {
                map.insert(self.stream_id.clone(), self.native_handle as usize);
            }
            drop(map);
            view_input::bind_handle(self.input_handle, &next_id);
        }
    }
}

pub(crate) fn register(components: &nsh_platform_macos::Components) {
    components.register(
        NAME,
        Rc::new(|_ctx: ComponentContext| -> Box<dyn NativeComponent> {
            let native_handle = unsafe { mac_ffi::openuu_mac_video_view_create() };
            assert!(
                !native_handle.is_null(),
                "openuu_mac_video_view_create returned null"
            );
            let raw_view = unsafe { mac_ffi::openuu_mac_video_view_get_nsview(native_handle) };
            let view = unsafe { Retained::retain(raw_view as *mut NSView) }
                .expect("valid NativeH264DisplayView NSView");
            let input_handle = view_input::allocate_handle();
            // SAFETY: the native handle is live, and the callbacks are plain
            // `extern "C"` functions that outlive the view.
            unsafe {
                mac_ffi::openuu_mac_video_view_set_input_handler(
                    native_handle,
                    Some(on_native_input),
                    Some(on_native_text),
                    input_handle as *mut c_void,
                );
            }
            Box::new(OpenuuVideoView {
                native_handle,
                view,
                stream_id: String::new(),
                input_handle,
            })
        }),
    );
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn a_native_key_keeps_the_text_it_types() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        view_input::set_input_sink(
            "native-key",
            Arc::new(move |event| log.lock().unwrap().push(event)),
        );
        let handle = view_input::allocate_handle();
        view_input::bind_handle(handle, "native-key");
        for (down, text) in [(1, "z"), (0, "")] {
            let (bytes, len) = (text.as_ptr().cast(), text.len());
            let view = handle as *mut c_void;
            on_native_input(
                KIND_KEY, 0.0, 0.0, 0.0, 0.0, 0, down, 0, 16, 0, 0, bytes, len, view,
            );
        }
        view_input::release_handle(handle);
        view_input::clear_input_sink("native-key");
        let key = |down, text: Option<&str>| ViewInputEvent::Key {
            key_code: 16,
            modifiers: 0,
            down,
            text: text.map(str::to_owned),
        };
        assert_eq!(
            *seen.lock().unwrap(),
            [key(true, Some("z")), key(false, None)]
        );
    }
}
