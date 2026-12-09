//! Platform-independent policy for owner-presence verification.
//!
//! This module is the single source of truth for what counts as a verified
//! owner verdict and what counts as an acceptable consent-prompt window.
//! Platform backends (`mac_ffi` on macOS, `windows_ffi` on Windows) funnel
//! their raw platform codes through the helpers here so the fail-closed rules
//! stay identical everywhere and stay unit-testable on every host.
//!
//! Invariant: a "verified" verdict may only follow an explicit user consent
//! ceremony (Windows Hello biometrics/PIN, macOS LocalAuthentication).
//! Being signed in, having an unlocked session, or any cached platform state
//! is never treated as verified.

/// Result of classifying a raw `UserConsentVerificationResult` code
/// (`Windows.Security.Credentials.UI.UserConsentVerificationResult`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConsentVerdict {
    /// An explicit user consent ceremony succeeded.
    Verified,
    /// The user actively dismissed the prompt.
    Canceled,
    /// The verifier exists but is not usable right now; never treated as
    /// success. Carries a user-facing reason.
    Unavailable(&'static str),
    /// The platform returned a code outside the documented range; fail closed.
    Unrecognized(i32),
}

/// `UserConsentVerificationResult` documented values (WinRT i4 enum).
const VERDICT_VERIFIED: i32 = 0;
const VERDICT_DEVICE_NOT_PRESENT: i32 = 1;
const VERDICT_NOT_CONFIGURED_FOR_USER: i32 = 2;
const VERDICT_DISABLED_BY_POLICY: i32 = 3;
const VERDICT_DEVICE_BUSY: i32 = 4;
const VERDICT_RETRIES_EXHAUSTED: i32 = 5;
const VERDICT_CANCELED: i32 = 6;

/// Maps a raw verification result code onto the fail-closed verdict.
/// Only `Verified` (0) is ever a success; unknown codes never open.
pub fn classify_verification(code: i32) -> ConsentVerdict {
    match code {
        VERDICT_VERIFIED => ConsentVerdict::Verified,
        VERDICT_CANCELED => ConsentVerdict::Canceled,
        VERDICT_DEVICE_NOT_PRESENT => ConsentVerdict::Unavailable("设备没有生物识别硬件"),
        VERDICT_NOT_CONFIGURED_FOR_USER => ConsentVerdict::Unavailable("本机未配置 Windows Hello"),
        VERDICT_DISABLED_BY_POLICY => ConsentVerdict::Unavailable("Windows Hello 已被策略禁用"),
        VERDICT_DEVICE_BUSY => ConsentVerdict::Unavailable("验证器正忙，请稍后重试"),
        VERDICT_RETRIES_EXHAUSTED => ConsentVerdict::Unavailable("多次验证失败"),
        other => ConsentVerdict::Unrecognized(other),
    }
}

/// Maps a raw `UserConsentVerifierAvailability` code onto capability.
/// `Ok(())` only for `Available` (0); everything else, including unknown
/// codes, is refused so an unexpected value can never open the gate.
pub fn capability_available(code: i32) -> Result<(), &'static str> {
    match code {
        0 => Ok(()),
        VERDICT_DEVICE_NOT_PRESENT => Err("设备没有生物识别硬件"),
        VERDICT_NOT_CONFIGURED_FOR_USER => Err("本机未配置 Windows Hello"),
        VERDICT_DISABLED_BY_POLICY => Err("Windows Hello 已被策略禁用"),
        VERDICT_DEVICE_BUSY => Err("验证器正忙，请稍后重试"),
        _ => Err("未知的 Windows Hello 可用性状态"),
    }
}

/// Fail-closed gate for the window that will own the consent prompt.
///
/// The platform caller pre-collects the raw facts; this function holds the
/// policy so it can be tested without Windows. The prompt must be bound to a
/// window of the calling process (never another process's foreground window)
/// that is real, visible, and enabled.
pub fn check_window_policy(
    hwnd: isize,
    is_window: bool,
    same_process: bool,
    visible: bool,
    enabled: bool,
) -> Result<(), &'static str> {
    if hwnd == 0 {
        return Err("缺少本进程窗口句柄，拒绝弹出身份验证");
    }
    if !is_window {
        return Err("窗口句柄无效，拒绝弹出身份验证");
    }
    if !same_process {
        return Err("窗口不属于本进程，拒绝绑定其他进程的窗口");
    }
    if !visible {
        return Err("窗口当前不可见，拒绝在其上弹出身份验证");
    }
    if !enabled {
        return Err("窗口已禁用，拒绝在其上弹出身份验证");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_zero_is_verified() {
        assert_eq!(classify_verification(0), ConsentVerdict::Verified);
        for code in [-1, 1, 2, 3, 4, 5, 6, 7, 42] {
            assert_ne!(classify_verification(code), ConsentVerdict::Verified);
        }
    }

    #[test]
    fn cancel_code_maps_to_canceled() {
        assert_eq!(classify_verification(6), ConsentVerdict::Canceled);
    }

    #[test]
    fn known_unavailable_codes_map_to_reasons() {
        let expected = [
            (1, "设备没有生物识别硬件"),
            (2, "本机未配置 Windows Hello"),
            (3, "Windows Hello 已被策略禁用"),
            (4, "验证器正忙，请稍后重试"),
            (5, "多次验证失败"),
        ];
        for (code, reason) in expected {
            assert_eq!(
                classify_verification(code),
                ConsentVerdict::Unavailable(reason),
                "code {code}"
            );
        }
    }

    #[test]
    fn unknown_verdict_codes_fail_closed() {
        for code in [7, -1, -2147483648, 2147483647, 999] {
            assert_eq!(
                classify_verification(code),
                ConsentVerdict::Unrecognized(code)
            );
        }
    }

    #[test]
    fn capability_only_available_at_zero() {
        assert_eq!(capability_available(0), Ok(()));
        for code in [-3, 1, 2, 3, 4, 5, 100] {
            assert!(capability_available(code).is_err(), "code {code}");
        }
    }

    #[test]
    fn unknown_capability_codes_fail_closed() {
        assert!(capability_available(42).is_err());
        assert!(capability_available(-1).is_err());
    }

    #[test]
    fn window_policy_accepts_only_own_visible_enabled_window() {
        let good = (1234usize as isize, true, true, true, true);
        assert_eq!(
            check_window_policy(good.0, good.1, good.2, good.3, good.4),
            Ok(())
        );
    }

    #[test]
    fn window_policy_rejects_every_failure_mode() {
        let cases: [(isize, bool, bool, bool, bool); 5] = [
            (0, true, true, true, true),     // missing handle
            (1234, false, true, true, true), // not a live window
            (1234, true, false, true, true), // another process's window
            (1234, true, true, false, true), // hidden window
            (1234, true, true, true, false), // disabled window
        ];
        for &(hwnd, is_window, same_process, visible, enabled) in &cases {
            assert!(
                check_window_policy(hwnd, is_window, same_process, visible, enabled).is_err(),
                "case {hwnd}/{is_window}/{same_process}/{visible}/{enabled}"
            );
        }
    }
}
