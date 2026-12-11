//! Platform-independent selection of a PID owning a matching visible window.
//! The host protocol carries a PID but no window ID, so ambiguous or missing
//! matches are reported instead of choosing among them.

use std::collections::HashSet;
#[cfg(any(windows, test))]
use std::path::Path;

#[cfg(any(windows, test))]
use crate::manifest::path_key;
use crate::manifest::{AppEntry, RawShortcut, RunningProcess};
use crate::protocol::{BridgePermissions, WindowEntryView};

#[cfg(any(windows, test))]
pub(crate) fn win32_window_matches(
    window_pid: u32,
    launched_pid: Option<u32>,
    executable: Option<&Path>,
    target: &Path,
) -> bool {
    launched_pid == Some(window_pid)
        && executable.is_some_and(|path| path_key(path) == path_key(target))
}

/// A visible top-level window and the process Windows reports as its owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowOwner {
    pub handle: usize,
    pub pid: u32,
}

#[cfg(any(windows, test))]
pub(crate) struct WindowTokens {
    seed: u32,
    issued: u64,
}

#[cfg(any(windows, test))]
impl WindowTokens {
    pub(crate) fn new(seed: u32) -> Self {
        Self { seed, issued: 0 }
    }

    pub(crate) fn exhausted(&self) -> bool {
        self.issued >= u64::from(u32::MAX)
    }

    pub(crate) fn next(&mut self) -> Result<u32, String> {
        let space = u64::from(u32::MAX);
        if self.exhausted() {
            return Err("window token space exhausted; restart the bridge".into());
        }
        let token = ((u64::from(self.seed) + self.issued) % space + 1) as u32;
        self.issued += 1;
        Ok(token)
    }
}

/// Result while the bridge waits for the launched app to expose a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowOwnerMatch {
    /// One matching target window, and its owner PID owns no other visible
    /// top-level window, so the PID alone identifies the target window.
    Found(u32),
    /// No decision yet; poll again before the deadline.
    Pending,
    /// Target-identity windows exist but a PID can not single one out, or the
    /// owner PID also owns unrelated visible windows.
    Ambiguous,
    /// No window with the expected target identity was found.
    Missing,
}

/// Rejects service or alternate-desktop contexts before bridge startup.
pub fn validate_interactive_desktop(
    session_id: u32,
    window_station: &str,
    desktop: &str,
) -> Result<(), &'static str> {
    if session_id == 0 {
        return Err("the bridge is running in service session 0, not an interactive user session");
    }
    if !window_station.eq_ignore_ascii_case("WinSta0") {
        return Err("the bridge is not attached to the interactive WinSta0 window station");
    }
    if !desktop.eq_ignore_ascii_case("Default") {
        return Err("the bridge is not attached to the interactive Default desktop");
    }
    Ok(())
}

/// Everything the bridge needs from the operating system.
pub trait HostPlatform {
    /// Current capture capability and interactive desktop state.
    fn check_permissions(&mut self) -> Result<BridgePermissions, String>;

    /// Entries from the user's and public Start Menus plus AppsFolder.
    fn discover(&mut self) -> Result<Vec<RawShortcut>, String>;

    /// Snapshot of running processes in the interactive session.
    fn running_processes(&mut self) -> Result<Vec<RunningProcess>, String>;

    /// Lists visible windows with opaque bridge-owned IDs.
    fn list_windows(&mut self) -> Result<Vec<WindowEntryView>, String>;

    /// Starts a window capture and returns only after its first encoded frame.
    fn start_window_media(&mut self, pid: i32, window_id: u32) -> Result<(), String>;

    /// Stops the current capture, if any.
    fn stop_media(&mut self) -> Result<(), String>;

    /// Asks the live capture to encode its next frame as an IDR keyframe.
    /// Errors when no capture is running; the keyframe itself is
    /// asynchronous, so success only means the request reached the capture.
    fn request_keyframe(&mut self) -> Result<(), String>;

    /// Copies controller text to the interactive user's clipboard.
    fn set_clipboard(&mut self, text: &str) -> Result<(), String>;

