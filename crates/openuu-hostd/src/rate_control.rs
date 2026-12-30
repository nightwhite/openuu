//! How much of this Mac's uplink the pictures may use, judged from the controller's receiver reports.

use std::collections::VecDeque;
use std::time::{Duration, Instant, SystemTime};

use webrtc::rtcp::packet::Packet;
use webrtc::rtcp::receiver_report::ReceiverReport;
use webrtc::rtp::extension::abs_send_time_extension::unix2ntp;

/// Less than a small uplink carries, so that a session does not open behind a full queue.
const START_BPS: u32 = 800_000;
/// Until the link is first found short its size is anyone's guess, and worth finding quickly.
const FIRST_CLIMB: f64 = 1.25;
/// The target stays within this much of what went out: a link is only known to carry what it was
/// given. An encoder at low rates delivers some 80% of its target and must still find room to climb.
const BEYOND_SENT: f64 = 1.3;
const FLOOR_BPS: u32 = 200_000;
/// What the bridge sends at most: one large screen, or two windows.
const CEILING_BPS: u32 = 8_000_000;
/// Reports come about once a second, and more often while packets are lost.
const DECIDE_EVERY: Duration = Duration::from_millis(800);
/// A round trip this much longer than the shortest one means a queue.
const QUEUE_LIMIT: Duration = Duration::from_millis(100);
const QUEUE_CLEAR: Duration = Duration::from_millis(50);
/// A queue this long is seconds of lag unless far less goes into it.
const QUEUE_LONG: Duration = Duration::from_millis(500);
/// Of fewer packets than this, a single one lost is more loss than backs off.
const TELLING_PACKETS: usize = 10;
/// A still window is sent once a second. Silent for this long, it takes no share of the link.
const SHARED_FOR: Duration = Duration::from_secs(3);
/// How many decisions the shortest round trip is taken from, so that a new network path is learnt.
const ROUND_TRIPS: usize = 60;
/// How many decisions back the busiest one counts. Reports lag behind what they tell of, and an
/// encoder short of bits skips pictures, so that it sends in bursts.
const RECENT: usize = 3;
/// A keyframe holds further requests no longer than this. A fast link may still be estimated slow.
const KEYFRAME_HOLD_MAX: Duration = Duration::from_secs(2);

pub struct RateControl {
    bps: u32,
    decided_at: Instant,
    /// Picture bytes sent since the last decision.
    sent_bytes: u64,
    /// How many of them were the lossless screen stream's.
    screen_bytes: u64,
    /// What went out per second before each of the last decisions, newest first.
    recent_bps: [f64; RECENT],
    /// The same for the busiest picture alone. The pictures of a pair share the target evenly, so
    /// the room to climb is this times their number.
    recent_busiest_bps: [f64; RECENT],
    streams: Vec<Stream>,
    found_short: bool,
    rtt: Option<Duration>,
    recent_rtts: VecDeque<Duration>,
    /// When the keyframes sent so far have left this Mac's link.
    keyframe_sent_by: Option<Instant>,
}

/// The pictures of one stream. A window pair has two.
struct Stream {
    ssrc: u32,
    /// Sent since the last decision.
    packets: usize,
    /// The worst loss reported since then.
    fraction_lost: u8,
    /// Picture bytes sent since then.
    bytes: u64,
    sent_at: Option<Instant>,
}

impl RateControl {
    pub fn new(now: Instant) -> Self {
        Self {
            bps: START_BPS,
            decided_at: now,
            sent_bytes: 0,
            screen_bytes: 0,
            recent_bps: [0.0; RECENT],
            recent_busiest_bps: [0.0; RECENT],
            streams: Vec::new(),
            found_short: false,
            rtt: None,
            recent_rtts: VecDeque::new(),
            keyframe_sent_by: None,
        }
    }

    pub fn bitrate(&self) -> u32 {
        self.bps
    }

