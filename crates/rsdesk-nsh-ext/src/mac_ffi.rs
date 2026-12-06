#![cfg(target_os = "macos")]

use std::ffi::{CStr, CString, c_char, c_void};

pub type ShortcutForwardFn =
    extern "C" fn(key_code: u16, modifiers: u64, down: bool, user_data: *mut c_void);

unsafe extern "C" {
    pub fn rsdesk_mac_video_view_create() -> *mut c_void;
    pub fn rsdesk_mac_video_view_get_nsview(ptr: *mut c_void) -> *mut c_void;
    pub fn rsdesk_mac_video_view_feed_annex_b(
        ptr: *mut c_void,
        bytes: *const u8,
        len: usize,
        pts_us: i64,
    );
    pub fn rsdesk_mac_video_view_destroy(ptr: *mut c_void);

    pub fn rsdesk_mac_audio_player_create() -> *mut c_void;
    pub fn rsdesk_mac_audio_player_feed_opus(ptr: *mut c_void, bytes: *const u8, len: usize);
    pub fn rsdesk_mac_audio_player_destroy(ptr: *mut c_void);

    pub fn rsdesk_mac_biometrics_authorize(reason: *const c_char) -> bool;
    pub fn rsdesk_mac_launch_agent_install(err_buf: *mut c_char, err_cap: usize) -> bool;
    pub fn rsdesk_mac_launch_agent_stop(err_buf: *mut c_char, err_cap: usize) -> bool;
    pub fn rsdesk_mac_shortcut_configure(
        enabled: bool,
        callback: Option<ShortcutForwardFn>,
        user_data: *mut c_void,
    );
}

pub fn authorize_owner(reason: &str) -> bool {
    let Ok(cstr) = CString::new(reason) else {
        return false;
    };
    unsafe { rsdesk_mac_biometrics_authorize(cstr.as_ptr()) }
}

pub fn install_launch_agent() -> Result<(), String> {
    let mut buf = vec![0i8; 512];
    let ok = unsafe { rsdesk_mac_launch_agent_install(buf.as_mut_ptr(), buf.len()) };
    if ok {
        Ok(())
    } else {
        let msg = unsafe { CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        Err(if msg.is_empty() {
            "LaunchAgent install failed".into()
        } else {
            msg
        })
    }
}

pub fn stop_launch_agent() -> Result<(), String> {
    let mut buf = vec![0i8; 512];
    let ok = unsafe { rsdesk_mac_launch_agent_stop(buf.as_mut_ptr(), buf.len()) };
    if ok {
        Ok(())
    } else {
        let msg = unsafe { CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        Err(if msg.is_empty() {
            "LaunchAgent stop failed".into()
        } else {
            msg
        })
    }
}