    /// Releases the keys and buttons a previous session left held down.
    fn release_stuck_inputs(&mut self) -> Result<(), String>;

    /// Injects one input action into the selected window.
    fn inject_window_action(
        &mut self,
        pid: i32,
        window_id: u32,
        action: &crate::protocol::WindowAction,
    ) -> Result<(), String>;

    /// Launches a local manifest entry and returns the PID of a unique
    /// matching visible window, or an error when it cannot be distinguished.
    fn spawn(&mut self, app: &AppEntry) -> Result<u32, String>;
}

/// Selects the owner PID of the launched application's window.
///
/// A window counts only when the caller established its target identity: for Win32
/// the owner PID matches the Shell result and its image path equals the shortcut
/// target; for packaged apps
/// the window AppUserModelID (or the owning process AUMID) equals the target
/// AUMID. Process ancestry alone never proves identity, so windows of unknown
/// children (updaters, browsers spawned by a launcher) are never accepted.
///
/// The host protocol returns a PID without a window ID, so a result requires
/// exactly one identity-matching window whose owner PID owns no other visible
/// top-level window. An already-existing window is only usable when the
/// activation API itself returned the owning PID (packaged-app reuse).
pub fn select_window_owner_pid(
    windows: &[WindowOwner],
    identity_matches: &HashSet<usize>,
    previous_handles: &HashSet<usize>,
    launched_pid: Option<u32>,
    final_attempt: bool,
) -> WindowOwnerMatch {
    let matched: Vec<&WindowOwner> = windows
        .iter()
        .filter(|window| identity_matches.contains(&window.handle))
        .collect();

    if matched.is_empty() {
        return if final_attempt {
            WindowOwnerMatch::Missing
        } else {
            WindowOwnerMatch::Pending
        };
    }

    // A PID can identify a window only when it owns exactly one visible
    // top-level window and that window is the identity match.
    let unambiguous: Vec<&WindowOwner> = matched
        .iter()
        .copied()
        .filter(|window| {
            windows
                .iter()
                .all(|other| other.pid != window.pid || other.handle == window.handle)
        })
        .collect();

    if matched.len() > 1 {
        return if final_attempt {
            WindowOwnerMatch::Ambiguous
        } else {
            WindowOwnerMatch::Pending
        };
    }

    if let Some(window) = unambiguous.first() {
        // Provenance: a new window since launch, or the window of the PID the
        // activation API returned for this very launch (packaged-app reuse).
        let proven = !previous_handles.contains(&window.handle) || launched_pid == Some(window.pid);
        if proven {
            return WindowOwnerMatch::Found(window.pid);
        }
        return if final_attempt {
            // An old window of an unknown process can not be tied to this
            // launch (single-instance via exe path alone is not evidence).
            WindowOwnerMatch::Missing
        } else {
            WindowOwnerMatch::Pending
        };
    }

    // Every matched window shares its PID with other visible windows.
    if final_attempt {
        WindowOwnerMatch::Ambiguous
    } else {
        WindowOwnerMatch::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(handle: usize, pid: u32) -> WindowOwner {
        WindowOwner { handle, pid }
    }

    #[test]
    fn window_tokens_wrap_without_reusing_an_issued_token() {
        let mut tokens = WindowTokens::new(u32::MAX - 1);
        assert_eq!(tokens.next().unwrap(), u32::MAX);
        assert_eq!(tokens.next().unwrap(), 1);
        assert_eq!(tokens.next().unwrap(), 2);
        tokens.issued = u64::from(u32::MAX);
        assert!(tokens.next().is_err());
    }

    #[test]
    fn rejects_service_and_nondefault_desktops() {
        assert!(validate_interactive_desktop(0, "WinSta0", "Default").is_err());
        assert!(validate_interactive_desktop(1, "Service-0x0", "Default").is_err());
        assert!(validate_interactive_desktop(1, "WinSta0", "Winlogon").is_err());
        assert_eq!(
            validate_interactive_desktop(1, "winsta0", "default"),
            Ok(())
        );
    }

    #[test]
    fn win32_window_must_match_both_launch_pid_and_executable() {
        let target = Path::new(r"C:\Apps\browser.exe");
        let executable = Some(Path::new(r"c:\apps\BROWSER.exe"));
        assert!(win32_window_matches(42, Some(42), executable, target));
        assert!(!win32_window_matches(43, Some(42), executable, target));
        assert!(!win32_window_matches(42, None, executable, target));
        assert!(!win32_window_matches(
            42,
            Some(42),
            Some(Path::new(r"C:\other.exe")),
            target
        ));
    }

    #[test]
    fn accepts_one_new_identity_window_with_an_exclusive_pid() {
        let windows = [window(2, 20)];
        let identity = HashSet::from([2]);
        assert_eq!(
            select_window_owner_pid(&windows, &identity, &HashSet::new(), None, false),
            WindowOwnerMatch::Found(20)
        );
    }

    #[test]
    fn accepts_a_reused_packaged_process_window_only_via_the_activation_pid() {
        let windows = [window(1, 20)];
        let identity = HashSet::from([1]);
        assert_eq!(
            select_window_owner_pid(&windows, &identity, &HashSet::from([1]), None, false),
            WindowOwnerMatch::Pending
        );
        assert_eq!(
            select_window_owner_pid(&windows, &identity, &HashSet::from([1]), None, true),
            WindowOwnerMatch::Missing,
            "an old window of an unproven process must not be adopted"
        );
        assert_eq!(
            select_window_owner_pid(&windows, &identity, &HashSet::from([1]), Some(20), false),
            WindowOwnerMatch::Found(20),
            "the activation API vouches for this PID"
        );
    }

    #[test]
    fn rejects_an_owner_pid_that_also_owns_other_visible_windows() {
        let windows = [window(1, 20), window(2, 20)];
        let identity = HashSet::from([1]);
        assert_eq!(
            select_window_owner_pid(&windows, &identity, &HashSet::new(), None, false),
            WindowOwnerMatch::Pending
        );
        assert_eq!(
            select_window_owner_pid(&windows, &identity, &HashSet::new(), None, true),
            WindowOwnerMatch::Ambiguous,
            "a PID with several visible windows can not name one"
        );
    }

    #[test]
    fn rejects_multiple_identity_windows_across_pids() {
        let windows = [window(1, 20), window(2, 21)];
        let identity = HashSet::from([1, 2]);
        assert_eq!(
            select_window_owner_pid(&windows, &identity, &HashSet::new(), None, false),
            WindowOwnerMatch::Pending
        );
        assert_eq!(
            select_window_owner_pid(&windows, &identity, &HashSet::new(), None, true),
            WindowOwnerMatch::Ambiguous
        );
    }

    #[test]
    fn rejects_a_unique_pid_when_other_identity_windows_are_ambiguous() {
        let windows = [window(1, 20), window(2, 20), window(3, 21)];
        let identity = HashSet::from([1, 2, 3]);
        assert_eq!(
            select_window_owner_pid(&windows, &identity, &HashSet::new(), None, true),
            WindowOwnerMatch::Ambiguous,
        );
    }

    #[test]
    fn never_adopts_windows_without_target_identity() {
        // The selection input is identity only: the caller (win.rs) inserts a
        // window into `identity_matches` solely on executable path or AUMID
        // equality, so process-ancestry or exe-name hints have no way to
        // promote a window here.
        let windows = [window(1, 20), window(2, 30)];
        let identity = HashSet::new();
        assert_eq!(
            select_window_owner_pid(&windows, &identity, &HashSet::new(), None, true),
            WindowOwnerMatch::Missing
        );
        assert_eq!(
            select_window_owner_pid(&windows, &identity, &HashSet::new(), Some(30), true),
            WindowOwnerMatch::Missing,
            "a launched PID without a provable identity window is not enough"
        );
    }

    #[test]
    fn reports_missing_when_no_window_matches() {
        assert_eq!(
            select_window_owner_pid(&[], &HashSet::new(), &HashSet::new(), None, true),
            WindowOwnerMatch::Missing
        );
        assert_eq!(
            select_window_owner_pid(&[], &HashSet::new(), &HashSet::new(), Some(9), true),
            WindowOwnerMatch::Missing
        );
    }
}
