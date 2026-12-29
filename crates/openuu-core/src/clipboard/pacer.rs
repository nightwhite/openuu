//! How fast a transfer may go without making the picture or the input wait: as fast as the link
//! carries it with a short queue (the idea of LEDBAT, RFC 6817).

use std::time::Duration;

/// Queue delay the transfer may add, well under what makes the video rate control back off.
const TARGET: Duration = Duration::from_millis(25);
const SMALLEST_CHUNK: usize = 1200;
const LARGEST_CHUNK: usize = 16 * 1024;
/// Two small chunks on the way at least. At most, well within the 128 KiB queue that the sending
/// side of every channel of the connection shares: input must never wait for room in it.
const SMALLEST_WINDOW: f64 = 2.0 * SMALLEST_CHUNK as f64;
pub(super) const LARGEST_WINDOW: usize = 96 * 1024;
/// The queue is judged by the quickest of this many answers: one late one says nothing about it.
const RECENT: usize = 4;
/// At the smallest window this long with the queue still there, the queue is not the transfer's:
/// the way itself has grown longer, as when the connection moves to a relay.
const REBASE_AFTER: Duration = Duration::from_secs(5);

pub(super) struct Pacer {
    window: f64,
    /// The shortest round trip seen: what the way takes with nothing queued on it.
    shortest: Duration,
    /// Since when the window has been at its smallest and still too large for the queue.
    pinned: Option<Duration>,
    /// Doubles every round trip until the queue first shows.
    starting: bool,
    /// Not shrunk again before what left at the smaller size has been answered.
    settled_at: Duration,
    recent: [Duration; RECENT],
    answers: usize,
}

impl Pacer {
    pub fn new() -> Self {
        Self {
            window: SMALLEST_WINDOW,
            shortest: Duration::MAX,
            pinned: None,
            starting: true,
            settled_at: Duration::ZERO,
            recent: [Duration::MAX; RECENT],
            answers: 0,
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

    /// `bytes` were answered, `rtt` after the last of them left, at `now`.
    pub fn acked(&mut self, bytes: u64, rtt: Duration, now: Duration) {
        self.shortest = self.shortest.min(rtt);
        self.recent[self.answers % RECENT] = rtt;
        self.answers += 1;
        let quickest = self.recent.into_iter().min().unwrap_or(rtt);
        let queue = quickest.saturating_sub(self.shortest);
        if queue > TARGET {
            self.starting = false;
            if now >= self.settled_at {
                let over = (queue - TARGET).as_secs_f64() / TARGET.as_secs_f64();
                self.window *= 1.0 - 0.5 * over.min(1.0);
                self.settled_at = now + rtt;
            }
        } else if self.starting && queue < TARGET / 2 {
            self.window += bytes as f64;
        } else {
            self.starting = false;
            let room = 1.0 - queue.as_secs_f64() / TARGET.as_secs_f64();
            self.window += room * bytes as f64 * self.chunk() as f64 / self.window;
        }
        self.window = self.window.clamp(SMALLEST_WINDOW, LARGEST_WINDOW as f64);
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

    /// A bottleneck of `rate` bytes a second with 30 ms of way each side of it, which `video`
    /// bytes a second of picture share with a transfer. Returns the transfer's share of the rate
    /// and how long the picture waited in the queue, on average, over the last 20 of 30 seconds.
    fn run(rate: f64, video: f64, transfer: bool) -> (f64, Duration) {
        struct Packet {
            left: f64,
            size: usize,
            bulk: bool,
            sent: u64,
        }
        let mut pacer = Pacer::new();
        let mut queue: VecDeque<Packet> = VecDeque::new();
        let mut arriving: VecDeque<(u64, usize, u64)> = VecDeque::new();
        let (mut in_flight, mut delivered, mut waited, mut frames) = (0u64, 0u64, 0f64, 0u32);
        for ms in 0..30_000u64 {
            if video > 0.0 && ms % 33 == 0 {
                let size = (video * 0.033) as usize;
                queue.push_back(Packet {
                    left: size as f64,
                    size,
                    bulk: false,
                    sent: ms,
                });
            }
            while transfer && in_flight + pacer.chunk() as u64 <= pacer.window() {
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
                    arriving.push_back((ms + 60, packet.size, packet.sent));
                } else if ms >= 10_000 {
                    waited += (ms - packet.sent) as f64 - packet.size as f64 / rate * 1000.0;
                    frames += 1;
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
        (
            delivered as f64 / 20.0 / rate,
            Duration::from_secs_f64(waited.max(0.0) / f64::from(frames.max(1)) / 1000.0),
        )
    }

    #[test]
    fn a_transfer_uses_a_free_link_and_keeps_its_queue_short() {
        for rate in [125_000.0, 1_250_000.0] {
            let (share, _) = run(rate, 0.0, true);
            assert!(share > 0.6, "{rate}: {share}");
        }
        // A fast link is left partly free: what is queued for it shares a buffer with the input.
        let (share, _) = run(12_500_000.0, 0.0, true);
        assert!(
            share * 12_500_000.0 > 0.8 * LARGEST_WINDOW as f64 / 0.060,
            "{share}"
        );
        const { assert!(LARGEST_WINDOW <= 96 * 1024) };
    }

    #[test]
    fn one_late_answer_does_not_slow_a_transfer_down() {
        let mut pacer = Pacer::new();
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
    fn a_way_that_grows_longer_does_not_hold_a_transfer_back_for_good() {
        let mut pacer = Pacer::new();
        let ms = Duration::from_millis;
        for i in 0..200 {
            pacer.acked(1200, ms(5), ms(i * 5));
        }
        // The connection moves to a relay: every answer takes longer from now on.
        for i in 0..2000 {
            pacer.acked(1200, ms(60), ms(1000 + i * 10));
        }
        assert!(
            pacer.window() > LARGEST_WINDOW as u64 / 2,
            "{}",
            pacer.window()
        );
    }

    #[test]
    fn a_transfer_leaves_the_picture_its_bandwidth_without_making_it_wait() {
        for rate in [125_000.0, 1_250_000.0] {
            let video = rate * 0.6;
            let (_, alone) = run(rate, video, false);
            let (share, beside) = run(rate, video, true);
            assert!(
                beside < alone + Duration::from_millis(40),
                "{rate}: {alone:?} {beside:?}"
            );
            assert!(share > 0.05 && share < 0.45, "{rate}: {share}");
        }
    }
}
