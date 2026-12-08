#![cfg(target_os = "macos")]

use std::collections::HashMap;
use std::ffi::c_void;
use std::rc::Rc;
use std::sync::{Mutex, OnceLock};

use nsh_core::JsonValue;
use nsh_platform_macos::{
    ComponentContext, NativeComponent, objc2::rc::Retained, objc2_app_kit::NSView,
};

use crate::mac_ffi;

const NAME: &str = "openuu.video";

static VIDEO_HANDLES: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();

fn handles_map() -> &'static Mutex<HashMap<String, usize>> {
    VIDEO_HANDLES.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn push_annex_b_frame(stream_id: &str, annex_b: &[u8], pts_us: i64) {
    if stream_id.is_empty() || annex_b.is_empty() {
        return;
    }
    let handle = handles_map().lock().unwrap().get(stream_id).copied();
    if let Some(addr) = handle {
        unsafe {
            mac_ffi::openuu_mac_video_view_feed_annex_b(
                addr as *mut c_void,
                annex_b.as_ptr(),
                annex_b.len(),
                pts_us,
            );
        }
    }
}

struct OpenuuVideoView {
    native_handle: *mut c_void,
    view: Retained<NSView>,
    stream_id: String,
}

impl Drop for OpenuuVideoView {
    fn drop(&mut self) {
        if !self.stream_id.is_empty() {
            let mut map = handles_map().lock().unwrap();
            if map.get(&self.stream_id).copied() == Some(self.native_handle as usize) {
                map.remove(&self.stream_id);
            }
        }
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
        if name == "streamId" {
            let next_id = value
                .and_then(JsonValue::as_str)
                .unwrap_or_default()
                .to_owned();
            let mut map = handles_map().lock().unwrap();
            if !self.stream_id.is_empty()
                && map.get(&self.stream_id).copied() == Some(self.native_handle as usize)
            {
                map.remove(&self.stream_id);
            }
            self.stream_id = next_id;
            if !self.stream_id.is_empty() {
                map.insert(self.stream_id.clone(), self.native_handle as usize);
            }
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
            Box::new(OpenuuVideoView {
                native_handle,
                view,
                stream_id: String::new(),
            })
        }),
    );
}
