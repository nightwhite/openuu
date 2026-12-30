//! The pace bulk data goes out at: at most [`BULK_BURST`] bytes in each [`BULK_PACE`].

use std::time::Duration;

use tokio::time::Instant;

/// Bulk goes out at most this much in each [`BULK_PACE`], the rest when the next begins: a window
/// sent at once overruns the receiver's socket buffer (Linux's default holds 93 full packets) and
/// holds up what is pictured. 14 packets. Tokio's millisecond timer wakes about every 1.6 ms, so
/// bulk on a fast link goes at about 10 MB/s.
pub(crate) const BULK_BURST: usize = 16 * 1024;
const BULK_PACE: Duration = Duration::from_millis(1);

/// Bulk sent in the window that began at `since`, and whether the last gathering held any back.
pub(crate) struct BulkPace {
    sent: usize,
    since: Instant,
    held: bool,
}

impl BulkPace {
    pub(crate) fn new() -> Self {
        Self {
            sent: 0,
            since: Instant::now(),
            held: false,
        }
    }

    /// Starts a gathering: a fresh window once the last has run out, nothing held back yet.
    pub(crate) fn begin_gather(&mut self) {
        if self.since.elapsed() >= BULK_PACE {
            self.since = Instant::now();
            self.sent = 0;
        }
        self.held = false;
    }

    /// Whether `len` more bytes of bulk may go out now, counting them when they may. `exempt` is
    /// for the oldest chunk resent after a timeout: the peer's window only opens by it.
    pub(crate) fn admit(&mut self, len: usize, exempt: bool) -> bool {
        if self.sent >= BULK_BURST && !exempt {
            self.held = true;
            return false;
        }
        self.sent += len;
        true
    }

    /// Whether the last gathering held bulk back for the next window.
    pub(crate) fn held(&self) -> bool {
        self.held
    }

    /// How long until bulk held back by the last gathering may go, if any.
    pub(crate) fn resume_in(&self) -> Option<Duration> {
        self.held
            .then(|| BULK_PACE.saturating_sub(self.since.elapsed()))
    }
}
