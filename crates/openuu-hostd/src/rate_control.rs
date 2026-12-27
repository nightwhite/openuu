//! How much of this Mac's uplink the pictures may use, judged from the controller's receiver reports.

use std::collections::VecDeque;
use std::time::{Duration, Instant, SystemTime};

use webrtc::rtcp::packet::Packet;
use webrtc::rtcp::receiver_report::ReceiverReport;
use webrtc::rtp::extension::abs_send_time_extension::unix2ntp;

/// A scrolling MacBook screen at full size takes about twice this. A link that has it is soon found.
const START_BPS: u32 = 2_000_000;
/// Until the link is first found short its size is anyone's guess, and worth finding quickly.
const FIRST_CLIMB: f64 = 1.25;
const FLOOR_BPS: u32 = 200_000;
/// What the bridge sends at most: one large screen, or two windows.
const CEILING_BPS: u32 = 8_000_000;
/// Reports come about once a second, and more often while packets are lost.
const DECIDE_EVERY: Duration = Duration::from_millis(800);
/// A round trip this much longer than the shortest one means a queue.
const QUEUE_LIMIT: Duration = Duration::from_millis(100);
const QUEUE_CLEAR: Duration = Duration::from_millis(50);
/// How many decisions the shortest round trip is taken from, so that a new network path is learnt.
const ROUND_TRIPS: usize = 60;
/// How many decisions back the busiest one counts. Reports lag behind what they tell of, and an
/// encoder short of bits skips pictures, so that it sends in bursts.
const RECENT: usize = 3;
/// A keyframe holds further requests no longer than this, however slow the estimate.
const KEYFRAME_HOLD_MAX: Duration = Duration::from_secs(5);

pub struct RateControl {
    bps: u32,
    decided_at: Instant,
    /// Picture bytes sent since the last decision.
    sent_bytes: u64,
    /// What went out per second before each of the last decisions, newest first.
    recent_bps: [f64; RECENT],
    /// The worst loss reported since the last decision.
    fraction_lost: u8,
    found_short: bool,
    rtt: Option<Duration>,
    recent_rtts: VecDeque<Duration>,
    /// When the keyframes sent so far have left this Mac's link.
    keyframe_sent_by: Option<Instant>,
}

impl RateControl {
    pub fn new(now: Instant) -> Self {
        Self {
            bps: START_BPS,
            decided_at: now,
            sent_bytes: 0,
            recent_bps: [0.0; RECENT],
            fraction_lost: 0,
            found_short: false,
            rtt: None,
            recent_rtts: VecDeque::new(),
            keyframe_sent_by: None,
        }
    }

    pub fn bitrate(&self) -> u32 {
        self.bps
    }

    /// Counts a picture that goes out now.
    pub fn sent(&mut self, now: Instant, bytes: usize, keyframe: bool) {
        self.sent_bytes += bytes as u64;
        if keyframe {
            let on_the_wire = Duration::from_secs_f64(bytes as f64 * 8.0 / f64::from(self.bps));
            // A second window's keyframe queues behind the first.
            let behind = self.keyframe_sent_by.map_or(now, |sent| sent.max(now)) + on_the_wire;
            self.keyframe_sent_by = Some(behind.min(now + KEYFRAME_HOLD_MAX));
        }
    }

    /// Whether a keyframe may still be on the way, so that asking for one tells nothing new.
    pub fn keyframe_on_the_way(&self, now: Instant) -> bool {
        let answer = self.rtt.unwrap_or_default();
        self.keyframe_sent_by
            .is_some_and(|sent| now < sent + answer)
    }

