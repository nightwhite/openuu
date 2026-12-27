//! Codec-agnostic keyframe synchronization gate + keyframe-request logic.
//!
//! After any frame loss, a predictive decoder's reference chain is broken:
//! feeding it further inter frames decodes into spreading artifacts
//! (花屏扩散) that only the next keyframe can clean up — and on some decoders
//! (VideoToolbox) corrupt output can persist or crash the decode pipeline.
//! So once anything is lost, the gate CLOSES and stays closed until a
//! keyframe arrives; everything non-key is discarded in the meantime.
//!
//! While closed, the gate asks upstream for a fresh keyframe (RTCP PLI in
//! practice) — rate-limited, since PLI itself travels over lossy UDP and the
//! first one may never arrive. The host consumes RTCP PLI on its video sender
//! and forwards the keyframe request to the capture encoder to emit an IDR.
//!
//! The gate is codec-agnostic: callers supply `is_keyframe` per frame, so
//! H.265/AV1 depayloaders plug in the same way later. Open-with-keyframe is
//! the conservative choice: openuu's H.264 encoder emits plain IDR keyframes
//! (no open-GOP recovery points), so IDR-only reopening is exactly correct
//! for the current pipeline.

use std::time::{Duration, Instant};

/// Minimum interval between keyframe requests while unsynchronized.
/// PLI is fire-and-forget UDP feedback; repeat it, but not faster than
/// roughly one per few frames to avoid feedback storms.
pub const DEFAULT_PLI_INTERVAL: Duration = Duration::from_millis(500);

pub struct KeyframeGate {
    synced: bool,
    pli_interval: Duration,
    last_request: Option<Instant>,
    /// Asking for another keyframe while one is being assembled only queues a second behind it.
    keyframe_arriving: bool,
}

/// What the caller should do after feeding one verdict through the gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateAction {
    /// Frame may go to the decoder.
    Decode,
    /// Frame must be discarded (unsynced non-keyframe).
    Discard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GateDecision {
    pub action: GateAction,
    /// True when the caller should send a keyframe request (PLI) upstream
    /// right now. Rate-limited internally; the caller just honors the flag.
    pub request_keyframe: bool,
}

impl Default for KeyframeGate {
    fn default() -> Self {
        Self::new(DEFAULT_PLI_INTERVAL)
    }
}

impl KeyframeGate {
    pub fn new(pli_interval: Duration) -> Self {
        Self {
            // A decoder starts unsynced: nothing may be decoded until the
            // first keyframe establishes the reference chain.
            synced: false,
            pli_interval,
            last_request: None,
            keyframe_arriving: false,
        }
    }

    pub fn set_interval(&mut self, pli_interval: Duration) {
        self.pli_interval = pli_interval;
    }

    pub fn set_keyframe_arriving(&mut self, arriving: bool) {
        self.keyframe_arriving = arriving;
    }

    pub fn is_keyframe_arriving(&self) -> bool {
        self.keyframe_arriving
    }

    pub fn is_synced(&self) -> bool {
        self.synced
    }

    /// Feed a completed frame. `is_keyframe` must be true iff the frame is a
    /// self-contained decoder entry point (H.264: contains an IDR slice).
    pub fn on_frame(&mut self, is_keyframe: bool, now: Instant) -> GateDecision {
        if is_keyframe {
            self.synced = true;
        }
        if self.synced {
            return GateDecision {
                action: GateAction::Decode,
                request_keyframe: false,
            };
        }
        GateDecision {
            action: GateAction::Discard,
            request_keyframe: self.rate_limited_request(now),
        }
    }

    /// Feed a frame-drop event: any loss breaks the reference chain.
    /// Idempotent — repeated drops while unsynced just re-arm the PLI timer.
    pub fn on_loss(&mut self, now: Instant) -> GateDecision {
        self.synced = false;
        GateDecision {
            action: GateAction::Discard,
            request_keyframe: self.rate_limited_request(now),
        }
    }

    /// Request another keyframe after loss even if the sender is now silent.
    pub fn poll(&mut self, now: Instant) -> bool {
        !self.synced && self.rate_limited_request(now)
    }

    /// Share the same rate limit with a request triggered by long silence.
    pub fn request(&mut self, now: Instant) -> bool {
        self.rate_limited_request(now)
    }

    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        if self.synced || self.keyframe_arriving {
            None
        } else {
            match self.last_request {
                None => Some(now),
                // A misconfigured huge interval means no retries, not a spin
                // on immediate deadlines that the rate limiter suppresses.
                Some(t) => t.checked_add(self.pli_interval),
            }
        }
    }

    /// True at most once per `pli_interval`, and never while a keyframe is arriving.
    fn rate_limited_request(&mut self, now: Instant) -> bool {
        if self.keyframe_arriving {
            return false;
        }
        match self.last_request {
            Some(t) if now.duration_since(t) < self.pli_interval => false,
            _ => {
                self.last_request = Some(now);
                true
            }
        }
    }
}
