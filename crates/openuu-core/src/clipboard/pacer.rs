//! How fast a transfer may go without making the picture or the input wait: as fast as the link
//! carries it with a short queue (the idea of LEDBAT, RFC 6817).

use std::collections::VecDeque;
use std::time::Duration;

/// Queue delay the transfer may add, well under what makes the video rate control back off.
const TARGET: Duration = Duration::from_millis(25);
const SMALLEST_CHUNK: usize = 1200;
const LARGEST_CHUNK: usize = 16 * 1024;
/// Two small chunks on the way at least.
const SMALLEST_WINDOW: f64 = 2.0 * SMALLEST_CHUNK as f64;
/// At most this much on the way where the transfer shares the send queue of the connection with
/// input, as on a channel an older controller opened: well within its 128 KiB, so that input
/// never waits for room there.
pub(super) const SHARED_QUEUE_WINDOW: usize = 96 * 1024;
/// At most this much where the transfer queues apart from input, which goes first: 5 MB/s at a
/// round trip of 100 ms. What is on the way when a link slows down cannot be called back and holds
/// up the picture until it is through, so no more than long ways need.
pub(super) const OWN_QUEUE_WINDOW: usize = 512 * 1024;
/// The queue is judged by the quickest of this many answers: one late one says nothing about it.
const RECENT: usize = 4;
/// At the smallest window this long with the queue still there, the queue is not the transfer's:
/// the way itself has grown longer, as when the connection moves to a relay.
const REBASE_AFTER: Duration = Duration::from_secs(5);

pub(super) struct Pacer {
    window: f64,
    most: f64,
    /// The shortest round trip seen: what the way takes with nothing queued on it.
    shortest: Duration,
    /// Since when the window has been at its smallest and still too large for the queue.
    pinned: Option<Duration>,
    /// Doubles every round trip until the queue first shows.
    starting: bool,
    /// Not shrunk again before what left at the smaller size has been answered.
    settled_at: Duration,
    /// How long the last [`RECENT`] answers took.
    recent: [Duration; RECENT],
    answers: usize,
    /// The answers of the last round trip that may yet be its quickest: when each came and how
    /// long it took, every one quicker than those after it.
    round: VecDeque<(Duration, Duration)>,
    /// Bytes answered in all, and at each answer since the newest one a round trip old.
    total: u64,
    answered: VecDeque<(Duration, u64)>,
}

impl Pacer {
    /// `most` bytes may be on their way unanswered, whatever the link.
    pub fn new(most: usize) -> Self {
        Self {
            window: SMALLEST_WINDOW,
            most: most as f64,
            shortest: Duration::MAX,
            pinned: None,
            starting: true,
            settled_at: Duration::ZERO,
            recent: [Duration::MAX; RECENT],
            answers: 0,
            round: VecDeque::new(),
            total: 0,
            answered: VecDeque::new(),
        }
    }

    /// Bytes that may be on their way unanswered.
    pub fn window(&self) -> u64 {
        self.window as u64
    }

    /// Small on a slow link, where a large chunk is itself a long wait for what follows it.
    pub fn chunk(&self) -> usize {
        (self.window as usize / 8).clamp(SMALLEST_CHUNK, LARGEST_CHUNK)
    }

    /// Bytes a second the link has carried over the last round trip, once there has been one.
    fn carried(&mut self, bytes: u64, now: Duration) -> Option<f64> {
        self.total += bytes;
        self.answered.push_back((now, self.total));
        while self
            .answered
            .get(1)
            .is_some_and(|&(at, _)| now.saturating_sub(at) >= self.shortest)
        {
            self.answered.pop_front();
        }
        let &(at, total) = self.answered.front()?;
        let span = now.saturating_sub(at);
        (span >= self.shortest && !span.is_zero())
            .then(|| (self.total - total) as f64 / span.as_secs_f64())
    }

