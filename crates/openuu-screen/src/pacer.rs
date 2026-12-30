//! How much may be on its way, from the receiver's acknowledgements.
//!
//! A frame is only encoded when the link has room, so a slow link gets fewer, newer pictures
//! and never a queue of old ones. The room is what the measured rate carries in one round trip
//! and a little more; the rate is the best delivery seen lately, as BBR measures it.
//!
//! On a link kept full every round trip holds the wait behind the frames sent before it. So the
//! round trip is measured anew every few seconds, by a frame sent once the link has run empty.

use std::collections::VecDeque;

/// Room always given, so that typing never waits for a measurement.
const LEAST_WINDOW: f64 = 64_000.0;
/// Bytes one step may make at least.
const LEAST_BUDGET: f64 = 32_000.0;
/// Bytes a second assumed before anything is measured.
const FIRST_RATE: f64 = 250_000.0;
/// Round trip assumed before anything is measured.
const FIRST_ROUND_TRIP: f64 = 0.1;
/// A frame unanswered this long is taken as lost, not as on its way.
const GIVE_UP: f64 = 3.0;
/// Bytes ahead of a frame that make no wait worth counting, such as a few typed characters.
const NEXT_TO_NOTHING: f64 = 4_000.0;
const RATE_MEMORY: f64 = 5.0;
const ROUND_TRIP_MEMORY: f64 = 10.0;

struct Sent {
    seq: u32,
    bytes: u64,
    at: f64,
    delivered: u64,
    delivered_at: f64,
    /// Next to nothing else was on its way, so its round trip holds no wait behind other frames.
    alone: bool,
    /// So little was on its way with it that the link may carry far more than its rate says.
    short: bool,
}

/// Times are seconds on any steady clock.
#[derive(Default)]
pub struct Pacer {
    on_way: VecDeque<Sent>,
    delivered: u64,
    delivered_at: f64,
    rates: VecDeque<(f64, f64)>,
    /// The shortest round trip, and when it was measured.
    shortest: Option<(f64, f64)>,
}

impl Pacer {
    pub fn sent(&mut self, seq: u32, bytes: usize, now: f64) {
        if self.on_way.is_empty() {
            self.delivered_at = now;
        }
        let ahead = self.waiting();
        self.on_way.push_back(Sent {
            seq,
            bytes: bytes as u64,
            at: now,
            delivered: self.delivered,
            delivered_at: self.delivered_at,
            alone: ahead < NEXT_TO_NOTHING,
            short: ahead + (bytes as f64) < LEAST_BUDGET,
        });
    }

    /// The receiver has every frame up to `seq`.
    pub fn acked(&mut self, seq: u32, now: f64) {
        // A frame not sent by this pacer, from a stream before it, says nothing.
        if self
            .on_way
            .back()
            .is_none_or(|last| last.seq.wrapping_sub(seq) > u32::MAX / 2)
        {
            return;
        }
        let mut newest = None;
        while let Some(sent) = self.on_way.front() {
            // Sequence numbers wrap: a frame is no newer than `seq` when the distance back is small.
            if seq.wrapping_sub(sent.seq) > u32::MAX / 2 {
                break;
            }
            let sent = self.on_way.pop_front().expect("front was there");
            self.delivered += sent.bytes;
            newest = Some(sent);
        }
        let Some(sent) = newest else { return };
        self.delivered_at = now;
        let round_trip = (now - sent.at).max(0.001);
        let interval = (now - sent.delivered_at).max(round_trip);
        let rate = (self.delivered - sent.delivered) as f64 / interval;
        // On a screen at rest only heartbeats are answered. They must not push out what was measured
        // when there was more to send.
        if !sent.short || rate > self.rate() {
            self.rates.push_back((now, rate));
            while self.rates.front().is_some_and(|r| now - r.0 > RATE_MEMORY) {
                self.rates.pop_front();
            }
        }
        // A frame sent alone measures the link as it is now, even if that is slower than before.
        if sent.alone
            || self
                .shortest
                .is_none_or(|(shortest, _)| round_trip <= shortest)
        {
            self.shortest = Some((round_trip, now));
        }
    }

