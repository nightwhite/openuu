//! Windows Hello (`Windows.Security.Credentials.UI.UserConsentVerifier`)
//! owner-presence verification for the Windows desktop process.
//!
//! Contract — every path fails closed except an explicit successful consent
//! ceremony bound to this process's own window:
//! - Success requires a real `UserConsentVerificationResult::Verified`
//!   verdict from a Windows Hello prompt that was parented to a window we
//!   validated as: a live window, owned by this process, visible, and
//!   enabled. Being signed in or having the screen unlocked is never a
//!   success on its own.
//! - User dismissal maps to [`OwnerVerifyError::Cancelled`]; unconfigured /
//!   policy-disabled / no-hardware maps to
//!   [`OwnerVerifyError::VerifierUnavailable`] after an explicit
//!   `CheckAvailabilityAsync` preflight (so a sensitive action can never
//!   trigger a Windows Hello *enrollment* flow); an unknown result code maps
//!   to a platform failure. None of these ever grant the action.
//! - A missing, foreign-process, hidden, or disabled HWND refuses to prompt
//!   at all ([`OwnerVerifyError::WindowPolicy`]); the OS also refuses
//!   cross-process parents, this is defense in depth, not a substitute.
//! - The blocking call refuses to run on the thread that owns the target
//!   window (that would freeze the UI); use the async [`authorize_owner`]
//!   wrapper (or any dedicated worker thread) instead.
//!
//! The caller (desktop shell glue) must register its real top-level window
//! once at startup via [`register_main_window`]; until then
//! [`main_window_handle`] returns 0 and every verification fails closed.
//!
//! NOTE: compile-checked only (`cargo check --target x86_64-pc-windows-gnu`).
//! The COM apartment flow (MTA init + blocking `join()`) and the
//! `RequestVerificationForWindowAsync` parenting behavior still need a real
//! Windows machine pass before shipping.

use std::sync::atomic::{AtomicIsize, Ordering};

use windows::Security::Credentials::UI::{UserConsentVerificationResult, UserConsentVerifier};
use windows::Win32::Foundation::{HWND, RPC_E_CHANGED_MODE};
use windows::Win32::System::Com::{
    COINIT_DISABLE_OLE1DDE, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::System::WinRT::IUserConsentVerifierInterop;
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowThreadProcessId, IsWindow, IsWindowVisible,
};
use windows::core::{HSTRING, factory};
use windows_future::{AsyncStatus, IAsyncOperation};

use crate::owner_consent::{
    ConsentVerdict, capability_available, check_window_policy, classify_verification,
};

/// Handle of the desktop process's own top-level window, registered once by
/// the UI glue at startup. 0 means "not registered", which fails closed.
static MAIN_WINDOW: AtomicIsize = AtomicIsize::new(0);

/// Registers the desktop process's own visible top-level window so sensitive
/// account actions can parent the Windows Hello prompt to it.
pub fn register_main_window(hwnd: isize) {
    MAIN_WINDOW.store(hwnd, Ordering::Release);
}

/// Returns the registered main window handle (0 = unregistered).
pub fn main_window_handle() -> isize {
    MAIN_WINDOW.load(Ordering::Acquire)
}

/// Why an owner verification did not (or must not) happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerVerifyError {
    /// The user actively dismissed the Windows Hello prompt.
    Cancelled,
    /// Windows Hello is unusable on this machine / right now (no hardware,
    /// not configured, disabled by policy, busy, or unknown state code).
    VerifierUnavailable(&'static str),
    /// The supplied window failed the own-process/visible/enabled policy, so
    /// no prompt was ever shown.
    WindowPolicy(&'static str),
    /// A WinRT/COM call failed unexpectedly; never a silent pass.
    Platform(String),
}

impl OwnerVerifyError {
    /// User-facing message, consistent with the existing account flows.
    pub fn user_message(&self) -> String {
        match self {
            Self::Cancelled => "身份验证已取消".to_string(),
            Self::VerifierUnavailable(r) => {
                format!("本机无法进行 Windows Hello 身份验证：{r}")
            }
            Self::WindowPolicy(r) => format!("无法安全弹出身份验证：{r}"),
            Self::Platform(e) => format!("身份验证调用失败：{e}"),
        }
    }
}

impl std::fmt::Display for OwnerVerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.user_message())
    }
}

