//! H.264 receiver pipeline shared by the track handler and stream tests.

use std::time::{Duration, Instant};

use crate::jbuf::h264::{ValidatedAccessUnit, is_keyframe_packet};
use crate::jbuf::keygate::{DEFAULT_PLI_INTERVAL, GateAction, KeyframeGate};
use crate::jbuf::nack::Nacks;
use crate::jbuf::{CompletedFrame, FrameVerdict, JitterBuffer, JitterConfig, RtpIn};

/// Send loss feedback through webrtc-rs 0.14's RTCP interceptor chain.
pub async fn send_pli(
    pc: &webrtc::peer_connection::RTCPeerConnection,
    sender_ssrc: u32,
    media_ssrc: u32,
) -> webrtc::error::Result<usize> {
    let pli = webrtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication {
        sender_ssrc,
        media_ssrc,
    };
    pc.write_rtcp(&[Box::new(pli)]).await
}

/// webrtc-rs notes a sender report only as its receiver's RTCP is read. Without that, receiver reports
/// tell the host no round trip, and it cannot see its uplink queueing.
pub fn read_sender_reports(
    receiver: std::sync::Arc<webrtc::rtp_transceiver::rtp_receiver::RTCRtpReceiver>,
) {
    tokio::spawn(async move { while receiver.read_rtcp().await.is_ok() {} });
}

/// Ask the sender for these packets again (RTCP NACK).
pub async fn send_nack(
    pc: &webrtc::peer_connection::RTCPeerConnection,
    sender_ssrc: u32,
    media_ssrc: u32,
    sequence_numbers: &[u16],
) -> webrtc::error::Result<usize> {
    use webrtc::rtcp::transport_feedbacks::transport_layer_nack::{
        TransportLayerNack, nack_pairs_from_sequence_numbers,
    };
    let nack = TransportLayerNack {
        sender_ssrc,
        media_ssrc,
        nacks: nack_pairs_from_sequence_numbers(sequence_numbers),
    };
    pc.write_rtcp(&[Box::new(nack)]).await
}

pub enum VideoEvent {
    Frame {
        timestamp: u32,
        annex_b: Vec<u8>,
    },
    /// A frame of the lossless screen stream, for `openuu_screen::Received`.
    Screen(Vec<u8>),
    RequestKeyframe,
    Nack(Vec<u16>),
}

/// Convert the 90 kHz RTP clock into a monotonic presentation timeline.
#[derive(Default)]
pub struct RtpClock {
    previous: Option<u32>,
    elapsed_ticks: i128,
}

/// Frames are tens of milliseconds apart; a multi-second jump in the RTP
/// timestamp is a capture-clock discontinuity (sleep/wake, timebase mixups
/// in the refeed path), not media time. Treating it as elapsed media time
/// would shift every later presentation timestamp hours into the future.
const MAX_FRAME_STEP_TICKS: i32 = 2 * 90_000;

impl RtpClock {
    pub fn pts_us(&mut self, timestamp: u32) -> i64 {
        if let Some(previous) = self.previous {
            // A normal u32 wrap is positive in the signed half-range. If the
            // sender's clock jumps backward, keep the timeline monotonic.
            // Discontinuities beyond any plausible frame gap are clamped:
            // playback pacing must not inherit capture-clock jumps.
            let delta = (timestamp.wrapping_sub(previous) as i32).clamp(1, MAX_FRAME_STEP_TICKS);
            self.elapsed_ticks += i128::from(delta);
        }
        self.previous = Some(timestamp);
        (self.elapsed_ticks * 1_000_000 / 90_000).min(i128::from(i64::MAX)) as i64
    }
}

const IDLE_PLI_INTERVAL: Duration = Duration::from_secs(5);
/// How far waiting for a second request's answer may stretch the reorder window.
const SECOND_REQUEST_WAIT: Duration = Duration::from_millis(600);

pub struct VideoReceiver {
    buffer: JitterBuffer,
    gate: KeyframeGate,
    nacks: Nacks,
    /// The reorder window on a short path; a long round trip widens it.
    window: Duration,
    /// Timestamp of the newest frame seen to carry part of a keyframe.
    keyframe: Option<u32>,
    needs_parameters: bool,
    /// The host sends the lossless stream too.
    screen_seen: bool,
    /// The newest packet was one of it.
    screen_last: bool,
    last_activity: Option<Instant>,
    annex_b_scratch: Vec<u8>,
}