    /// Takes in what RTCP packets report about the stream `ssrc`. Returns a changed bitrate.
    pub fn receive(
        &mut self,
        packets: &[Box<dyn Packet + Send + Sync>],
        ssrc: Option<u32>,
    ) -> Option<u32> {
        let mut changed = None;
        let reports = packets
            .iter()
            .filter_map(|p| p.as_any().downcast_ref::<ReceiverReport>())
            .flat_map(|report| &report.reports);
        for block in reports.filter(|block| ssrc.is_none_or(|ssrc| block.ssrc == ssrc)) {
            let rtt = round_trip(SystemTime::now(), block.last_sender_report, block.delay);
            changed = self
                .report(Instant::now(), block.fraction_lost, rtt)
                .or(changed);
        }
        changed
    }

    /// Takes in one report. Returns a changed bitrate.
    fn report(&mut self, now: Instant, fraction_lost: u8, rtt: Option<Duration>) -> Option<u32> {
        self.fraction_lost = self.fraction_lost.max(fraction_lost);
        self.rtt = rtt.or(self.rtt);
        let elapsed = now.saturating_duration_since(self.decided_at);
        if elapsed < DECIDE_EVERY {
            return None;
        }
        let loss = f64::from(std::mem::take(&mut self.fraction_lost)) / 256.0;
        let sent_bps = std::mem::take(&mut self.sent_bytes) as f64 * 8.0 / elapsed.as_secs_f64();
        self.decided_at = now;
        self.recent_bps.rotate_right(1);
        self.recent_bps[0] = sent_bps;
        let peak = self.recent_bps.into_iter().fold(0.0, f64::max);

        let (queue, draining) = self.queue();
        let mut next = f64::from(self.bps);
        // A nearly still screen says nothing about the link: of two packets, one lost is half. A part
        // of the target is enough, as one window of two may be still.
        if peak * 4.0 >= next {
            if loss > 0.1 || (queue > QUEUE_LIMIT && !draining) {
                // The link choked on what went out, which may be far below the target.
                next = next.min(peak.max(next / 2.0)) * (1.0 - loss / 2.0).min(0.85);
                self.found_short = true;
            } else if loss < 0.02 && queue < QUEUE_CLEAR {
                next *= if self.found_short { 1.08 } else { FIRST_CLIMB };
            }
        }
        let next = (next as u32).clamp(FLOOR_BPS, CEILING_BPS);
        if next == self.bps {
            return None;
        }
        self.bps = next;
        Some(next)
    }

    /// How long packets wait on the way, and whether that wait shrinks by a fifth or more at a time.
    fn queue(&mut self) -> (Duration, bool) {
        let Some(rtt) = self.rtt else {
            return (Duration::ZERO, false);
        };
        let previous = self.recent_rtts.back().copied().unwrap_or(rtt);
        self.recent_rtts.push_back(rtt);
        if self.recent_rtts.len() > ROUND_TRIPS {
            self.recent_rtts.pop_front();
        }
        let shortest = self.recent_rtts.iter().min().copied().unwrap_or(rtt);
        let queue = rtt - shortest;
        let before = previous.saturating_sub(shortest);
        (queue, queue * 5 < before * 4)
    }
}

/// The round trip a receiver report shows: the time since our report left, less how long the
/// controller held it.
pub fn round_trip(now: SystemTime, last_sender_report: u32, delay: u32) -> Option<Duration> {
    if last_sender_report == 0 {
        return None;
    }
    // All three count 1/65536 seconds, from the middle of an NTP time.
    let units = ((unix2ntp(now) >> 16) as u32)
        .wrapping_sub(last_sender_report)
        .wrapping_sub(delay);
    // A clock that stepped back shows as an absurdly long trip.
    (units < 60 << 16).then(|| Duration::from_secs_f64(f64::from(units) / 65_536.0))
}

#[cfg(test)]
mod tests {
    use webrtc::rtcp::reception_report::ReceptionReport;

    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// Feeds one report a second, after what was sent in that second.
    struct Run {
        control: RateControl,
        now: Instant,
    }

    impl Run {
        fn new() -> Self {
            let now = Instant::now();
            Self {
                control: RateControl::new(now),
                now,
            }
        }