    /// `bytes` were answered, `rtt` after the last of them left, at `now`.
    pub fn acked(&mut self, bytes: u64, rtt: Duration, now: Duration) {
        self.shortest = self.shortest.min(rtt);
        self.recent[self.answers % RECENT] = rtt;
        self.answers += 1;
        while self.round.back().is_some_and(|&(_, took)| took >= rtt) {
            self.round.pop_back();
        }
        self.round.push_back((now, rtt));
        while self
            .round
            .front()
            .is_some_and(|&(at, _)| now.saturating_sub(at) > self.shortest)
        {
            self.round.pop_front();
        }
        // Past what a shared queue would take, the link has shown to be a fast one, where late
        // answers are more often the transport's or a busy machine's than a queue's: the queue is
        // judged by the quickest of a round trip, and a queue short of the target does not end the
        // fast growth. Below it, on a slow link, the first sign of a queue does.
        let fast = self.window > SHARED_QUEUE_WINDOW as f64;
        let mut quickest = self.recent.into_iter().min().unwrap_or(rtt);
        if let Some(&(_, took)) = self.round.front()
            && fast
        {
            quickest = quickest.min(took);
        }
        let queue = quickest.saturating_sub(self.shortest);
        let (before, carried) = (self.window, self.carried(bytes, now));
        if queue > TARGET {
            self.starting = false;
            if now >= self.settled_at {
                let over = (queue - TARGET).as_secs_f64() / TARGET.as_secs_f64();
                self.window *= 1.0 - 0.5 * over.min(1.0);
                self.settled_at = now + rtt;
            }
        } else if (self.starting || fast) && queue < TARGET / 2 {
            self.window += bytes as f64;
        } else {
            self.starting = false;
            let room = 1.0 - queue.as_secs_f64() / TARGET.as_secs_f64();
            self.window += room * bytes as f64 * self.chunk() as f64 / self.window;
        }
        // Beyond what a shared queue would take, growth stops at what the link has shown to carry
        // in a round trip and the queue's target: the answer that would show a queue comes a
        // round trip or two late, by which time a doubled window has filled the way.
        if let Some(rate) = carried {
            let shown = rate * (self.shortest + TARGET).as_secs_f64();
            let shared = SHARED_QUEUE_WINDOW as f64;
            self.window = self.window.min(shown.max(before).max(shared));
        }
        self.window = self.window.clamp(SMALLEST_WINDOW, self.most);
        if queue > TARGET && self.window <= SMALLEST_WINDOW {
            if now.saturating_sub(*self.pinned.get_or_insert(now)) >= REBASE_AFTER {
                self.shortest = quickest;
                self.starting = true;
                self.pinned = None;
            }
        } else {
            self.pinned = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct Ran {
        /// The transfer's share of the rate, over the last 20 of 30 seconds.
        share: f64,
        /// How long the picture waited in the queue then, on average.
        waited: Duration,
        /// The longest it waited at any time.
        worst: Duration,
    }

    /// A bottleneck of `rate` bytes a second with `way` of round trip around it, which `video`
    /// bytes a second of picture share with a transfer that may keep `most` on its way.
    fn run(rate: f64, way: u64, video: f64, transfer: Option<usize>) -> Ran {
        run_at(|_| rate, way, video, transfer)
    }

    /// [`run`] with a rate that changes: `rate_at` a millisecond.
    fn run_at(rate_at: impl Fn(u64) -> f64, way: u64, video: f64, transfer: Option<usize>) -> Ran {
        struct Packet {
            left: f64,
            size: usize,
            bulk: bool,
            sent: u64,
        }
        let mut pacer = Pacer::new(transfer.unwrap_or(SHARED_QUEUE_WINDOW));
        let mut queue: VecDeque<Packet> = VecDeque::new();
        let mut arriving: VecDeque<(u64, usize, u64)> = VecDeque::new();
        let (mut in_flight, mut delivered, mut waited, mut frames) = (0u64, 0u64, 0f64, 0u32);
        let mut worst = 0f64;
        for ms in 0..30_000u64 {
            let rate = rate_at(ms);
            if video > 0.0 && ms % 33 == 0 {
                let size = (video * 0.033) as usize;
                queue.push_back(Packet {
                    left: size as f64,
                    size,
                    bulk: false,
                    sent: ms,
                });
            }
            while transfer.is_some() && in_flight + pacer.chunk() as u64 <= pacer.window() {
                let size = pacer.chunk();
                in_flight += size as u64;
                queue.push_back(Packet {
                    left: size as f64,
                    size,
                    bulk: true,
                    sent: ms,
                });
            }
            let mut budget = rate / 1000.0;
            while budget > 0.0 && !queue.is_empty() {
                let head = queue.front_mut().unwrap();
                let step = head.left.min(budget);
                head.left -= step;
                budget -= step;
                if head.left > 0.0 {
                    break;
                }
                let packet = queue.pop_front().unwrap();
                if packet.bulk {
                    arriving.push_back((ms + way, packet.size, packet.sent));
                } else {
                    let queued = (ms - packet.sent) as f64 - packet.size as f64 / rate * 1000.0;
                    worst = worst.max(queued);
                    if ms >= 10_000 {
                        waited += queued;
                        frames += 1;
                    }
                }
            }
            while arriving.front().is_some_and(|a| a.0 <= ms) {
                let (_, size, sent) = arriving.pop_front().unwrap();
                in_flight -= size as u64;
                pacer.acked(
                    size as u64,
                    Duration::from_millis(ms - sent),
                    Duration::from_millis(ms),
                );
                if ms >= 10_000 {
                    delivered += size as u64;
                }
            }
        }
        let millis = |ms: f64| Duration::from_secs_f64(ms.max(0.0) / 1000.0);
        Ran {
            share: delivered as f64 / 20.0 / rate_at(29_999),
            waited: millis(waited / f64::from(frames.max(1))),
            worst: millis(worst),
        }
    }

    #[test]
    fn a_transfer_uses_a_free_link_and_keeps_its_queue_short() {
        for rate in [125_000.0, 1_250_000.0] {
            let ran = run(rate, 60, 0.0, Some(SHARED_QUEUE_WINDOW));
            assert!(ran.share > 0.6, "{rate}: {}", ran.share);
        }
        // A fast link is left partly free: what is queued for it shares a buffer with the input.
        let share = run(12_500_000.0, 60, 0.0, Some(SHARED_QUEUE_WINDOW)).share;
        assert!(
            share * 12_500_000.0 > 0.8 * SHARED_QUEUE_WINDOW as f64 / 0.060,
            "{share}"
        );
        const { assert!(SHARED_QUEUE_WINDOW <= 96 * 1024) };
    }

    #[test]
    fn on_a_queue_of_its_own_a_transfer_goes_four_times_as_fast_over_a_long_way() {
        let shared = run(12_500_000.0, 100, 0.0, Some(SHARED_QUEUE_WINDOW)).share;
        let own = run(12_500_000.0, 100, 0.0, Some(OWN_QUEUE_WINDOW)).share;
        assert!(own >= 4.0 * shared, "{shared} {own}");
        // The receiving side takes at most 1 MiB, for all channels together.
        const { assert!(OWN_QUEUE_WINDOW < 1024 * 1024) };
    }

    #[test]
    fn on_a_slow_link_the_picture_waits_no_longer_than_it_did() {
        // The bounds are what the 96 KiB pacer before this one reached here. The longer a
        // transfer takes to see that the link is full, the longer the picture waits.
        for mbit in [2.0, 4.0, 6.0, 10.0] {
            let rate = mbit * 125_000.0;
            for (video, most) in [(0.4, 40), (0.7, 30)] {
                for window in [SHARED_QUEUE_WINDOW, OWN_QUEUE_WINDOW] {
                    let worst = run(rate, 100, rate * video, Some(window)).worst;
                    assert!(
                        worst <= Duration::from_millis(most),
                        "{mbit} Mbit/s, video {video}, window {window}: {worst:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_link_that_slows_down_holds_the_picture_up_no_longer_than_the_window_takes() {
        // From 100 to 20 Mbit/s ten seconds into a transfer.
        let rate = |ms: u64| {
            if ms < 10_000 {
                12_500_000.0
            } else {
                2_500_000.0
            }
        };
        let worst = run_at(rate, 100, 750_000.0, Some(OWN_QUEUE_WINDOW)).worst;
        assert!(worst < Duration::from_millis(200), "{worst:?}");
    }

    #[test]
    fn one_late_answer_does_not_slow_a_transfer_down() {
        let mut pacer = Pacer::new(SHARED_QUEUE_WINDOW);
        let ms = Duration::from_millis;
        for i in 0..200 {
            pacer.acked(1200, ms(40), ms(i * 10));
        }
        let window = pacer.window();
        // A disk or a radio that stalls once says nothing about the queue.
        pacer.acked(1200, ms(400), ms(2000));
        assert!(pacer.window() >= window, "{window} -> {}", pacer.window());
    }

    #[test]
    fn past_the_shared_window_late_answers_do_not_set_a_transfer_back() {
        // The transport's own window grows a round trip behind this one, and what it has no room
        // for yet, which is what left last, waits for it. A radio that sends again, or a busy
        // machine, holds up a round of answers a little.
        let mut pacer = Pacer::new(OWN_QUEUE_WINDOW);
        let ms = Duration::from_millis;
        for round in 0..40u64 {
            let chunk = pacer.chunk() as u64;
            let count = pacer.window() / chunk;
            for i in 0..count {
                let late = if pacer.window() <= SHARED_QUEUE_WINDOW as u64 {
                    0
                } else if i >= count * 3 / 4 {
                    100
                } else if round % 5 == 0 {
                    15
                } else {
                    0
                };
                let now = ms(round * 100) + Duration::from_micros(i * 10);
                pacer.acked(chunk, ms(100 + late), now);
            }
        }
        assert_eq!(pacer.window(), OWN_QUEUE_WINDOW as u64);
    }

    #[test]
    fn a_way_that_grows_longer_does_not_hold_a_transfer_back_for_good() {
        let mut pacer = Pacer::new(SHARED_QUEUE_WINDOW);
        let ms = Duration::from_millis;
        for i in 0..200 {
            pacer.acked(1200, ms(5), ms(i * 5));
        }
        // The connection moves to a relay: every answer takes longer from now on.
        for i in 0..2000 {
            pacer.acked(1200, ms(60), ms(1000 + i * 10));
        }
        assert!(
            pacer.window() > SHARED_QUEUE_WINDOW as u64 / 2,
            "{}",
            pacer.window()
        );
    }

    #[test]
    fn a_transfer_leaves_the_picture_its_bandwidth_without_making_it_wait() {
        for most in [SHARED_QUEUE_WINDOW, OWN_QUEUE_WINDOW] {
            for rate in [125_000.0, 1_250_000.0] {
                let video = rate * 0.6;
                let alone = run(rate, 60, video, None).waited;
                let beside = run(rate, 60, video, Some(most));
                assert!(
                    beside.waited < alone + Duration::from_millis(40),
                    "{rate}: {alone:?} {:?}",
                    beside.waited
                );
                assert!(
                    beside.share > 0.05 && beside.share < 0.45,
                    "{rate}: {}",
                    beside.share
                );
            }
        }
    }
}