impl VideoReceiver {
    pub fn new(config: JitterConfig) -> Self {
        Self {
            window: config.frame_timeout,
            buffer: JitterBuffer::new(config),
            gate: KeyframeGate::default(),
            nacks: Nacks::default(),
            keyframe: None,
            needs_parameters: false,
            screen_seen: false,
            screen_last: false,
            last_activity: None,
            annex_b_scratch: Vec::new(),
        }
    }

    /// A renderer that has shown nothing has no SPS/PPS yet. The keyframe a session starts with
    /// brings them, so unlike [`Self::decoder_lost`] this asks for nothing.
    pub fn await_parameters(&mut self) {
        self.needs_parameters = true;
    }

    /// A new or reset renderer has no cached SPS/PPS. Treat a frame missed by
    /// the view like transport loss, sharing its PLI timer even during silence.
    pub fn decoder_lost(&mut self, now: Instant) -> bool {
        self.needs_parameters = true;
        self.gate.on_loss(now).request_keyframe
    }

    pub(crate) fn recycle_frame(&mut self, mut annex_b: Vec<u8>) {
        annex_b.clear();
        if annex_b.capacity() > self.annex_b_scratch.capacity()
            && annex_b.capacity() <= self.buffer.max_bytes()
        {
            self.annex_b_scratch = annex_b;
        }
    }

    fn observe_activity(&mut self, now: Instant) {
        self.last_activity = Some(self.last_activity.map_or(now, |last| last.max(now)));
    }

    pub fn push(&mut self, packet: RtpIn, now: Instant) -> Vec<VideoEvent> {
        // The repair of a frame already dropped still tells how long the path is.
        if self.nacks.answered(packet.sequence_number, now) {
            self.follow_round_trip();
        }
        let timestamp = packet.timestamp;
        let part_of_keyframe = is_keyframe_packet(&packet.payload);
        self.screen_last = openuu_screen::rtp::is_screen(&packet.payload);
        self.screen_seen |= self.screen_last;
        let progress = self.buffer.last_progress();
        let verdicts = self.buffer.push(packet, now);
        if self.buffer.last_progress() != progress || !verdicts.is_empty() {
            self.observe_activity(now);
        }
        if part_of_keyframe && self.buffer.holds(timestamp) {
            self.keyframe = Some(timestamp);
        }
        let mut events = self.handle(verdicts, now);
        self.ask_again(&mut events, now);
        events
    }

    fn follow_round_trip(&mut self) {
        let Some(rtt) = self.nacks.round_trip() else {
            return;
        };
        let margin = Duration::from_millis(50);
        // The second request goes after 1.25 round trips and is answered one later. A path too
        // long for that still gets the time one answer takes.
        let repair = (rtt * 5 / 2 + margin)
            .min(SECOND_REQUEST_WAIT)
            .max(rtt * 3 / 2 + margin);
        self.buffer.set_frame_timeout(self.window.max(repair));
        self.gate.set_interval(DEFAULT_PLI_INTERVAL.max(rtt * 2));
    }

    /// A decoder that waits for a keyframe can use nothing else, so only one is worth repairing.
    /// A lossless frame always is, and what is missing may be part of one.
    fn repairs(&self) -> bool {
        self.gate.is_synced() || self.gate.is_keyframe_arriving() || self.screen_seen
    }

    /// Whether a keyframe is asked for until it comes. Not while lossless frames come instead: the
    /// host then sends no IDR, and an older one starts the lossless stream over on every request.
    fn awaits_keyframe(&self) -> bool {
        !self.gate.is_synced() && !self.screen_last
    }

    fn ask_again(&mut self, events: &mut Vec<VideoEvent>, now: Instant) {
        if !self.repairs() {
            return;
        }
        let due = self.nacks.due(self.buffer.missing(), now);
        if !due.is_empty() {
            events.push(VideoEvent::Nack(due));
        }
    }

    pub fn poll(&mut self, now: Instant) -> Vec<VideoEvent> {
        let verdicts = self.buffer.poll(now);
        if !verdicts.is_empty() {
            self.observe_activity(now);
        }
        let mut events = self.handle(verdicts, now);
        self.ask_again(&mut events, now);
        if self.awaits_keyframe() && self.gate.poll(now) {
            events.push(VideoEvent::RequestKeyframe);
        } else if self.idle_deadline().is_some_and(|deadline| now >= deadline) {
            // A completely lost last frame leaves no sequence gap to see.
            // Probe even if stale packets keep arriving without new frames.
            self.observe_activity(now);
            if self.gate.request(now) {
                events.push(VideoEvent::RequestKeyframe);
            }
        }
        events
    }