        fn second(&mut self, loss_percent: u8, rtt_ms: u32, sent_bps: u32) -> u32 {
            self.now += Duration::from_secs(1);
            self.control.sent(self.now, sent_bps as usize / 8, false);
            let fraction = (u32::from(loss_percent) * 256 / 100) as u8;
            self.control.report(self.now, fraction, Some(MS * rtt_ms));
            self.control.bitrate()
        }

        /// A second in which the pictures used all they were allowed.
        fn full(&mut self, loss_percent: u8, rtt_ms: u32) -> u32 {
            self.second(loss_percent, rtt_ms, self.control.bitrate())
        }
    }

    #[test]
    fn backs_off_in_proportion_to_loss() {
        let mut run = Run::new();
        assert_eq!(run.control.bitrate(), 2_000_000);
        // Some loss is not congestion, but it stops the climb.
        assert_eq!(run.full(5, 50), 2_000_000);
        assert_eq!(run.full(20, 50), 1_700_000);
        assert_eq!(run.full(50, 50), 1_275_000);
    }

    #[test]
    fn backs_off_while_the_queue_stays_and_waits_while_it_drains() {
        let mut run = Run::new();
        run.full(0, 50);
        let start = run.control.bitrate();
        let grown = run.full(0, 450);
        assert!(grown < start, "{grown}");
        // Down from 400 ms of queue to 200: leave it alone.
        assert_eq!(run.full(0, 250), grown);
        // Hardly any faster than before: more has to go.
        assert!(run.full(0, 240) < grown);
    }

    #[test]
    fn climbs_only_while_the_link_is_in_use_and_slowly_once_it_was_found_short() {
        let mut run = Run::new();
        assert_eq!(run.second(0, 50, 10_000), 2_000_000);
        assert_eq!(run.second(0, 50, 10_000), 2_000_000);
        // A part of the target is use enough: one window of two, or an encoder that skips pictures.
        assert_eq!(run.second(0, 50, 600_000), 2_500_000);
        assert_eq!(run.full(0, 50), 3_125_000);
        assert_eq!(run.full(20, 50), 2_656_250);
        assert_eq!(run.full(0, 50), 2_868_750);
    }

    #[test]
    fn counts_the_busiest_of_the_last_three_seconds() {
        let mut run = Run::new();
        assert_eq!(run.full(0, 50), 2_500_000);
        assert_eq!(run.second(0, 50, 10_000), 3_125_000);
        assert_eq!(run.second(0, 50, 10_000), 3_906_250);
        assert_eq!(run.second(0, 50, 10_000), 3_906_250);
    }

    #[test]
    fn a_still_screen_keeps_the_rate() {
        let mut run = Run::new();
        run.second(0, 50, 8_000);
        for _ in 0..10 {
            run.second(50, 400, 8_000);
        }
        assert_eq!(run.control.bitrate(), START_BPS);
    }

    #[test]
    fn stays_between_the_floor_and_the_ceiling() {
        let mut run = Run::new();
        for _ in 0..40 {
            run.full(0, 20);
        }
        assert_eq!(run.control.bitrate(), CEILING_BPS);
        for _ in 0..40 {
            run.full(60, 20);
        }
        assert_eq!(run.control.bitrate(), FLOOR_BPS);
    }

    /// The bridge may send less than the target, for a small picture or a simple one.
    #[test]
    fn backs_off_from_what_was_really_sent() {
        assert_eq!(Run::new().second(20, 50, 1_200_000), 1_020_000);
        // Never by more than half of the target at once.
        assert_eq!(Run::new().second(20, 50, 600_000), 850_000);
    }

