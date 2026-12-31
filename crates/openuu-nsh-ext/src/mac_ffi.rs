#![cfg(target_os = "macos")]

use std::ffi::{CStr, CString, c_char, c_void};

/// Callback for one pointer/button/wheel/key event captured by a native video
/// view. The event kind selects which of the scalar fields carry meaning:
/// 1 = move, 2 = button, 3 = wheel, 4 = key. A key that types also carries
/// its text, UTF-8 and not NUL terminated.
pub type ViewInputFn = extern "C" fn(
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
);

/// Callback for one composed text event (IME commit) captured by a native
/// video view. The text is UTF-8 and is not NUL terminated.
pub type ViewTextFn = extern "C" fn(text: *const c_char, len: usize, user_data: *mut c_void);

unsafe extern "C" {
    pub fn openuu_mac_clipboard_count() -> i64;
    pub fn openuu_mac_clipboard_asks() -> bool;
    pub fn openuu_mac_clipboard_read(directory: *const c_char) -> *mut c_char;
    pub fn openuu_mac_clipboard_write(json: *const c_char, expected: i64) -> i64;
    pub fn openuu_mac_string_free(string: *mut c_char);
    pub fn openuu_mac_video_view_create() -> *mut c_void;
    pub fn openuu_mac_video_view_get_nsview(ptr: *mut c_void) -> *mut c_void;
    pub fn openuu_mac_video_view_feed_annex_b(
        ptr: *mut c_void,
        bytes: *const u8,
        len: usize,
        pts_us: i64,
    );
    /// Shows a picture of the lossless screen stream, copied before the call returns. False when
    /// it could not be taken.
    pub fn openuu_mac_video_view_show_bgra(
        ptr: *mut c_void,
        pixels: *const u32,
        width: usize,
        height: usize,
    ) -> bool;
    pub fn openuu_mac_video_view_reset(ptr: *mut c_void);
    pub fn openuu_mac_video_view_take_keyboard(ptr: *mut c_void);
    pub fn openuu_mac_video_view_state(ptr: *mut c_void) -> u32;
    pub fn openuu_mac_video_view_destroy(ptr: *mut c_void);
    pub fn openuu_mac_video_view_set_input_handler(
        ptr: *mut c_void,
        input: Option<ViewInputFn>,
        text: Option<ViewTextFn>,
        user_data: *mut c_void,
    );

    pub fn openuu_mac_audio_player_create() -> *mut c_void;
    pub fn openuu_mac_audio_player_feed_opus(ptr: *mut c_void, bytes: *const u8, len: usize);
    pub fn openuu_mac_audio_player_destroy(ptr: *mut c_void);

    pub fn openuu_mac_biometrics_authorize(reason: *const c_char) -> bool;
    pub fn openuu_mac_show_service_key(key: *const c_char) -> bool;
    pub fn openuu_mac_open_privacy_pane(screen_capture: bool) -> bool;
    pub fn openuu_mac_reveal_host_app() -> bool;
    pub fn openuu_mac_launch_agent_outdated(sharing: bool) -> bool;
    pub fn openuu_mac_launch_agent_can_restart() -> bool;
    pub fn openuu_mac_launch_agent_retire();
    pub fn openuu_mac_launch_agent_install(err_buf: *mut c_char, err_cap: usize) -> bool;
    pub fn openuu_mac_launch_agent_stop(err_buf: *mut c_char, err_cap: usize) -> bool;
    pub fn openuu_mac_remote_app_target(out_buf: *mut c_char, out_cap: usize) -> bool;
    pub fn openuu_mac_remote_app_open(
        host_id: *const c_char,
        app_id: *const c_char,
        app_name: *const c_char,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> bool;
    pub fn openuu_mac_shortcut_configure(enabled: bool);

    pub fn openuu_mac_passkey_capability(
        rp_id: *const c_char,
        out_buf: *mut c_char,
        out_cap: usize,
    ) -> bool;
    pub fn openuu_mac_passkey_register(
        req_json: *const c_char,
        out_buf: *mut c_char,
        out_cap: usize,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> bool;
    pub fn openuu_mac_passkey_login(
        req_json: *const c_char,
        out_buf: *mut c_char,
        out_cap: usize,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> bool;
    pub fn openuu_mac_keychain_save_master(
        seed: *const u8,
        seed_len: usize,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> bool;
    pub fn openuu_mac_keychain_load_master(
        reason: *const c_char,
        out_seed: *mut u8,
        out_cap: usize,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> bool;
    pub fn openuu_mac_keychain_wipe_account();

    pub fn openuu_mac_keychain_set(account: *const c_char, secret: *const c_char) -> i32;
    pub fn openuu_mac_keychain_has(account: *const c_char) -> bool;
    pub fn openuu_mac_keychain_get(account: *const c_char) -> *mut c_char;
    pub fn openuu_mac_keychain_delete(account: *const c_char) -> i32;
}

pub fn authorize_owner(reason: &str) -> bool {
    let Ok(cstr) = CString::new(reason) else {
        return false;
    };
    // SAFETY: `cstr` is a live NUL-terminated string for the duration of the call.
    unsafe { openuu_mac_biometrics_authorize(cstr.as_ptr()) }
}

pub fn launch_agent_outdated(sharing: bool) -> bool {
    // SAFETY: takes no arguments and only reads the app bundle and the installed agent file.
    unsafe { openuu_mac_launch_agent_outdated(sharing) }
}

pub fn can_restart_launch_agent() -> bool {
    // SAFETY: takes no arguments and only reads the current app location and metadata.
    unsafe { openuu_mac_launch_agent_can_restart() }
}

pub fn retire_launch_agent() {
    // SAFETY: takes no arguments. It only touches the login item of the installed app.
    unsafe { openuu_mac_launch_agent_retire() }
}

pub fn install_launch_agent() -> Result<(), String> {
    let mut buf = vec![0i8; 512];
    // SAFETY: `buf` is a live buffer of the length the callee is told about.
    let ok = unsafe { openuu_mac_launch_agent_install(buf.as_mut_ptr(), buf.len()) };
    if ok {
        Ok(())
    } else {
        // SAFETY: the callee wrote a NUL-terminated message into `buf` on failure.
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
    // SAFETY: `buf` is a live buffer of the length the callee is told about.
    let ok = unsafe { openuu_mac_launch_agent_stop(buf.as_mut_ptr(), buf.len()) };
    if ok {
        Ok(())
    } else {
        // SAFETY: the callee wrote a NUL-terminated message into `buf` on failure.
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

pub fn remote_app_target() -> Result<Option<String>, String> {
    let mut buf = vec![0i8; 8192];
    // SAFETY: `buf` is a live buffer of the length the callee is told about.
    if !unsafe { openuu_mac_remote_app_target(buf.as_mut_ptr(), buf.len()) } {
        return Err("invalid remote application launch metadata".into());
    }
    // SAFETY: the callee wrote a NUL-terminated JSON document into `buf`.
    let json = unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_str()
        .map_err(|_| "invalid remote application launch metadata".to_string())?;
    Ok((json != "null").then(|| json.to_string()))
}

pub fn open_remote_app(host_id: &str, app_id: &str, app_name: &str) -> Result<(), String> {
    let host_id = CString::new(host_id).map_err(|_| "invalid host ID".to_string())?;
    let app_id = CString::new(app_id).map_err(|_| "invalid application ID".to_string())?;
    let app_name = CString::new(app_name).map_err(|_| "invalid application name".to_string())?;
    let mut err = vec![0i8; 2048];
    // SAFETY: the three `CString`s are NUL-terminated and live for the call;
    // `err` is a live buffer of the length the callee is told about.
    let ok = unsafe {
        openuu_mac_remote_app_open(
            host_id.as_ptr(),
            app_id.as_ptr(),
            app_name.as_ptr(),
            err.as_mut_ptr(),
            err.len(),
        )
    };
    if ok {
        Ok(())
    } else {
        // SAFETY: the callee wrote a NUL-terminated message into `err` on failure.
        let message = unsafe { CStr::from_ptr(err.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        Err(if message.is_empty() {
            "无法打开远程应用".into()
        } else {
            message
        })
    }
}

pub fn passkey_capability(rp_id: &str) -> Result<String, String> {
    let c_rp = CString::new(rp_id).map_err(|_| "invalid rp_id".to_string())?;
    let mut out = vec![0i8; 4096];
    // SAFETY: `c_rp` is NUL-terminated and live; `out` is a live buffer of the
    // length the callee is told about.
    let ok = unsafe { openuu_mac_passkey_capability(c_rp.as_ptr(), out.as_mut_ptr(), out.len()) };
    if ok {
        // SAFETY: the callee wrote a NUL-terminated document into `out`.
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
        openuu_mac_passkey_register(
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
        openuu_mac_passkey_login(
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
        openuu_mac_keychain_save_master(seed.as_ptr(), seed.len(), err.as_mut_ptr(), err.len())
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
        openuu_mac_keychain_load_master(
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
    unsafe { openuu_mac_keychain_wipe_account() }
}

/// Never says more than this: what went wrong with a password must not show any of it.
const KEYCHAIN_FAILED: &str = "钥匙串没有存取这个密码";

/// Keeps `secret` for `account`, in place of the one before. An empty one only forgets that.
pub fn keychain_set(account: &str, secret: &str) -> Result<(), String> {
    let account = CString::new(account).map_err(|_| KEYCHAIN_FAILED)?;
    let secret = CString::new(secret).map_err(|_| KEYCHAIN_FAILED)?;
    // SAFETY: both are live NUL-terminated strings for the duration of the call.
    match unsafe { openuu_mac_keychain_set(account.as_ptr(), secret.as_ptr()) } {
        0 => Ok(()),
        _ => Err(KEYCHAIN_FAILED.into()),
    }
}

/// Whether a password is kept for `account`. Nothing is read.
pub fn keychain_has(account: &str) -> bool {
    let Ok(account) = CString::new(account) else {
        return false;
    };
    // SAFETY: `account` is a live NUL-terminated string for the duration of the call.
    unsafe { openuu_mac_keychain_has(account.as_ptr()) }
}

/// What is kept for `account`, if anything is and may be read. It is only ever given to the
/// session that types it, never to the screen.
pub fn keychain_get(account: &str) -> Option<String> {
    let account = CString::new(account).ok()?;
    // SAFETY: a live C string in; out, a string the Swift side allocates, freed below, or null.
    let secret = unsafe { openuu_mac_keychain_get(account.as_ptr()) };
    if secret.is_null() {
        return None;
    }
    // SAFETY: just checked to be there.
    let copy = unsafe { CStr::from_ptr(secret) }
        .to_string_lossy()
        .into_owned();
    unsafe { openuu_mac_string_free(secret) };
    Some(copy)
}

pub fn keychain_delete(account: &str) -> Result<(), String> {
    let account = CString::new(account).map_err(|_| KEYCHAIN_FAILED)?;
    // SAFETY: `account` is a live NUL-terminated string for the duration of the call.
    match unsafe { openuu_mac_keychain_delete(account.as_ptr()) } {
        0 => Ok(()),
        _ => Err(KEYCHAIN_FAILED.into()),
    }
}
