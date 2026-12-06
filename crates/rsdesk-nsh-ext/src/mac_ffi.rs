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

    pub fn rsdesk_mac_passkey_capability(
        rp_id: *const c_char,
        out_buf: *mut c_char,
        out_cap: usize,
    ) -> bool;
    pub fn rsdesk_mac_passkey_register(
        req_json: *const c_char,
        out_buf: *mut c_char,
        out_cap: usize,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> bool;
    pub fn rsdesk_mac_passkey_login(
        req_json: *const c_char,
        out_buf: *mut c_char,
        out_cap: usize,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> bool;
    pub fn rsdesk_mac_keychain_save_master(
        seed: *const u8,
        seed_len: usize,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> bool;
    pub fn rsdesk_mac_keychain_load_master(
        reason: *const c_char,
        out_seed: *mut u8,
        out_cap: usize,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> bool;
    pub fn rsdesk_mac_keychain_wipe_account();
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

pub fn passkey_capability(rp_id: &str) -> Result<String, String> {
    let c_rp = CString::new(rp_id).map_err(|_| "invalid rp_id".to_string())?;
    let mut out = vec![0i8; 4096];
    let ok = unsafe { rsdesk_mac_passkey_capability(c_rp.as_ptr(), out.as_mut_ptr(), out.len()) };
    if ok {
        Ok(unsafe { CStr::from_ptr(out.as_ptr()) }
            .to_string_lossy()
            .into_owned())
    } else {
        Err("passkey capability query failed".into())
    }
}

pub fn passkey_register(req_json: &str) -> Result<String, String> {
    let c_req = CString::new(req_json).map_err(|_| "invalid passkey request".to_string())?;
    let mut out = vec![0i8; 65536];
    let mut err = vec![0i8; 1024];
    let ok = unsafe {
        rsdesk_mac_passkey_register(
            c_req.as_ptr(),
            out.as_mut_ptr(),
            out.len(),
            err.as_mut_ptr(),
            err.len(),
        )
    };
    if ok {
        Ok(unsafe { CStr::from_ptr(out.as_ptr()) }
            .to_string_lossy()
            .into_owned())
    } else {
        let msg = unsafe { CStr::from_ptr(err.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        Err(if msg.is_empty() {
            "passkey registration failed".into()
        } else {
            msg
        })
    }
}

pub fn passkey_login(req_json: &str) -> Result<String, String> {
    let c_req = CString::new(req_json).map_err(|_| "invalid passkey request".to_string())?;
    let mut out = vec![0i8; 65536];
    let mut err = vec![0i8; 1024];
    let ok = unsafe {
        rsdesk_mac_passkey_login(
            c_req.as_ptr(),
            out.as_mut_ptr(),
            out.len(),
            err.as_mut_ptr(),
            err.len(),
        )
    };
    if ok {
        Ok(unsafe { CStr::from_ptr(out.as_ptr()) }
            .to_string_lossy()
            .into_owned())
    } else {
        let msg = unsafe { CStr::from_ptr(err.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        Err(if msg.is_empty() {
            "passkey login failed".into()
        } else {
            msg
        })
    }
}

pub fn keychain_save_master(seed: &[u8; 32]) -> Result<(), String> {
    let mut err = vec![0i8; 512];
    let ok = unsafe {
        rsdesk_mac_keychain_save_master(seed.as_ptr(), seed.len(), err.as_mut_ptr(), err.len())
    };
    if ok {
        Ok(())
    } else {
        let msg = unsafe { CStr::from_ptr(err.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        Err(if msg.is_empty() {
            "keychain save failed".into()
        } else {
            msg
        })
    }
}

pub fn keychain_load_master(reason: &str) -> Result<[u8; 32], String> {
    let c_reason = CString::new(reason).map_err(|_| "invalid reason".to_string())?;
    let mut seed = [0u8; 32];
    let mut err = vec![0i8; 512];
    let ok = unsafe {
        rsdesk_mac_keychain_load_master(
            c_reason.as_ptr(),
            seed.as_mut_ptr(),
            seed.len(),
            err.as_mut_ptr(),
            err.len(),
        )
    };
    if ok {
        Ok(seed)
    } else {
        let msg = unsafe { CStr::from_ptr(err.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        Err(if msg.is_empty() {
            "keychain load failed".into()
        } else {
            msg
        })
    }
}

pub fn keychain_wipe_account() {
    unsafe { rsdesk_mac_keychain_wipe_account() }
}