    #[test]
    fn many_reports_within_a_second_count_as_one() {
        let now = Instant::now();
        let mut control = RateControl::new(now);
        control.sent(now, 250_000, false);
        for tick in 1..8 {
            let lost = if tick == 3 { 64 } else { 0 };
            assert_eq!(control.report(now + MS * 100 * tick, lost, None), None);
        }
        // The loss among them is not forgotten.
        assert_eq!(control.report(now + MS * 800, 0, None), Some(1_700_000));
    }

    /// A 1 Mbit/s link with a one second queue: the rate settles around it and does not collapse.
    #[test]
    fn settles_on_what_a_slow_link_carries() {
        const LINK: f64 = 1_000_000.0;
        let (mut run, mut queued, mut lowest, mut rates) =
            (Run::new(), 0.0_f64, u32::MAX, Vec::new());
        run.second(0, 50, 0);
        for _ in 0..60 {
            let sending = f64::from(run.control.bitrate());
            let waiting = (queued + sending - LINK).max(0.0);
            queued = waiting.min(LINK);
            let loss = (100.0 * (waiting - queued) / sending) as u8;
            let rtt = 50 + (queued / LINK * 1000.0) as u32;
            let rate = run.second(loss, rtt, sending as u32);
            lowest = lowest.min(rate);
            rates.push((rate, rtt));
        }
        assert!(lowest >= 600_000, "collapsed: {rates:?}");
        let later = &rates[20..];
        assert!(
            later.iter().all(|(rate, _)| *rate <= 1_200_000),
            "{rates:?}"
        );
        let mean_rtt = later.iter().map(|(_, rtt)| rtt).sum::<u32>() / later.len() as u32;
        assert!(mean_rtt < 250, "{mean_rtt} ms: {rates:?}");
    }

    #[test]
    fn a_keyframe_is_on_its_way_for_its_size_and_a_round_trip() {
        let now = Instant::now();
        let mut control = RateControl::new(now);
        // 250_000 bytes take one second at 2 Mbit/s. An ordinary picture holds nothing back.
        control.sent(now, 250_000, false);
        assert!(!control.keyframe_on_the_way(now));
        control.sent(now, 250_000, true);
        assert!(control.keyframe_on_the_way(now + MS * 990));
        assert!(!control.keyframe_on_the_way(now + MS * 1_010));
        control.sent(now, 250_000, true);
        assert!(control.keyframe_on_the_way(now + MS * 1_990));
        control.report(now, 0, Some(MS * 100));
        assert!(control.keyframe_on_the_way(now + MS * 2_090));
        assert!(!control.keyframe_on_the_way(now + MS * 2_110));
        control.sent(now, 10_000_000, true);
        assert!(!control.keyframe_on_the_way(now + MS * 5_110));
    }

    #[test]
    fn reads_only_the_reports_about_its_own_stream() {
        let block = |ssrc, fraction_lost| ReceptionReport {
            ssrc,
            fraction_lost,
            ..Default::default()
        };
        let packets: Vec<Box<dyn Packet + Send + Sync>> = vec![Box::new(ReceiverReport {
            reports: vec![block(7, 0), block(8, 128)],
            ..Default::default()
        })];
        let due = || {
            let mut control = RateControl::new(Instant::now() - MS * 1_000);
            control.sent(Instant::now(), 500_000, false);
            control
        };
        assert_eq!(due().receive(&packets, Some(7)), Some(2_500_000));
        assert_eq!(due().receive(&packets, Some(8)), Some(1_500_000));
    }

    #[test]
    fn reads_the_round_trip_from_a_report() {
        let sent = SystemTime::now();
        let last_sender_report = (unix2ntp(sent) >> 16) as u32;
        // The controller answers after 200 ms, and the answer is here 500 ms after sending.
        let trip = round_trip(sent + MS * 500, last_sender_report, 65_536 / 5).unwrap();
        assert!(trip.abs_diff(MS * 300) < MS, "{trip:?}");
        assert_eq!(round_trip(sent, 0, 0), None);
        assert_eq!(round_trip(sent - MS * 10, last_sender_report, 0), None);
    }
}