    fn idle_deadline(&self) -> Option<Instant> {
        if self.awaits_keyframe() {
            return None;
        }
        let last = self.last_activity?;
        Some(last + IDLE_PLI_INTERVAL)
    }

    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        [
            self.buffer.next_deadline(),
            self.awaits_keyframe()
                .then(|| self.gate.next_deadline(now))
                .flatten(),
            self.idle_deadline(),
            self.repairs()
                .then(|| self.nacks.next_deadline(self.buffer.missing()))
                .flatten(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn handle(&mut self, verdicts: Vec<FrameVerdict>, now: Instant) -> Vec<VideoEvent> {
        let arriving = self.keyframe.is_some_and(|ts| self.buffer.holds(ts));
        self.gate.set_keyframe_arriving(arriving);
        let mut events = Vec::new();
        for verdict in verdicts {
            match verdict {
                FrameVerdict::Complete(frame)
                    if frame
                        .packets
                        .first()
                        .is_some_and(|p| openuu_screen::rtp::is_screen(p)) =>
                {
                    self.screen(frame, &mut events);
                }
                FrameVerdict::Complete(frame) => {
                    match ValidatedAccessUnit::parse(&frame.packets) {
                        Ok(access_unit)
                            if (!frame.head_anchored || self.needs_parameters)
                                && !access_unit.self_contained_idr() =>
                        {
                            // Missing frame boundaries and fresh decoders both
                            // require an independently decodable access unit.
                            Self::lose(&mut self.gate, &mut events, now);
                        }
                        Ok(access_unit) if !self.gate.is_synced() && !access_unit.is_idr() => {
                            if self.gate.on_frame(false, now).request_keyframe {
                                events.push(VideoEvent::RequestKeyframe);
                            }
                        }
                        Ok(access_unit) => {
                            let mut annex_b = std::mem::take(&mut self.annex_b_scratch);
                            match access_unit.write_annexb(&mut annex_b) {
                                Ok(()) => {
                                    let decision = self.gate.on_frame(access_unit.is_idr(), now);
                                    if decision.request_keyframe {
                                        events.push(VideoEvent::RequestKeyframe);
                                    }
                                    if decision.action == GateAction::Decode {
                                        self.needs_parameters = false;
                                        events.push(VideoEvent::Frame {
                                            timestamp: frame.timestamp,
                                            annex_b,
                                        });
                                    } else {
                                        self.recycle_frame(annex_b);
                                    }
                                }
                                Err(_) => {
                                    self.recycle_frame(annex_b);
                                    Self::lose(&mut self.gate, &mut events, now);
                                }
                            }
                        }
                        Err(_) => {
                            Self::lose(&mut self.gate, &mut events, now);
                        }
                    }
                    self.buffer.recycle_packets(frame.packets);
                }
                // What the lossless stream loses is no loss to H.264.
                FrameVerdict::Dropped {
                    packet: Some(packet),
                    ..
                } if openuu_screen::rtp::is_screen(&packet) => {}
                FrameVerdict::Dropped { .. } => {
                    // A predictive H.264 decoder must not receive further
                    // inter frames after any loss until an IDR restores its
                    // reference state (RFC 6184 / RFC 4585 PLI).
                    Self::lose(&mut self.gate, &mut events, now);
                }
            }
        }
        events
    }

    /// The lossless stream keeps clear of the gate: its own numbers tell what it lacks. But what
    /// was lost whole before a frame of it may have been H.264, whose next frame then has to stand
    /// alone. It is asked for once video goes on.
    fn screen(&mut self, frame: CompletedFrame, events: &mut Vec<VideoEvent>) {
        self.needs_parameters |= !frame.head_anchored;
        events.extend(openuu_screen::rtp::assemble(&frame.packets).map(VideoEvent::Screen));
        self.buffer.recycle_packets(frame.packets);
    }

    /// Record a loss in the gate and translate its rate-limited answer into
    /// the keyframe request event the client sends as RTCP PLI.
    fn lose(gate: &mut KeyframeGate, events: &mut Vec<VideoEvent>, now: Instant) {
        if gate.on_loss(now).request_keyframe {
            events.push(VideoEvent::RequestKeyframe);
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use rand::{RngCore as _, SeedableRng as _, rngs::StdRng};

    use super::*;

    fn take_frame(events: Vec<VideoEvent>) -> Vec<u8> {
        events
            .into_iter()
            .find_map(|event| match event {
                VideoEvent::Frame { annex_b, .. } => Some(annex_b),
                _ => None,
            })
            .expect("expected a decoded frame")
    }

    #[test]
    fn frame_storage_is_reused_without_changing_output() {
        let now = Instant::now();
        let mut receiver = VideoReceiver::new(JitterConfig::default());
        let packet = |sequence_number, timestamp, payload: &'static [u8]| RtpIn {
            sequence_number,
            timestamp,
            marker: true,
            payload: Bytes::from_static(payload),
        };
        receiver.push(packet(100, 100, &[0x61, 1, 2]), now);
        // The unanchored bootstrap establishes the sequence cursor; anchored
        // frames afterwards emit at push time without waiting.
        receiver.poll(now + Duration::from_millis(150));
        let first = take_frame(receiver.push(
            packet(101, 200, &[0x65, 1, 2]),
            now + Duration::from_millis(160),
        ));
        assert_eq!(first, [0, 0, 0, 1, 0x65, 1, 2]);
        let storage = first.as_ptr();
        receiver.recycle_frame(first);

        let second = take_frame(receiver.push(
            packet(102, 300, &[0x61, 3, 4]),
            now + Duration::from_millis(170),
        ));
        assert_eq!(second, [0, 0, 0, 1, 0x61, 3, 4]);
        assert_eq!(second.as_ptr(), storage);
    }

    /// SPS, PPS and an IDR slice in one packet: a keyframe that stands alone.
    const KEYFRAME: &[u8] = &[
        0x78, 0, 5, 0x67, 0x42, 0xe0, 0x1f, 0x80, 0, 4, 0x68, 0xce, 0x3c, 0x80, 0, 2, 0x65, 0xb8,
    ];
    /// Parts of a larger one.
    const KEYFRAME_START: &[u8] = &[0x7c, 0x85, 0xb8];
    const KEYFRAME_MIDDLE: &[u8] = &[0x7c, 0x05, 1];
    const KEYFRAME_END: &[u8] = &[0x7c, 0x45, 2];
    /// A frame that builds on the one before it.
    const INTER: &[u8] = &[0x61, 3, 4];

    /// Lossless frames, each a change to all of a small picture; the first starts the stream.
    fn lossless_frames(count: u64) -> Vec<Vec<u8>> {
        let mut encoder = openuu_screen::Encoder::new(8, 4);
        (0..count)
            .map(|step| {
                let mut noise = [0; 8 * 4 * 4];
                StdRng::seed_from_u64(step).fill_bytes(&mut noise);
                let frame = encoder.encode(&noise, 8 * 4, usize::MAX);
                frame.expect("each picture differs").data.to_vec()
            })
            .collect()
    }

    /// The host's track, which carries video and lossless frames in one row.
    #[derive(Default)]
    struct Track {
        sequence_number: u16,
        timestamp: u32,
    }

    impl Track {
        fn frame(&mut self, payloads: Vec<Vec<u8>>) -> Vec<RtpIn> {
            self.timestamp += 3000;
            let count = payloads.len();
            let packet = |(index, payload)| {
                self.sequence_number += 1;
                RtpIn {
                    sequence_number: self.sequence_number,
                    timestamp: self.timestamp,
                    marker: index + 1 == count,
                    payload: Bytes::from(payload),
                }
            };
            payloads.into_iter().enumerate().map(packet).collect()
        }

        fn video(&mut self, payloads: &[&[u8]]) -> Vec<RtpIn> {
            self.frame(payloads.iter().map(|payload| payload.to_vec()).collect())
        }

        /// A lossless frame in three packets.
        fn screen(&mut self, frame: &[u8]) -> Vec<RtpIn> {
            let packets = self.frame(openuu_screen::rtp::payloads(frame, 50).collect());
            assert_eq!(packets.len(), 3);
            packets
        }
    }

    /// A receiver driven as the client drives it, and what came out of it.
    struct Viewer {
        receiver: VideoReceiver,
        start: Instant,
        now: Instant,
        video: Vec<Vec<u8>>,
        screen: Vec<Vec<u8>>,
        keyframes_asked: usize,
        nacks: Vec<u16>,
    }

    impl Viewer {
        fn new() -> Self {
            let start = Instant::now();
            Self {
                receiver: VideoReceiver::new(JitterConfig::default()),
                start,
                now: start,
                video: Vec::new(),
                screen: Vec::new(),
                keyframes_asked: 0,
                nacks: Vec::new(),
            }
        }

        fn record(&mut self, events: Vec<VideoEvent>) {
            for event in events {
                match event {
                    VideoEvent::Frame { annex_b, .. } => self.video.push(annex_b),
                    VideoEvent::Screen(frame) => self.screen.push(frame),
                    VideoEvent::RequestKeyframe => self.keyframes_asked += 1,
                    VideoEvent::Nack(asked) => self.nacks.extend(asked),
                }
            }
        }

        /// Runs the receiver's timers up to `at` ms.
        fn wait(&mut self, at: u64) {
            let until = self.start + Duration::from_millis(at);
            for _ in 0..1000 {
                let due = self.receiver.next_deadline(self.now);
                let Some(due) = due.filter(|&due| due <= until) else {
                    self.now = until;
                    return;
                };
                self.now = self.now.max(due);
                let events = self.receiver.poll(self.now);
                self.record(events);
            }
            panic!("the timers never rest");
        }

        fn feed(&mut self, packets: Vec<RtpIn>, at: u64) {
            if self.start + Duration::from_millis(at) > self.now {
                self.wait(at);
            }
            for packet in packets {
                let events = self.receiver.push(packet, self.now);
                self.record(events);
            }
        }
    }

    #[test]
    fn a_lossless_frame_is_passed_on_while_the_gate_waits_for_a_keyframe() {
        let frames = lossless_frames(3);
        let (mut track, mut viewer) = (Track::default(), Viewer::new());
        // No video ever came.
        viewer.feed(track.screen(&frames[0]), 0);
        viewer.feed(track.screen(&frames[1]), 200);
        assert_eq!(viewer.screen, frames[..2]);
        // Nor does a decoder that failed keep it back.
        viewer.receiver.decoder_lost(viewer.now);
        viewer.feed(track.screen(&frames[2]), 300);
        assert_eq!(viewer.screen, frames);
        assert!(viewer.video.is_empty());
    }

    #[test]
    fn a_lossless_frame_is_repaired_while_the_gate_waits_for_a_keyframe() {
        let frames = lossless_frames(2);
        let (mut track, mut viewer) = (Track::default(), Viewer::new());
        for (frame, at) in frames.iter().zip([0, 1000]) {
            let mut packets = track.screen(frame);
            let lost = packets.remove(1);
            viewer.feed(packets, at);
            assert_eq!(viewer.nacks, [lost.sequence_number]);
            viewer.nacks.clear();
            viewer.feed(vec![lost], at + 60);
        }
        assert_eq!(viewer.screen, frames);
    }

    #[test]
    fn a_lossless_refresh_does_not_stand_in_for_a_lost_keyframe() {
        let (mut track, mut viewer) = (Track::default(), Viewer::new());
        viewer.feed(track.video(&[KEYFRAME]), 0);
        viewer.wait(150);
        assert_eq!(viewer.video.len(), 1);

        let mut keyframe = track.video(&[KEYFRAME_START, KEYFRAME_MIDDLE, KEYFRAME_END]);
        keyframe.remove(1);
        viewer.feed(keyframe, 1000);
        let refresh = lossless_frames(1);
        let mut arriving = track.screen(&refresh[0]);
        let last = arriving.split_off(2);
        viewer.feed(arriving, 1010);
        // The keyframe is given up, and another asked for although a refresh is arriving.
        viewer.wait(1150);
        assert_eq!(viewer.keyframes_asked, 1);
        viewer.feed(last, 1155);
        assert_eq!(viewer.screen, refresh);
        for at in [1170, 1190] {
            viewer.feed(track.video(&[INTER]), at);
        }
        assert_eq!(viewer.video.len(), 1, "video went on without its keyframe");
        viewer.feed(track.video(&[KEYFRAME]), 1300);
        viewer.feed(track.video(&[INTER]), 1320);
        assert_eq!(viewer.video.len(), 3);
    }

    #[test]
    fn video_lost_whole_before_a_lossless_frame_goes_on_from_a_keyframe() {
        let frames = lossless_frames(2);
        let (mut track, mut viewer) = (Track::default(), Viewer::new());
        viewer.feed(track.video(&[KEYFRAME]), 0);
        viewer.feed(track.screen(&frames[0]), 200);
        let _lost = track.video(&[INTER]);
        viewer.feed(track.screen(&frames[1]), 300);
        // The lossless picture is the newest: nothing is asked for on account of older video.
        viewer.wait(4000);
        assert_eq!(viewer.screen, frames);
        assert_eq!(viewer.keyframes_asked, 0);

        // It is asked for once video goes on, which builds on what was lost.
        viewer.feed(track.video(&[INTER]), 4010);
        assert_eq!(viewer.keyframes_asked, 1);
        assert_eq!(viewer.video.len(), 1, "video went on past a lost frame");
        viewer.feed(track.video(&[KEYFRAME]), 4100);
        viewer.feed(track.video(&[INTER]), 4120);
        assert_eq!(viewer.video.len(), 3);
    }

    #[test]
    fn no_keyframe_is_asked_for_by_the_clock_while_lossless_frames_come() {
        let frames = lossless_frames(6);
        let (mut track, mut viewer) = (Track::default(), Viewer::new());
        // A page that fits the first lossless frame needs no video, and a still one is repeated
        // every two seconds.
        for (frame, at) in frames.iter().zip([0, 2000, 4000, 6000, 8000, 10_000]) {
            viewer.feed(track.screen(frame), at);
        }
        assert_eq!(viewer.screen, frames);
        assert_eq!(viewer.keyframes_asked, 0);
        // Silence is still looked into.
        viewer.wait(15_000);
        assert_eq!(viewer.keyframes_asked, 1);
        // Video that starts without its keyframe asks for one until it is there.
        viewer.feed(track.video(&[INTER]), 16_000);
        viewer.wait(16_600);
        assert_eq!(viewer.keyframes_asked, 3);
        viewer.feed(track.video(&[KEYFRAME]), 16_700);
        viewer.wait(18_000);
        assert_eq!((viewer.video.len(), viewer.keyframes_asked), (1, 3));
    }

    #[test]
    fn a_lossless_frame_given_up_on_is_no_loss_to_video() {
        let frames = lossless_frames(1);
        for (lost, goes_on) in [(0, false), (1, true), (2, false)] {
            let (mut track, mut viewer) = (Track::default(), Viewer::new());
            viewer.feed(track.video(&[KEYFRAME]), 0);
            let mut packets = track.screen(&frames[0]);
            let late = packets.remove(lost);
            viewer.feed(packets, 1000);
            viewer.wait(1200);
            // Its repair comes too late.
            viewer.feed(vec![late], 1210);
            viewer.wait(3000);
            assert!(viewer.screen.is_empty());
            assert_eq!(viewer.keyframes_asked, 0, "without packet {lost}");

            // At either end of the frame a frame of video may be missing too.
            viewer.feed(track.video(&[INTER]), 3010);
            viewer.wait(3200);
            assert_eq!(viewer.video.len() == 2, goes_on, "without packet {lost}");
            assert_eq!(viewer.keyframes_asked == 0, goes_on);
        }
    }

    #[test]
    fn oversized_frame_buffers_are_dropped_when_recycled() {
        let now = Instant::now();
        let config = JitterConfig {
            max_bytes: 128,
            ..JitterConfig::default()
        };
        let mut receiver = VideoReceiver::new(config);
        let packet = |sequence_number, timestamp, payload: Bytes| RtpIn {
            sequence_number,
            timestamp,
            marker: true,
            payload,
        };
        receiver.push(packet(100, 100, Bytes::from_static(&[0x61, 1, 2])), now);
        receiver.poll(now + Duration::from_millis(150));
        // A STAP-A of many IDR NALs expands to Annex-B output larger than
        // the input cap: the scratch buffer must not be retained at that size.
        let mut stap = vec![0x78];
        for index in 0..30u8 {
            stap.extend_from_slice(&[0, 2, 0x65, index]);
        }
        let stap_len = stap.len();
        let first = take_frame(receiver.push(
            packet(101, 200, Bytes::copy_from_slice(&stap)),
            now + Duration::from_millis(160),
        ));
        assert_eq!(first.len(), 30 * (4 + 2));
        assert!(first.capacity() > 128);
        assert!(stap_len <= 128);
        let storage = first.as_ptr();
        receiver.recycle_frame(first);

        let second = take_frame(receiver.push(
            packet(102, 300, Bytes::from_static(&[0x61, 3, 4])),
            now + Duration::from_millis(170),
        ));
        assert_eq!(second, [0, 0, 0, 1, 0x61, 3, 4]);
        assert_ne!(second.as_ptr(), storage);
    }
}
