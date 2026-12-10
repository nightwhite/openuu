//! Platform-independent lifecycle rules of the capture loop. They are kept
//! out of the Windows-only code so the rules can be tested without a Windows
//! machine: a rebuild loop that ignored a stop request would keep
//! `CaptureSession::drop` waiting for a thread that never returns.

use crate::CaptureError;

/// Reason to end the session right now, if any.
///
/// * a stop request always wins: a pending rebuild is abandoned,
/// * a window that no longer exists ends the session,
/// * otherwise the session continues.
pub fn end_reason(stop_requested: bool, window_alive: bool) -> Option<CaptureError> {
    if stop_requested {
        Some(CaptureError::Stopped)
    } else if !window_alive {
        Some(CaptureError::WindowClosed)
    } else {
        None
    }
}

/// Whether a generation that ended with `outcome` should be rebuilt for the
/// window's current size. Only a resize (which also covers a window that has
/// no size yet) is rebuildable; every other failure ends the session.
pub fn should_rebuild(outcome: &Result<(), CaptureError>) -> bool {
    matches!(outcome, Err(CaptureError::WindowResized { .. }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_requested_ends_the_session_even_after_a_resize() {
        // The window was resized, but the caller asked to stop: the rebuild
        // must not happen, otherwise drop() would wait forever.
        let outcome = Err(CaptureError::WindowResized {
            width: 0,
            height: 0,
        });
        assert!(should_rebuild(&outcome));
        assert_eq!(end_reason(true, true), Some(CaptureError::Stopped));
    }

    #[test]
    fn a_destroyed_window_ends_the_session() {
        assert_eq!(end_reason(false, false), Some(CaptureError::WindowClosed));
        assert_eq!(end_reason(false, true), None);
    }

    #[test]
    fn only_a_resize_triggers_a_rebuild() {
        assert!(should_rebuild(&Err(CaptureError::WindowResized {
            width: 800,
            height: 600,
        })));
        assert!(!should_rebuild(&Err(CaptureError::WindowClosed)));
        assert!(!should_rebuild(&Err(CaptureError::Stopped)));
        assert!(!should_rebuild(&Err(CaptureError::InvalidWindow)));
        assert!(!should_rebuild(&Ok(())));
    }
}