    /// Bytes on their way.
    fn waiting(&self) -> f64 {
        self.on_way.iter().map(|sent| sent.bytes).sum::<u64>() as f64
    }

    /// Bytes a second the path delivers.
    pub fn rate(&self) -> f64 {
        self.rates
            .iter()
            .map(|r| r.1)
            .reduce(f64::max)
            .unwrap_or(FIRST_RATE)
    }

    fn round_trip(&self) -> f64 {
        self.shortest
            .map_or(FIRST_ROUND_TRIP, |(shortest, _)| shortest)
    }

    fn window(&self) -> f64 {
        (self.rate() * (self.round_trip() + 0.05)).max(LEAST_WINDOW)
    }

    /// The receiver lost the stream: what was on its way will not be answered.
    pub fn restart(&mut self) {
        self.on_way.clear();
    }

    /// Whether another frame may be encoded now.
    pub fn ready(&mut self, now: f64) -> bool {
        while self
            .on_way
            .front()
            .is_some_and(|sent| now - sent.at > GIVE_UP)
        {
            self.on_way.pop_front();
        }
        let waiting = self.waiting();
        // An old measurement: the link runs empty first, and the frame sent then makes a new one.
        // Less than one step on its way makes hardly a wait, and typing goes on.
        if waiting >= LEAST_BUDGET
            && self
                .shortest
                .is_some_and(|(_, at)| now - at > ROUND_TRIP_MEMORY)
        {
            return false;
        }
        waiting < self.window()
    }

