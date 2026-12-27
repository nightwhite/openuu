//! Which lost packets to ask the sender for again, and when. The list of what is missing comes
//! from the jitter buffer, so what it has given up on is not asked for. How long an answer takes
//! also times the path: webrtc-rs reports a round trip of zero.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

/// Requests are remembered this long, so that an answer that comes too late still times the path.
const REMEMBER: Duration = Duration::from_secs(5);
/// The most one request names; the rest follows as these arrive.
const AT_ONCE: usize = 256;
/// Retry pace before the path was timed, and its floor afterwards.
const UNTIMED_RETRY: Duration = Duration::from_millis(100);
const MIN_RETRY: Duration = Duration::from_millis(40);
/// Quicker answers are packets that were merely out of order.
const MIN_ROUND_TRIP: Duration = Duration::from_millis(20);
const MAX_ROUND_TRIP: Duration = Duration::from_secs(1);
const SAMPLES: usize = 5;

#[derive(Default)]
pub(crate) struct Nacks {
    /// Sequence number to when it was asked for first and last.
    asked: HashMap<u16, (Instant, Instant)>,
    /// How long the last answers took.
    samples: VecDeque<Duration>,
}

impl Nacks {
    /// The lower median of the last answers, so that one that needed a second request does not
    /// stretch it.
    pub(crate) fn round_trip(&self) -> Option<Duration> {
        let mut samples: Vec<_> = self.samples.iter().copied().collect();
        samples.sort_unstable();
        samples.get(samples.len().saturating_sub(1) / 2).copied()
    }

    fn retry(&self) -> Duration {
        self.round_trip()
            .map_or(UNTIMED_RETRY, |rtt| (rtt + rtt / 4).max(MIN_RETRY))
    }

    /// Those of `missing` to ask for now: a new gap at once, then about once per round trip.
    pub(crate) fn due(&mut self, missing: impl Iterator<Item = u16>, now: Instant) -> Vec<u16> {
        let retry = self.retry();
        self.asked
            .retain(|_, (first, _)| now.duration_since(*first) < REMEMBER);
        let mut due: Vec<u16> = missing.take(AT_ONCE).collect();
        due.retain(|&seq| match self.asked.entry(seq) {
            Entry::Vacant(slot) => {
                slot.insert((now, now));
                true
            }
            Entry::Occupied(mut slot) => {
                let again = now.duration_since(slot.get().1) >= retry;
                if again {
                    slot.get_mut().1 = now;
                }
                again
            }
        });
        due
    }

    /// When the next of `missing` is to be asked for again.
    pub(crate) fn next_deadline(&self, missing: impl Iterator<Item = u16>) -> Option<Instant> {
        let (_, last) = missing
            .take(AT_ONCE)
            .filter_map(|seq| self.asked.get(&seq))
            .min_by_key(|(_, last)| *last)?;
        last.checked_add(self.retry())
    }

    /// `seq` arrived. Returns whether it had been asked for, which times the path.
    pub(crate) fn answered(&mut self, seq: u16, now: Instant) -> bool {
        let Some((first, _)) = self.asked.remove(&seq) else {
            return false;
        };
        let sample = now.duration_since(first);
        // Much later than that it is the number's next use, not an answer.
        if !(MIN_ROUND_TRIP..REMEMBER).contains(&sample) {
            return false;
        }
        if self.samples.len() == SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(sample.min(MAX_ROUND_TRIP));
        true
    }
}
