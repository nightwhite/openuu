//! Platform-independent credit and frame-retention logic shared by the
//! capture thread. Extracted so the no-credit -> static-frame ->
//! later-credit sequence is testable without a Windows machine: the WGC
//! pipeline only moves the values through this state machine.

/// Input-credit accounting for an asynchronous MFT: one credit is granted
/// per `METransformNeedInput` event and consumed per `ProcessInput` attempt.
/// Async MFTs reject input when no credit is available.
#[derive(Debug, Default)]
pub struct CreditGate {
    credits: u32,
}

impl CreditGate {
    /// Banks one credit (one `METransformNeedInput` event).
    pub fn grant(&mut self) {
        self.credits = self.credits.saturating_add(1);
    }

    /// Consumes one credit when available (permission for one
    /// `ProcessInput`); returns false when the encoder may not be fed yet.
    pub fn consume(&mut self) -> bool {
        if self.credits == 0 {
            return false;
        }
        self.credits -= 1;
        true
    }

    /// Gives one consumed credit back: the MFT refused the input
    /// (`MF_E_NOTACCEPTING`), so the credit was not spent.
    pub fn restore(&mut self) {
        self.credits = self.credits.saturating_add(1);
    }

    pub fn available(&self) -> u32 {
        self.credits
    }
}

/// Retains the newest frame while the encoder has no input credit. A frame
/// arriving before the first credit grant must not be discarded: for an
/// otherwise static window it would be the only content ever captured and
/// the stream would stay black even after credits arrive. Newer frames
/// always replace an older retained one; once the retained frame is
/// submitted the slot is empty again.
#[derive(Debug)]
pub struct RetainedFrame<T> {
    slot: Option<T>,
}

// Manual implementation: the derive would impose `T: Default`, but the slot
// starts empty regardless of the payload type.
impl<T> Default for RetainedFrame<T> {
    fn default() -> Self {
        Self { slot: None }
    }
}

impl<T> RetainedFrame<T> {
    /// Keeps `frame` because submission had no credit; replaces any older
    /// retained frame since newer content is always preferred.
    pub fn hold(&mut self, frame: T) {
        self.slot = Some(frame);
    }

    /// Takes the retained frame out for a submission retry, if any.
    pub fn take(&mut self) -> Option<T> {
        self.slot.take()
    }

    /// Drops any retained frame without submitting it. Mandatory after a
    /// newer frame was accepted by the encoder: an older retained frame
    /// submitted afterwards would replay stale content (picture regression).
    pub fn clear(&mut self) {
        self.slot = None;
    }

    pub fn is_held(&self) -> bool {
        self.slot.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_credit_static_frame_then_later_credit_is_submitted() {
        let mut gate = CreditGate::default();
        let mut retained = RetainedFrame::default();

        // The initial WGC frame arrives before the first METransformNeedInput.
        assert!(!gate.consume());
        retained.hold("static-frame-1");
        assert!(retained.is_held());

        // A newer frame replaces the retained one while credit is absent;
        // dropping it here would lose the static window's only content.
        assert!(!gate.consume());
        retained.hold("static-frame-2");

        // The credit grant arrives; after banking it the retained frame is
        // retried and consumed exactly once, spending exactly one credit.
        gate.grant();
        assert!(gate.consume());
        assert_eq!(retained.take(), Some("static-frame-2"));
        assert!(retained.take().is_none());
        assert!(!gate.consume());
    }

    #[test]
    fn newer_successful_submission_discards_older_retained_frame() {
        let mut gate = CreditGate::default();
        let mut retained = RetainedFrame::default();

        // Frame A is retained because the encoder had no credit.
        assert!(!gate.consume());
        retained.hold("frame-A");

        // The retry consumes a credit but the MFT refuses input
        // (MF_E_NOTACCEPTING): A goes back into the slot.
        gate.grant();
        assert!(gate.consume());
        assert_eq!(retained.take(), Some("frame-A"));
        gate.restore();
        retained.hold("frame-A");

        // The newer frame B is then accepted. Submitting the older A after B
        // would replay stale content, so B's acceptance must discard A.
        assert!(gate.consume());
        retained.clear();
        assert!(retained.take().is_none());
        assert!(!retained.is_held());
    }

    #[test]
    fn credits_count_grants_consumes_and_restores() {
        let mut gate = CreditGate::default();
        gate.grant();
        gate.grant();
        assert_eq!(gate.available(), 2);
        assert!(gate.consume());
        assert!(gate.consume());
        assert!(!gate.consume());
        // The MFT refused the input after the credit was consumed.
        gate.restore();
        assert!(gate.consume());
        assert_eq!(gate.available(), 0);
    }
}