    /// About how many bytes the next step may make.
    pub fn budget(&self) -> usize {
        (self.rate() * 0.1).max(LEAST_BUDGET) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A link of `rate` bytes a second and a `delay` each way, fed as fast as the pacer allows.
    fn run(rate: f64, delay: f64, seconds: f64) -> (Pacer, f64) {
        let mut pacer = Pacer::default();
        let (mut now, mut link_free, mut seq) = (0.0f64, 0.0f64, 0u32);
        let mut arriving: VecDeque<(f64, u32)> = VecDeque::new();
        let mut longest_queue = 0.0f64;
        while now < seconds {
            while arriving.front().is_some_and(|a| a.0 <= now) {
                let (_, acked) = arriving.pop_front().expect("front was there");
                pacer.acked(acked, now);
            }
            if pacer.ready(now) {
                seq += 1;
                let bytes = pacer.budget();
                pacer.sent(seq, bytes, now);
                link_free = link_free.max(now) + bytes as f64 / rate;
                if now > seconds / 2.0 {
                    longest_queue = longest_queue.max(link_free - now);
                }
                arriving.push_back((link_free + 2.0 * delay, seq));
            }
            now += 0.01;
        }
        (pacer, longest_queue)
    }

    #[test]
    fn learns_the_rate_and_keeps_the_queue_short() {
        for (rate, delay) in [(625_000.0, 0.02), (100_000.0, 0.05), (2_500_000.0, 0.01)] {
            let (pacer, queue) = run(rate, delay, 20.0);
            assert!(
                (pacer.rate() / rate - 1.0).abs() < 0.3,
                "rate {} measured {}",
                rate,
                pacer.rate()
            );
            assert!(queue < 1.0, "queue {queue} s at {rate}");
        }
    }

    /// On a link kept full, every round trip measured holds the wait behind the frames sent
    /// before. Taken for the link's own, it would let the queue grow for as long as the link is full.
    #[test]
    fn the_queue_stays_short_however_long_the_link_is_full() {
        for (rate, delay) in [(625_000.0, 0.02), (2_500_000.0, 0.01)] {
            let (pacer, queue) = run(rate, delay, 900.0);
            assert!(queue < 1.0, "queue {queue} s at {rate}");
            assert!(
                (pacer.rate() / rate - 1.0).abs() < 0.3,
                "measured {}",
                pacer.rate()
            );
        }
    }

    /// On a screen at rest only heartbeats of a few bytes are answered. They say nothing about how
    /// much the link carries, and the next window must not go in small steps because of them.
    #[test]
    fn heartbeats_do_not_make_a_fast_link_slow() {
        let mut pacer = Pacer::default();
        let mut now = 0.0;
        for seq in 0..30 {
            // Twenty steps of a catch-up over 100 Mbit/s, then a heartbeat every two seconds.
            let catching_up = seq < 20;
            let bytes = if catching_up { pacer.budget() } else { 16 };
            now += if catching_up { 0.0 } else { 2.0 };
            pacer.sent(seq, bytes, now);
            now += 0.01 + bytes as f64 / 12_500_000.0;
            pacer.acked(seq, now);
        }
        assert!(pacer.budget() > 500_000, "{} bytes", pacer.budget());
    }

    /// With a round trip longer than the time between two keys the link is never empty. Neither a
    /// key nor a few lines of text make a wait, so none is held to measure the round trip anew.
    #[test]
    fn typing_on_a_long_path_never_waits_for_a_measurement() {
        for bytes in [400, 5_000] {
            let mut pacer = Pacer::default();
            let mut arriving: VecDeque<(f64, u32)> = VecDeque::new();
            for key in 0..960 {
                let now = f64::from(key) / 8.0;
                while arriving.front().is_some_and(|a| a.0 <= now) {
                    let (at, acked) = arriving.pop_front().expect("front was there");
                    pacer.acked(acked, at);
                }
                assert!(pacer.ready(now), "{bytes} bytes wait after {now} s");
                pacer.sent(key, bytes, now);
                // The first answer is the quickest, so its round trip grows old.
                arriving.push_back((now + if key == 0 { 0.3 } else { 0.31 }, key));
            }
        }
    }

    /// Typing measures the round trip by the way, as there is next to nothing ahead of any key. A
    /// page that comes up between two keys then goes at once and is not held for a measurement.
    #[test]
    fn typing_on_a_long_path_measures_the_round_trip() {
        let mut pacer = Pacer::default();
        for key in 0..160 {
            let now = f64::from(key) / 8.0;
            pacer.sent(key, 400, now);
            // Two more keys are on their way when this one is answered.
            if key >= 2 {
                pacer.acked(key - 2, now + 0.05 + if key == 2 { 0.0 } else { 0.01 });
            }
        }
        pacer.sent(160, 40_000, 20.0);
        assert!(pacer.ready(20.0));
    }

    /// A receiver that lost the stream answers none of what was on its way.
    #[test]
    fn after_a_restart_nothing_is_on_its_way() {
        let mut pacer = Pacer::default();
        pacer.sent(1, 120_000, 0.0);
        assert!(!pacer.ready(0.3));
        pacer.restart();
        assert!(pacer.ready(0.3));
    }

    #[test]
    fn lost_acknowledgements_do_not_stop_it() {
        let mut pacer = Pacer::default();
        for seq in 0..3 {
            pacer.sent(seq, 40_000, 0.0);
        }
        assert!(!pacer.ready(0.1));
        assert!(pacer.ready(3.5));
    }

    #[test]
    fn an_answer_to_an_older_stream_is_ignored() {
        let mut pacer = Pacer::default();
        pacer.sent(1, 90_000, 0.0);
        pacer.acked(500, 0.001);
        assert!(!pacer.ready(0.001));
    }

    #[test]
    fn acknowledgements_count_across_the_wrap() {
        let mut pacer = Pacer::default();
        pacer.sent(u32::MAX, 40_000, 0.0);
        pacer.sent(0, 40_000, 0.0);
        pacer.acked(0, 0.05);
        assert!(pacer.ready(0.05));
        assert_eq!(pacer.on_way.len(), 0);
    }
}
