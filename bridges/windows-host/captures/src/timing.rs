//! Monotonic frame timestamping and frame-rate gating.
//!
//! Windows Graphics Capture reports `SystemRelativeTime` as a 100-nanosecond
//! tick count that is monotonic (QPC based) but anchored at system start. The
//! bridge contract needs monotonically increasing microsecond timestamps, so
//! [`FrameClock`] anchors the first frame at zero and keeps later frames
//! non-decreasing even if the capture pipeline delivers a stale tick.

/// Converts a capture-relative tick (100 ns units) into microseconds.
pub const TICKS_100NS_PER_US: i64 = 10;

/// Anchors the first capture tick at zero and produces monotonic timestamps.
#[derive(Debug, Default)]
pub struct FrameClock {
    first_tick: Option<i64>,
    last_us: i64,
}

impl FrameClock {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the monotonic microsecond timestamp for a capture tick.
    pub fn timestamp_us(&mut self, tick_100ns: i64) -> i64 {
        let first = *self.first_tick.get_or_insert(tick_100ns);
        let delta_us = tick_100ns.saturating_sub(first) / TICKS_100NS_PER_US;
        self.last_us = self.last_us.max(delta_us);
        self.last_us
    }
}

/// Drops frames that arrive faster than the configured interval.
///
/// Windows Graphics Capture delivers at the composition rate; feeding every
/// frame into a hardware encoder is wasted work when the session asks for a
/// lower frame rate. The first frame always passes.
#[derive(Debug)]
pub struct FrameGate {
    min_interval_us: i64,
    last_accepted_us: Option<i64>,
}

impl FrameGate {
    /// `min_interval_us <= 0` disables gating.
    pub fn new(min_interval_us: i64) -> Self {
        Self {
            min_interval_us: min_interval_us.max(0),
            last_accepted_us: None,
        }
    }

    pub fn allow(&mut self, ts_us: i64) -> bool {
        match self.last_accepted_us {
            None => {
                self.last_accepted_us = Some(ts_us);
                true
            }
            Some(last) => {
                let elapsed = ts_us.saturating_sub(last);
                if elapsed >= self.min_interval_us {
                    self.last_accepted_us = Some(ts_us);
                    true
                } else {
                    false
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_frame_is_zero_and_later_frames_convert_from_100ns_ticks() {
        let mut clock = FrameClock::new();
        assert_eq!(clock.timestamp_us(1_000_000), 0);
        // 10 ticks later = exactly 1 microsecond.
        assert_eq!(clock.timestamp_us(1_000_010), 1);
        assert_eq!(clock.timestamp_us(1_001_000), 100);
    }

    #[test]
    fn timestamps_stay_monotonic_when_ticks_regression() {
        let mut clock = FrameClock::new();
        clock.timestamp_us(5_000);
        assert_eq!(clock.timestamp_us(4_000), 0);
        assert_eq!(clock.timestamp_us(6_000), 100);
    }

    #[test]
    fn negative_ticks_never_panic() {
        let mut clock = FrameClock::new();
        assert_eq!(clock.timestamp_us(-5), 0);
        assert_eq!(clock.timestamp_us(15), 2);
    }

    #[test]
    fn frame_gate_passes_the_first_frame_then_respects_the_interval() {
        let mut gate = FrameGate::new(16_000);
        assert!(gate.allow(0));
        assert!(!gate.allow(15_999));
        assert!(gate.allow(16_000));
        assert!(gate.allow(100_000));
    }

    #[test]
    fn frame_gate_zero_interval_passes_everything() {
        let mut gate = FrameGate::new(0);
        assert!(gate.allow(0));
        assert!(gate.allow(0));
        assert!(gate.allow(1));
    }
}