impl std::error::Error for OwnerVerifyError {}

/// Initializes COM on the calling worker thread (MTA) and balances it out.
/// A thread already pinned to another apartment (STA) is tolerated without
/// uninitializing someone else's apartment.
struct ComApartment(bool);

impl ComApartment {
    fn init() -> Result<Self, OwnerVerifyError> {
        // SAFETY: the apartment is balanced by `ComApartment::drop`.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED | COINIT_DISABLE_OLE1DDE) };
        if hr.is_ok() {
            Ok(Self(true))
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self(false))
        } else {
            Err(OwnerVerifyError::Platform(format!(
                "CoInitializeEx 失败: {}",
                hr.message()
            )))
        }
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: the matching `CoInitializeEx` succeeded on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

struct WindowFacts {
    is_window: bool,
    same_process: bool,
    visible: bool,
    enabled: bool,
    owner_thread: u32,
}

/// Collects raw user32 facts about `hwnd` before any policy decision.
/// These Win32 calls tolerate arbitrary caller-supplied handle values.
///
/// # Safety
/// `hwnd` must be either 0 or a value the OS will accept as a window handle
/// probe (any caller-supplied integer is tolerated by these user32 queries).
unsafe fn collect_window_facts(hwnd: isize) -> WindowFacts {
    // SAFETY: user32 window queries with a caller-supplied handle value.
    unsafe {
        let h = HWND(hwnd as *mut core::ffi::c_void);
        let mut pid = 0u32;
        let is_window = IsWindow(Some(h)).as_bool();
        let owner_thread = GetWindowThreadProcessId(h, Some(&mut pid));
        WindowFacts {
            is_window,
            same_process: pid != 0 && pid == std::process::id(),
            visible: is_window && IsWindowVisible(h).as_bool(),
            enabled: is_window && IsWindowEnabled(h).as_bool(),
            owner_thread,
        }
    }
}

/// True iff `hwnd` is a live, visible, enabled window owned by this process.
/// Exported so glue code can sanity-check a handle before registering it.
pub fn is_own_visible_window(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    // SAFETY: user32 window queries with a caller-supplied handle value.
    let facts = unsafe { collect_window_facts(hwnd) };
    check_window_policy(
        hwnd,
        facts.is_window,
        facts.same_process,
        facts.visible,
        facts.enabled,
    )
    .is_ok()
}

fn classify_join_failure(
    op: &IAsyncOperation<UserConsentVerificationResult>,
    err: windows::core::Error,
) -> OwnerVerifyError {
    // A user dismissal surfaces as a failed GetResults on a Canceled
    // operation; reclassify it so cancelling never looks like a crash.
    match op.Status() {
        Ok(AsyncStatus::Canceled) => OwnerVerifyError::Cancelled,
        _ => OwnerVerifyError::Platform(err.to_string()),
    }
}

/// Non-blocking capability probe: `Ok(())` only when Windows Hello is
/// available right now. Blocking; run on a worker thread.
pub fn consent_available_blocking() -> Result<(), OwnerVerifyError> {
    let _com = ComApartment::init()?;
    let op = UserConsentVerifier::CheckAvailabilityAsync()
        .map_err(|e| OwnerVerifyError::Platform(e.to_string()))?;
    let availability = op
        .join()
        .map_err(|e| OwnerVerifyError::Platform(e.to_string()))?;
    capability_available(availability.0).map_err(OwnerVerifyError::VerifierUnavailable)
}

/// Blocking owner-presence verification (Windows Hello) parented to `hwnd`.
///
/// `hwnd` must be this process's own live, visible, enabled window — see
/// [`is_own_visible_window`]; 0 (or an unregistered
/// [`main_window_handle`](self::main_window_handle)) fails closed before any
/// prompt is created. MUST be called from a worker thread, never the thread
/// that owns `hwnd` (the guard refuses that case). Intended to be invoked via
/// [`authorize_owner`] or from the existing worker threads that already run
/// the account flows.
pub fn authorize_owner_blocking(reason: &str, hwnd: isize) -> Result<(), OwnerVerifyError> {
    // SAFETY: user32 window queries with a caller-supplied handle value.
    let facts = unsafe { collect_window_facts(hwnd) };
    check_window_policy(
        hwnd,
        facts.is_window,
        facts.same_process,
        facts.visible,
        facts.enabled,
    )
    .map_err(OwnerVerifyError::WindowPolicy)?;
    // SAFETY: the call only reads the calling thread's id.
    if facts.owner_thread != 0 && facts.owner_thread == unsafe { GetCurrentThreadId() } {
        return Err(OwnerVerifyError::Platform(
            "身份验证不得在拥有目标窗口的 UI 线程上阻塞执行".into(),
        ));
    }

    let _com = ComApartment::init()?;

    // Preflight availability: an unconfigured machine must get a precise
    // refusal instead of a Windows Hello enrollment prompt mid-action.
    let op = UserConsentVerifier::CheckAvailabilityAsync()
        .map_err(|e| OwnerVerifyError::Platform(e.to_string()))?;
    let availability = op
        .join()
        .map_err(|e| OwnerVerifyError::Platform(e.to_string()))?;
    capability_available(availability.0).map_err(OwnerVerifyError::VerifierUnavailable)?;

    // Desktop apps parent the system prompt to their own window through the
    // interop factory; the windowed variant is mandatory here so the prompt
    // cannot detach to another process's foreground window.
    let interop: IUserConsentVerifierInterop =
        factory::<UserConsentVerifier, IUserConsentVerifierInterop>()
            .map_err(|e| OwnerVerifyError::Platform(e.to_string()))?;
    let message = HSTRING::from(reason);
    // SAFETY: the interop call only hands the window handle to the verifier.
    let op: IAsyncOperation<UserConsentVerificationResult> = unsafe {
        interop.RequestVerificationForWindowAsync::<IAsyncOperation<UserConsentVerificationResult>>(
            HWND(hwnd as *mut core::ffi::c_void),
            &message,
        )
    }
    .map_err(|e| OwnerVerifyError::Platform(e.to_string()))?;

    let verdict = op.join().map_err(|e| classify_join_failure(&op, e))?;
    match classify_verification(verdict.0) {
        ConsentVerdict::Verified => Ok(()),
        ConsentVerdict::Canceled => Err(OwnerVerifyError::Cancelled),
        ConsentVerdict::Unavailable(r) => Err(OwnerVerifyError::VerifierUnavailable(r)),
        ConsentVerdict::Unrecognized(code) => Err(OwnerVerifyError::Platform(format!(
            "Windows Hello 返回了未知验证结果码 {code}"
        ))),
    }
}

/// Async owner-presence verification; runs the blocking Windows Hello prompt
/// on a blocking worker thread so the UI/runtime stays responsive. Error is
/// already rendered as the user-facing message, matching the account flows'
/// `Result<_, String>` convention.
pub async fn authorize_owner(reason: String, hwnd: isize) -> Result<(), String> {
    let joined = tokio::task::spawn_blocking(move || authorize_owner_blocking(&reason, hwnd)).await;
    match joined {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(e.user_message()),
        Err(e) => Err(format!("身份验证任务被中止: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_handle_is_refused_without_prompting() {
        assert_eq!(
            authorize_owner_blocking("单元测试", 0),
            Err(OwnerVerifyError::WindowPolicy(
                "缺少本进程窗口句柄，拒绝弹出身份验证"
            ))
        );
    }

    #[test]
    fn registered_handle_round_trips() {
        register_main_window(0x00AB_CDEFusize as isize);
        assert_eq!(main_window_handle(), 0x00AB_CDEFusize as isize);
        register_main_window(0);
    }

    #[test]
    fn zero_handle_is_not_own_visible_window() {
        assert!(!is_own_visible_window(0));
    }

    #[test]
    fn user_message_conventions() {
        assert_eq!(OwnerVerifyError::Cancelled.user_message(), "身份验证已取消");
        assert!(
            OwnerVerifyError::WindowPolicy("x")
                .user_message()
                .starts_with("无法安全弹出身份验证")
        );
    }
}