    fn stream(&mut self, ssrc: u32) -> &mut Stream {
        let at = self.streams.iter().position(|stream| stream.ssrc == ssrc);
        let at = at.unwrap_or_else(|| {
            self.streams.push(Stream {
                ssrc,
                packets: 0,
                fraction_lost: 0,
                bytes: 0,
                sent_at: None,
            });
            self.streams.len() - 1
        });
        &mut self.streams[at]
    }

    /// Counts a picture of the stream `ssrc` that goes out now.
    pub fn sent(&mut self, now: Instant, ssrc: u32, bytes: usize, packets: usize, keyframe: bool) {
        self.sent_bytes += bytes as u64;
        let stream = self.stream(ssrc);
        stream.packets += packets;
        stream.bytes += bytes as u64;
        stream.sent_at = Some(now);
        if keyframe {
            let on_the_wire = Duration::from_secs_f64(bytes as f64 * 8.0 / f64::from(self.bps));
            // A second window's keyframe queues behind the first.
            let behind = self.keyframe_sent_by.map_or(now, |sent| sent.max(now)) + on_the_wire;
            self.keyframe_sent_by = Some(behind.min(now + KEYFRAME_HOLD_MAX));
        }
    }

    /// Counts a frame of the lossless screen stream, which goes out now among the pictures of `ssrc`.
    /// It shows what the link carries as they do, but follows its own pacer and not the target.
    pub fn sent_screen(&mut self, now: Instant, ssrc: u32, bytes: usize, packets: usize) {
        self.sent(now, ssrc, bytes, packets, false);
        self.screen_bytes += bytes as u64;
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
                .report(Instant::now(), block.ssrc, block.fraction_lost, rtt)
                .or(changed);
        }
        changed
    }

    #[cfg(test)]
    pub(crate) fn rtt(&self) -> Option<Duration> {
        self.rtt
    }

    /// Takes in one report about the stream `ssrc`. Returns a changed bitrate.
    fn report(
        &mut self,
        now: Instant,
        ssrc: u32,
        fraction_lost: u8,
        rtt: Option<Duration>,
    ) -> Option<u32> {
        let stream = self.stream(ssrc);
        stream.fraction_lost = stream.fraction_lost.max(fraction_lost);
        self.rtt = rtt.or(self.rtt);
        let elapsed = now.saturating_duration_since(self.decided_at);
        if elapsed < DECIDE_EVERY {
            return None;
        }
        let (mut worst, mut sharing, mut busiest) = (0, 0.0, 0);
        for stream in &mut self.streams {
            busiest = busiest.max(std::mem::take(&mut stream.bytes));
            let lost = std::mem::take(&mut stream.fraction_lost);
            if std::mem::take(&mut stream.packets) >= TELLING_PACKETS {
                worst = worst.max(lost);
            }
            let shared = |at| now.saturating_duration_since(at) < SHARED_FOR;
            if stream.sent_at.is_some_and(shared) {
                sharing += 1.0;
            }
        }
        let loss = f64::from(worst) / 256.0;
        let sent_bytes = std::mem::take(&mut self.sent_bytes);
        let mostly_screen = std::mem::take(&mut self.screen_bytes) * 2 > sent_bytes;
        let sent_bps = sent_bytes as f64 * 8.0 / elapsed.as_secs_f64();
        self.decided_at = now;
        self.recent_bps.rotate_right(1);
        self.recent_bps[0] = sent_bps;
        let peak = self.recent_bps.into_iter().fold(0.0, f64::max);
        self.recent_busiest_bps.rotate_right(1);
        self.recent_busiest_bps[0] = busiest as f64 * 8.0 / elapsed.as_secs_f64();
        let busiest = self.recent_busiest_bps.into_iter().fold(0.0, f64::max);

        let (queue, draining) = self.queue();
        let mut next = f64::from(self.bps);
        // A nearly still screen says nothing about the link: of two packets, one lost is half. A
        // quarter of the target is enough to back off from. Climbing is bounded by what went out, or
        // a screen that is only typed on raises the target far past what the link has carried, and
        // the first scroll fills the queue with seconds of pictures.
        if peak * 4.0 >= next {
            let choked = loss > 0.1 || (queue > QUEUE_LIMIT && !draining);
            // A lower target takes nothing off a link choked by the lossless stream.
            if choked && !mostly_screen {
                // The link choked on what went out, which may be far below the target.
                let keep = if queue > QUEUE_LONG && !draining {
                    0.6
                } else {
                    0.85
                };
                next = next.min(peak.max(next / 2.0)) * (1.0 - loss / 2.0).min(keep);
                self.found_short = true;
            } else if loss < 0.02 && queue < QUEUE_CLEAR {
                let step = if self.found_short { 1.08 } else { FIRST_CLIMB };
                next = next.max((next * step).min(busiest * BEYOND_SENT * sharing));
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
    /// The stream of the only picture, and of the other window of a pair.
    const STREAM: u32 = 1;
    const SECOND_STREAM: u32 = 2;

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
            self.send(STREAM, sent_bps);
            self.report(STREAM, loss_percent, rtt_ms)
        }

        /// What one stream sends in a second.
        fn send(&mut self, ssrc: u32, bps: u32) {
            let bytes = bps as usize / 8;
            let packets = bytes.div_ceil(1180);
            self.control.sent(self.now, ssrc, bytes, packets, false);
        }

        /// What the lossless stream sends in a second, among the only picture's packets.
        fn send_screen(&mut self, bps: u32) {
            let bytes = bps as usize / 8;
            let packets = bytes.div_ceil(1180);
            self.control.sent_screen(self.now, STREAM, bytes, packets);
        }

        fn report(&mut self, ssrc: u32, loss_percent: u8, rtt_ms: u32) -> u32 {
            let fraction = (u32::from(loss_percent) * 256 / 100) as u8;
            self.control
                .report(self.now, ssrc, fraction, Some(MS * rtt_ms));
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
        assert_eq!(run.control.bitrate(), 800_000);
        // Some loss is not congestion, but it stops the climb.
        assert_eq!(run.full(5, 50), 800_000);
        assert_eq!(run.full(20, 50), 680_000);
        assert_eq!(run.full(50, 50), 510_000);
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
    fn backs_off_harder_while_a_long_queue_stays() {
        let mut run = Run::new();
        assert_eq!(run.full(0, 50), 1_000_000);
        assert_eq!(run.full(0, 450), 850_000);
        // 600 ms of queue now, and it grows.
        assert_eq!(run.full(0, 650), 510_000);
        // Still long, but draining.
        assert_eq!(run.full(0, 400), 510_000);
    }

    /// The lossless stream does not follow the target: a cut would not shorten the queue behind it.
    #[test]
    fn a_queue_of_lossless_frames_leaves_the_target_alone() {
        let mut run = Run::new();
        assert_eq!(run.full(0, 50), 1_000_000);
        for (loss_percent, rtt_ms) in [(0, 450), (0, 650), (20, 650)] {
            run.now += Duration::from_secs(1);
            run.send_screen(1_000_000);
            assert_eq!(run.report(STREAM, loss_percent, rtt_ms), 1_000_000);
        }
        // Pictures that go out into the same queue back off from it.
        assert_eq!(run.full(0, 650), 600_000);
    }

    #[test]
    fn a_queue_is_blamed_on_what_most_of_the_bytes_were() {
        for (pictures_bps, screen_bps, expected) in
            [(400_000, 600_000, 1_000_000), (600_000, 400_000, 850_000)]
        {
            let mut run = Run::new();
            run.full(0, 50);
            run.now += Duration::from_secs(1);
            run.send(STREAM, pictures_bps);
            run.send_screen(screen_bps);
            assert_eq!(run.report(STREAM, 0, 450), expected);
        }
    }

    #[test]
    fn climbs_only_while_the_link_is_in_use_and_slowly_once_it_was_found_short() {
        let mut run = Run::new();
        assert_eq!(run.second(0, 50, 10_000), 800_000);
        assert_eq!(run.second(0, 50, 10_000), 800_000);
        // The link is tried only a little past what went out.
        assert_eq!(run.second(0, 50, 600_000), 800_000);
        assert_eq!(run.second(0, 50, 700_000), 910_000);
        assert_eq!(run.full(0, 50), 1_137_500);
        assert_eq!(run.full(20, 50), 966_871);
        assert_eq!(run.full(0, 50), 1_044_220);
    }

    /// Each window of a pair may use half of the target, and the still one hardly any.
    #[test]
    fn climbs_while_one_window_of_a_pair_moves() {
        let mut run = Run::new();
        for expected in [1_000_000, 1_250_000, 1_562_500] {
            run.now += Duration::from_secs(1);
            run.send(SECOND_STREAM, 8_000);
            run.send(STREAM, run.control.bitrate() / 2);
            assert_eq!(run.report(STREAM, 0, 50), expected);
        }
    }

    #[test]
    fn two_light_windows_leave_no_more_room_than_their_shares() {
        let mut run = Run::new();
        // Each sends 400 kbit/s, so 1.3 times that for both is all that was tried.
        for expected in [1_000_000, 1_040_000, 1_040_000] {
            run.now += Duration::from_secs(1);
            run.send(SECOND_STREAM, 400_000);
            run.send(STREAM, 400_000);
            assert_eq!(run.report(STREAM, 0, 50), expected);
        }
    }

    #[test]
    fn takes_loss_only_from_a_stream_that_sent_enough_to_tell() {
        let mut run = Run::new();
        let mut second = |ssrc, loss_percent| {
            run.now += Duration::from_secs(1);
            run.send(STREAM, run.control.bitrate());
            run.send(SECOND_STREAM, 8_000);
            run.report(ssrc, loss_percent, 50)
        };
        // The still window sent one packet: that one lost says nothing about the link.
        assert_eq!(second(SECOND_STREAM, 50), 1_000_000);
        assert_eq!(second(STREAM, 20), 850_000);
    }

    #[test]
    fn counts_the_busiest_of_the_last_three_seconds() {
        let mut run = Run::new();
        // One busy second, far over the target.
        assert_eq!(run.second(0, 50, 2_000_000), 1_000_000);
        assert_eq!(run.second(0, 50, 10_000), 1_250_000);
        assert_eq!(run.second(0, 50, 10_000), 1_562_500);
        assert_eq!(run.second(0, 50, 10_000), 1_562_500);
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
        assert_eq!(Run::new().second(20, 50, 480_000), 408_000);
        // Never by more than half of the target at once.
        assert_eq!(Run::new().second(20, 50, 240_000), 340_000);
    }

    #[test]
    fn many_reports_within_a_second_count_as_one() {
        let now = Instant::now();
        let mut control = RateControl::new(now);
        control.sent(now, STREAM, 250_000, 212, false);
        for tick in 1..8 {
            let lost = if tick == 3 { 64 } else { 0 };
            let at = now + MS * 100 * tick;
            assert_eq!(control.report(at, STREAM, lost, None), None);
        }
        // The loss among them is not forgotten.
        let changed = control.report(now + MS * 800, STREAM, 0, None);
        assert_eq!(changed, Some(680_000));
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

    /// Runs a 1 Mbit/s link whose queue holds eight seconds, as a home router's may. The round
    /// trip shown is that of the last sender report to get through, as old as on a real link.
    /// `sends` gives what goes out in a second, from the second and the target. Returns the target
    /// and the round trip of each second.
    fn through_a_deep_queue(seconds: u32, sends: impl Fn(u32, f64) -> f64) -> Vec<(u32, u32)> {
        const LINK: f64 = 1_000_000.0;
        let mut run = Run::new();
        let (mut queued, mut rtt, mut on_the_way) = (0.0_f64, 80, VecDeque::new());
        let mut shown = Vec::new();
        for second in 0..seconds {
            let sending = sends(second, f64::from(run.control.bitrate()));
            let waiting = (queued + sending - LINK).max(0.0);
            queued = waiting.min(8.0 * LINK);
            let loss = (100.0 * (waiting - queued) / sending) as u8;
            let delay = queued / LINK;
            let trip = 80 + (delay * 1000.0) as u32;
            on_the_way.push_back((f64::from(second) + delay, trip));
            while on_the_way
                .front()
                .is_some_and(|&(through, _)| through <= f64::from(second))
            {
                rtt = on_the_way.pop_front().unwrap().1;
            }
            let rate = run.second(loss, rtt, sending as u32);
            shown.push((rate, trip));
        }
        shown
    }

    #[test]
    fn does_not_fill_a_deep_queue_before_it_shows() {
        let seconds = through_a_deep_queue(60, |_, target| target);
        let worst = seconds.iter().map(|(_, trip)| *trip).max().unwrap();
        assert!(worst < 1_500, "{worst} ms: {seconds:?}");
        let later = &seconds[20..];
        assert!(
            later
                .iter()
                .all(|(rate, _)| (600_000..=1_250_000).contains(rate)),
            "{seconds:?}"
        );
        let mean = later.iter().map(|(_, trip)| trip).sum::<u32>() / later.len() as u32;
        assert!(mean < 250, "{mean} ms: {seconds:?}");
    }

    /// The real encoder delivers less than its target at low rates: a fast link must still be found.
    #[test]
    fn a_fast_link_is_found_although_the_encoder_falls_short() {
        let mut run = Run::new();
        for _ in 0..30 {
            run.second(0, 50, run.control.bitrate() * 17 / 20);
        }
        assert_eq!(run.control.bitrate(), CEILING_BPS);
    }

    /// Typing, then scrolling: what typing sends must not let the target run so far ahead that the
    /// scroll fills the queue for seconds.
    #[test]
    fn a_scroll_after_typing_does_not_fill_the_queue() {
        let seconds = through_a_deep_queue(90, |second, target| {
            if second < 30 {
                target.min(800_000.0)
            } else {
                target * 0.9
            }
        });
        assert!(seconds[29].0 <= 1_040_000, "{seconds:?}");
        let scroll = &seconds[30..];
        let worst = scroll.iter().map(|(_, trip)| *trip).max().unwrap();
        assert!(worst < 1_000, "{worst} ms: {seconds:?}");
        let lowest = scroll.iter().map(|(rate, _)| *rate).min().unwrap();
        assert!(lowest >= 350_000, "{lowest}: {seconds:?}");
    }

    #[test]
    fn a_keyframe_is_on_its_way_for_its_size_and_a_round_trip() {
        let now = Instant::now();
        let mut control = RateControl::new(now);
        // 40_000 bytes take 0.4 s at 800 kbit/s. An ordinary picture holds nothing back.
        control.sent(now, STREAM, 40_000, 34, false);
        assert!(!control.keyframe_on_the_way(now));
        control.sent(now, STREAM, 40_000, 34, true);
        assert!(control.keyframe_on_the_way(now + MS * 390));
        assert!(!control.keyframe_on_the_way(now + MS * 410));
        control.sent(now, STREAM, 40_000, 34, true);
        assert!(control.keyframe_on_the_way(now + MS * 790));
        control.report(now, STREAM, 0, Some(MS * 100));
        assert!(control.keyframe_on_the_way(now + MS * 890));
        assert!(!control.keyframe_on_the_way(now + MS * 910));
        // By the estimate this one takes five seconds. It holds for two, and the round trip.
        control.sent(now, STREAM, 500_000, 424, true);
        assert!(control.keyframe_on_the_way(now + MS * 2_090));
        assert!(!control.keyframe_on_the_way(now + MS * 2_110));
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
            control.sent(Instant::now(), 7, 250_000, 212, false);
            control.sent(Instant::now(), 8, 250_000, 212, false);
            control
        };
        assert_eq!(due().receive(&packets, Some(7)), Some(1_000_000));
        assert_eq!(due().receive(&packets, Some(8)), Some(600_000));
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
