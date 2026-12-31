//! In-memory RTP streams drive the same receiver used by the track handler.

use std::time::{Duration, Instant};

use bytes::Bytes;
use openuu_nsh_ext::jbuf::{JitterConfig, RtpIn};
use openuu_nsh_ext::video_receiver::{RtpClock, VideoEvent, VideoReceiver};
use rand::{Rng as _, SeedableRng as _, rngs::StdRng};
use webrtc::rtp::codecs::h264::H264Payloader;
use webrtc::rtp::packetizer::Payloader as _;

fn time(start: Instant, ms: u64) -> Instant {
    start + Duration::from_millis(ms)
}

fn frame(id: u8, key: bool, size: usize) -> Vec<u8> {
    let mut bytes = vec![0, 0, 0, 1, if key { 0x65 } else { 0x61 }];
    if key {
        // A valid minimal IDR slice header: first_mb_in_slice=0, I-slice,
        // pps_id=0 — required for self-contained validation of unanchored IDR.
        bytes.extend(std::iter::repeat_n(0xb8, size));
    } else {
        bytes.extend(std::iter::repeat_n(id + 16, size));
    }
    bytes
}

fn keyframe_with_parameters(id: u8) -> Vec<u8> {
    // SPS: profile/constraint/level bytes, then ue(seq_parameter_set_id=0)
    // encoded as a leading 1 bit — the parameter-chain validation requires
    // the ids to parse, not just the NAL types to be present.
    let mut bytes = vec![0, 0, 0, 1, 0x67, 0x42, 0xe0, 0x1f, 0x80];
    // PPS: ue(pic_parameter_set_id=0), ue(seq_parameter_set_id=0), rest filler.
    bytes.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80]);
    bytes.extend_from_slice(&frame(id, true, 3000));
    bytes
}

struct Encoder {
    payloader: H264Payloader,
    seq: u16,
    timestamp: u32,
}

impl Encoder {
    fn new(seq: u16) -> Self {
        Self {
            payloader: H264Payloader::default(),
            seq,
            timestamp: 1000,
        }
    }

    fn encode(&mut self, data: &[u8]) -> Vec<RtpIn> {
        let payloads = self
            .payloader
            .payload(1180, &Bytes::copy_from_slice(data))
            .unwrap();
        let count = payloads.len();
        let timestamp = self.timestamp;
        self.timestamp = self.timestamp.wrapping_add(3000);
        payloads
            .into_iter()
            .enumerate()
            .map(|(index, payload)| {
                let packet = RtpIn {
                    sequence_number: self.seq,
                    timestamp,
                    marker: index + 1 == count,
                    payload,
                };
                self.seq = self.seq.wrapping_add(1);
                packet
            })
            .collect()
    }
}

struct Harness {
    receiver: VideoReceiver,
    decoded: Vec<(u32, Vec<u8>)>,
    plis: usize,
    /// Sequence numbers asked for again, in order.
    nacks: Vec<u16>,
}

impl Harness {
    fn new() -> Self {
        Self::with(JitterConfig {
            frame_timeout: Duration::from_millis(50),
            ..JitterConfig::default()
        })
    }

    fn with(config: JitterConfig) -> Self {
        Self {
            receiver: VideoReceiver::new(config),
            decoded: Vec::new(),
            plis: 0,
            nacks: Vec::new(),
        }
    }

    fn record(&mut self, events: Vec<VideoEvent>) {
        for event in events {
            match event {
                VideoEvent::Frame { timestamp, annex_b } => self.decoded.push((timestamp, annex_b)),
                VideoEvent::RequestKeyframe => self.plis += 1,
                VideoEvent::Nack(asked) => self.nacks.extend(asked),
                VideoEvent::Screen(_) => panic!("an H.264 stream gave a screen frame"),
            }
        }
    }

    fn push(&mut self, packet: RtpIn, now: Instant) {
        let events = self.receiver.push(packet, now);
        self.record(events);
    }

    fn poll(&mut self, now: Instant) {
        let events = self.receiver.poll(now);
        self.record(events);
    }

    fn feed(&mut self, packets: Vec<RtpIn>, now: Instant) {
        for packet in packets {
            self.push(packet, now);
        }
    }
}

fn bootstrap(receiver: &mut Harness, encoder: &mut Encoder, now: Instant) {
    // The first observed frame establishes a boundary; its head is unknown.
    receiver.feed(encoder.encode(&frame(0, false, 10)), now);
    receiver.poll(time(now, 50));
    assert!(receiver.decoded.is_empty());
    assert_eq!(receiver.plis, 1);
}

#[test]
fn presentation_times_follow_rtp_clock_and_wrap() {
    let mut clock = RtpClock::default();
    assert_eq!(clock.pts_us(u32::MAX - 1000), 0);
    assert_eq!(clock.pts_us(1999), 33_333);
    assert!(
        clock.pts_us(1000) > 33_333,
        "backward jumps remain monotonic"
    );
}

#[test]
fn presentation_times_clamp_capture_clock_discontinuities() {
    let mut clock = RtpClock::default();
    assert_eq!(clock.pts_us(1_000_000), 0);
    // A multi-hour forward jump — the capture clock restarting or mixing
    // time bases — must not become media time: the timeline advances by the
    // clamped two-second step instead.
    let jumped = clock.pts_us(1_000_000 + 90_000 * 3_600 * 5);
    assert_eq!(jumped, 2_000_000);
    // Normal frame spacing afterwards continues from the clamped timeline.
    let next = clock.pts_us(1_000_000 + 90_000 * 3_600 * 5 + 3000);
    assert_eq!(next, 2_000_000 + 33_333);
}

#[test]
fn clean_cold_start_decodes_the_first_idr() {
    let now = Instant::now();
    let mut encoder = Encoder::new(100);
    let mut receiver = Harness::new();
    let key = keyframe_with_parameters(1);
    let inter = frame(2, false, 300);
    receiver.feed(encoder.encode(&key), now);
    receiver.feed(encoder.encode(&inter), time(now, 40));
    receiver.poll(time(now, 100));
    assert_eq!(
        receiver.decoded.iter().map(|(_, b)| b).collect::<Vec<_>>(),
        vec![&key, &inter]
    );
    assert_eq!(receiver.plis, 0);
}

#[test]
fn a_new_decoder_waits_for_parameters_and_retries_after_a_missed_delivery() {
    let now = Instant::now();
    let mut encoder = Encoder::new(100);
    let mut receiver = Harness::new();
    bootstrap(&mut receiver, &mut encoder, now);
    // A clean RTP boundary alone does not initialize a fresh Mac renderer.
    assert!(!receiver.receiver.decoder_lost(time(now, 55)));
    receiver.feed(encoder.encode(&frame(1, true, 100)), time(now, 60));
    receiver.feed(encoder.encode(&frame(2, false, 80)), time(now, 80));
    assert!(
        receiver.decoded.is_empty(),
        "slices reached a fresh decoder without SPS/PPS"
    );
    receiver.poll(time(now, 550));
    assert_eq!(receiver.plis, 2);
    let key = keyframe_with_parameters(3);
    receiver.feed(encoder.encode(&key), time(now, 560));
    // The complete IDR reached RTP but the native view had not mounted.
    assert_eq!(receiver.decoded.pop().unwrap().1, key);
    assert!(!receiver.receiver.decoder_lost(time(now, 561)));
    receiver.feed(encoder.encode(&frame(3, false, 100)), time(now, 565));
    receiver.feed(encoder.encode(&frame(3, true, 100)), time(now, 570));
    assert!(receiver.decoded.is_empty());
    receiver.poll(time(now, 1049));
    assert_eq!(receiver.plis, 2);
    receiver.poll(time(now, 1050));
    assert_eq!(receiver.plis, 3);
    receiver.feed(encoder.encode(&key), time(now, 1060));
    assert_eq!(receiver.decoded.pop().unwrap().1, key);
    let inter = frame(4, false, 200);
    receiver.feed(encoder.encode(&inter), time(now, 1080));
    assert_eq!(receiver.decoded.pop().unwrap().1, inter);
    receiver.poll(time(now, 1550));
    assert_eq!(receiver.plis, 3);
}

#[test]
fn reordered_frames_roundtrip_and_wrap_sequence_numbers() {
    let now = Instant::now();
    let mut encoder = Encoder::new(65532);
    let mut receiver = Harness::new();
    bootstrap(&mut receiver, &mut encoder, now);
    let key = frame(1, true, 3500);
    let inter = frame(2, false, 2200);
    let mut a = encoder.encode(&key);
    let b = encoder.encode(&inter);
    // The next frame arrives before the previous frame's packets.
    receiver.feed(b, time(now, 60));
    a.reverse();
    receiver.feed(a, time(now, 65));
    receiver.poll(time(now, 115));
    assert_eq!(
        receiver.decoded.iter().map(|(_, b)| b).collect::<Vec<_>>(),
        vec![&key, &inter]
    );
}

#[test]
fn damaged_frame_and_following_inter_frames_are_never_decoded() {
    let now = Instant::now();
    let mut encoder = Encoder::new(100);
    let mut receiver = Harness::new();
    bootstrap(&mut receiver, &mut encoder, now);
    let key = frame(1, true, 3000);
    receiver.feed(encoder.encode(&key), time(now, 60));
    receiver.poll(time(now, 110));

    let mut damaged = encoder.encode(&frame(2, false, 4000));
    assert!(damaged.len() >= 3);
    damaged.remove(1);
    receiver.feed(damaged, time(now, 700));
    receiver.feed(encoder.encode(&frame(3, false, 400)), time(now, 710));
    receiver.poll(time(now, 760));
    assert_eq!(receiver.decoded.len(), 1);
    assert!(receiver.plis >= 2, "loss must cause PLI after the interval");

    let recovery = frame(4, true, 3000);
    let following = frame(5, false, 400);
    receiver.feed(encoder.encode(&recovery), time(now, 800));
    receiver.feed(encoder.encode(&following), time(now, 810));
    receiver.poll(time(now, 860));
    assert_eq!(
        receiver.decoded.iter().map(|(_, b)| b).collect::<Vec<_>>(),
        vec![&key, &recovery, &following]
    );
}

#[test]
fn unsynced_frames_wait_for_a_valid_idr() {
    let now = Instant::now();
    let mut encoder = Encoder::new(1);
    let mut receiver = Harness::new();
    bootstrap(&mut receiver, &mut encoder, now);

    receiver.feed(encoder.encode(&frame(1, false, 30)), time(now, 600));
    receiver.poll(time(now, 650));
    assert!(receiver.decoded.is_empty());
    assert_eq!(receiver.plis, 2);

    let mut malformed = encoder.encode(&frame(2, false, 30));
    malformed[0].payload = Bytes::from_static(&[0x78, 0]);
    receiver.feed(malformed, time(now, 660));
    receiver.poll(time(now, 710));
    assert!(receiver.decoded.is_empty());
    assert_eq!(receiver.plis, 2);

    let recovery = keyframe_with_parameters(3);
    receiver.feed(encoder.encode(&recovery), time(now, 720));
    receiver.poll(time(now, 770));
    assert_eq!(receiver.decoded.len(), 1);
    assert_eq!(receiver.decoded[0].1, recovery);
}

#[test]
fn missing_parameter_set_packet_drops_idr_until_next_recovery() {
    let now = Instant::now();
    let mut encoder = Encoder::new(1);
    let mut receiver = Harness::new();
    bootstrap(&mut receiver, &mut encoder, now);
    let first = keyframe_with_parameters(1);
    receiver.feed(encoder.encode(&first), time(now, 60));
    receiver.poll(time(now, 110));
    assert_eq!(receiver.decoded[0].1, first);

    let mut damaged = encoder.encode(&keyframe_with_parameters(2));
    assert_eq!(damaged[0].payload[0] & 0x1f, 24, "SPS/PPS use STAP-A");
    damaged.remove(0);
    receiver.feed(damaged, time(now, 200));
    receiver.poll(time(now, 250));
    receiver.feed(encoder.encode(&frame(3, false, 100)), time(now, 260));
    receiver.poll(time(now, 310));
    assert_eq!(receiver.decoded.len(), 1);

    let recovery = keyframe_with_parameters(4);
    receiver.feed(encoder.encode(&recovery), time(now, 320));
    receiver.poll(time(now, 370));
    assert_eq!(receiver.decoded[1].1, recovery);
}

#[test]
fn tail_loss_during_silence_retries_pli_until_recovery() {
    let now = Instant::now();
    let mut encoder = Encoder::new(1);
    let mut receiver = Harness::new();
    bootstrap(&mut receiver, &mut encoder, now);
    receiver.feed(encoder.encode(&frame(1, true, 300)), time(now, 60));
    receiver.poll(time(now, 110));
    let mut damaged = encoder.encode(&frame(2, false, 3000));
    assert!(damaged.pop().unwrap().marker);
    receiver.feed(damaged, time(now, 700));
    receiver.poll(time(now, 750));
    assert_eq!(receiver.decoded.len(), 1);
    let count = receiver.plis;
    receiver.poll(time(now, 1250));
    assert_eq!(receiver.plis, count + 1);
    assert!(receiver.receiver.next_deadline(time(now, 1250)).is_some());

    // The missing tail makes the next IDR's head unprovable. Discard that
    // IDR, retry the PLI, and decode the following anchored IDR.
    receiver.feed(encoder.encode(&frame(3, true, 300)), time(now, 1300));
    receiver.poll(time(now, 1350));
    assert_eq!(receiver.decoded.len(), 1);
    receiver.poll(time(now, 1750));
    assert_eq!(receiver.plis, count + 2);
    let recovered = frame(4, true, 300);
    receiver.feed(encoder.encode(&recovered), time(now, 1760));
    receiver.poll(time(now, 1810));
    assert_eq!(receiver.decoded[1].1, recovered);
}

#[test]
fn long_silence_sends_rate_limited_keyframe_probes() {
    let now = Instant::now();
    let mut encoder = Encoder::new(1);
    let mut receiver = Harness::new();
    bootstrap(&mut receiver, &mut encoder, now);
    // The anchored frame resolves at push time, so stream activity — and the
    // five-second idle probe deadline — is anchored to its arrival at 60 ms.
    receiver.feed(encoder.encode(&frame(1, true, 30)), time(now, 60));
    receiver.poll(time(now, 110));
    let initial = receiver.plis;
    receiver.poll(time(now, 5059));
    assert_eq!(receiver.plis, initial);
    receiver.poll(time(now, 5060));
    assert_eq!(receiver.plis, initial + 1);
    receiver.poll(time(now, 6000));
    assert_eq!(receiver.plis, initial + 1);
    receiver.poll(time(now, 10060));
    assert_eq!(receiver.plis, initial + 2);
}

#[test]
fn duplicate_packets_do_not_hide_a_frame_freeze() {
    let now = Instant::now();
    let mut encoder = Encoder::new(1);
    let mut receiver = Harness::new();
    bootstrap(&mut receiver, &mut encoder, now);
    let key = encoder.encode(&frame(1, true, 30));
    let duplicate = key[0].clone();
    receiver.feed(key, time(now, 60));
    receiver.poll(time(now, 110));
    let initial = receiver.plis;

    for at in [1000, 2000, 3000, 4000, 5000] {
        receiver.push(duplicate.clone(), time(now, at));
    }
    receiver.poll(time(now, 5110));
    assert_eq!(receiver.plis, initial + 1);
}

#[test]
fn idle_probe_and_loss_share_pli_rate_limit() {
    let now = Instant::now();
    let mut encoder = Encoder::new(1);
    let mut receiver = Harness::new();
    bootstrap(&mut receiver, &mut encoder, now);
    receiver.feed(encoder.encode(&frame(1, true, 30)), time(now, 60));
    receiver.poll(time(now, 110));
    receiver.poll(time(now, 5110));
    let count = receiver.plis;
    let mut damaged = encoder.encode(&frame(2, false, 3000));
    damaged.pop();
    receiver.feed(damaged, time(now, 5111));
    receiver.poll(time(now, 5161));
    assert_eq!(
        receiver.plis, count,
        "loss must respect the preceding idle PLI"
    );
    receiver.poll(time(now, 5610));
    assert_eq!(receiver.plis, count + 1);
}

#[test]
fn whole_frame_loss_cannot_leak_an_inter_frame_to_the_decoder() {
    let now = Instant::now();
    let mut encoder = Encoder::new(1);
    let mut receiver = Harness::new();
    bootstrap(&mut receiver, &mut encoder, now);
    let key = frame(1, true, 30);
    receiver.feed(encoder.encode(&key), time(now, 60));
    receiver.poll(time(now, 110));
    let _lost = encoder.encode(&frame(2, false, 30));
    receiver.feed(encoder.encode(&frame(3, false, 30)), time(now, 200));
    receiver.feed(encoder.encode(&frame(4, false, 30)), time(now, 210));
    receiver.poll(time(now, 260));
    assert_eq!(receiver.decoded.len(), 1);
    let recovery = frame(5, true, 30);
    receiver.feed(encoder.encode(&recovery), time(now, 300));
    receiver.poll(time(now, 350));
    assert_eq!(
        receiver.decoded.iter().map(|(_, b)| b).collect::<Vec<_>>(),
        vec![&key, &recovery]
    );
}

#[test]
fn seeded_loss_reorder_and_duplicates_never_corrupt_decoder_input() {
    for seed in 0..12 {
        let now = Instant::now();
        let mut rng = StdRng::seed_from_u64(seed);
        let mut encoder = Encoder::new(rng.r#gen());
        let mut receiver = Harness::new();
        bootstrap(&mut receiver, &mut encoder, now);
        let mut originals = Vec::new();
        let mut wire = Vec::new();
        for index in 0..40u8 {
            let key = index % 8 == 0;
            let original = frame(index + 1, key, 400 + usize::from(index) * 50);
            for packet in encoder.encode(&original) {
                if rng.r#gen::<f64>() < 0.06 {
                    continue;
                }
                let at = 100 + u64::from(index) * 33 + rng.gen_range(0..=40);
                if rng.r#gen::<f64>() < 0.03 {
                    wire.push((at + 1, packet.clone()));
                }
                wire.push((at, packet));
            }
            originals.push((key, original));
        }
        wire.sort_by_key(|(at, _)| *at);
        for (at, packet) in wire {
            receiver.push(packet, time(now, at));
        }
        receiver.poll(time(now, 2000));
        let mut previous = None;
        for (_, decoded) in &receiver.decoded {
            let pos = originals
                .iter()
                .position(|(_, data)| data == decoded)
                .unwrap_or_else(|| panic!("seed {seed}: decoder received corrupt bytes"));
            if let Some(last) = previous {
                assert!(pos > last, "seed {seed}: decoded out of order");
                if pos != last + 1 {
                    assert!(
                        originals[pos].0,
                        "seed {seed}: decoded an inter frame after loss"
                    );
                }
            } else {
                assert!(originals[pos].0, "seed {seed}: first output must be IDR");
            }
            previous = Some(pos);
        }
    }
}

#[test]
fn seeded_reordering_without_loss_preserves_every_frame() {
    for seed in 20..25 {
        let now = Instant::now();
        let mut rng = StdRng::seed_from_u64(seed);
        let mut encoder = Encoder::new(rng.r#gen());
        let mut receiver = Harness::new();
        bootstrap(&mut receiver, &mut encoder, now);
        let mut wire = Vec::new();
        let mut expected = Vec::new();
        for index in 0..30u8 {
            let data = frame(index + 1, index == 0, 2300);
            for packet in encoder.encode(&data) {
                let at = 100 + u64::from(index) * 33 + rng.gen_range(0..=40);
                wire.push((at, packet));
            }
            expected.push(data);
        }
        wire.sort_by_key(|(at, _)| *at);
        for (at, packet) in wire {
            receiver.push(packet, time(now, at));
        }
        receiver.poll(time(now, 2000));
        assert_eq!(
            receiver
                .decoded
                .into_iter()
                .map(|(_, b)| b)
                .collect::<Vec<_>>(),
            expected,
            "seed {seed}"
        );
    }
}

#[test]
fn a_keyframe_still_arriving_is_not_requested_again() {
    let now = Instant::now();
    let mut encoder = Encoder::new(100);
    let mut receiver = Harness::with(JitterConfig::default());
    receiver.feed(encoder.encode(&frame(0, false, 10)), now);
    receiver.poll(time(now, 150));
    assert_eq!(receiver.plis, 1);

    // A large IDR on a slow link: one packet every 100 ms, the timers running in between.
    let mut key = keyframe_with_parameters(1);
    key.extend_from_slice(&frame(1, true, 40_000));
    let packets = encoder.encode(&key);
    assert!(packets.len() > 30);
    let mut at = 600;
    for packet in packets {
        receiver.push(packet, time(now, at));
        receiver.poll(time(now, at + 90));
        at += 100;
    }
    assert_eq!(receiver.plis, 1, "asked again while the keyframe arrived");
    assert_eq!(receiver.decoded.len(), 1);
    assert_eq!(receiver.decoded[0].1, key);
}

#[test]
fn a_keyframe_that_stops_arriving_is_requested_again() {
    let now = Instant::now();
    let mut encoder = Encoder::new(100);
    let mut receiver = Harness::with(JitterConfig::default());
    receiver.feed(encoder.encode(&frame(0, false, 10)), now);
    receiver.poll(time(now, 150));

    let mut packets = encoder.encode(&keyframe_with_parameters(1));
    packets.pop();
    receiver.feed(packets, time(now, 800));
    receiver.poll(time(now, 949));
    assert_eq!(receiver.plis, 1);
    receiver.poll(time(now, 950));
    assert_eq!(receiver.plis, 2);
}

#[test]
fn keyframe_requests_wait_two_round_trips() {
    let now = Instant::now();
    let mut encoder = Encoder::new(100);
    let mut receiver = timed_path(now, &mut encoder, 400);
    let mut packets = encoder.encode(&frame(4, false, 3000));
    packets.remove(1);
    receiver.feed(packets, time(now, 1000));
    // Dropped at the end of the widened window, 1.5 round trips and 50 ms.
    receiver.poll(time(now, 1649));
    assert_eq!(receiver.plis, 0);
    receiver.poll(time(now, 1650));
    assert_eq!(receiver.plis, 1);
    receiver.poll(time(now, 2449));
    assert_eq!(receiver.plis, 1);
    receiver.poll(time(now, 2450));
    assert_eq!(receiver.plis, 2);
}

/// A receiver with the production window that has timed its path at `round_trip` ms: a packet
/// was lost and came only that long after it was asked for. A second keyframe resyncs, well
/// before the tests' own packets at 1000 ms.
fn timed_path(now: Instant, encoder: &mut Encoder, round_trip: u64) -> Harness {
    let mut receiver = Harness::with(JitterConfig::default());
    receiver.feed(encoder.encode(&keyframe_with_parameters(1)), now);
    receiver.poll(time(now, 150));
    let mut damaged = encoder.encode(&frame(2, false, 3000));
    let lost = damaged.remove(1);
    receiver.feed(damaged, time(now, 200));
    assert_eq!(receiver.nacks, [lost.sequence_number], "asked at once");
    receiver.poll(time(now, 360));
    receiver.push(lost, time(now, 200 + round_trip));
    receiver.feed(
        encoder.encode(&keyframe_with_parameters(3)),
        time(now, 210 + round_trip),
    );
    assert_eq!(receiver.decoded.len(), 2);
    receiver.decoded.clear();
    receiver.nacks.clear();
    receiver.plis = 0;
    receiver
}

#[test]
fn a_retransmission_on_a_long_path_repairs_the_frame() {
    let now = Instant::now();
    let mut encoder = Encoder::new(100);
    let mut receiver = timed_path(now, &mut encoder, 300);

    let inter = frame(4, false, 3000);
    let mut packets = encoder.encode(&inter);
    let lost = packets.remove(1);
    receiver.feed(packets, time(now, 1000));
    for at in [1150, 1250] {
        receiver.poll(time(now, at));
    }
    assert_eq!(
        receiver.nacks,
        [lost.sequence_number],
        "asked once per round trip"
    );
    receiver.push(lost, time(now, 1300));
    assert_eq!(receiver.plis, 0);
    assert_eq!(receiver.decoded[0].1, inter);
}

#[test]
fn packets_that_are_merely_out_of_order_do_not_time_the_path() {
    let now = Instant::now();
    let mut encoder = Encoder::new(100);
    let mut receiver = timed_path(now, &mut encoder, 300);
    for at in 0..20 {
        let mut packets = encoder.encode(&frame(4, false, 3000));
        packets.swap(1, 2);
        receiver.feed(packets, time(now, 600 + at * 16));
    }
    let inter = frame(5, false, 3000);
    let mut packets = encoder.encode(&inter);
    let lost = packets.remove(1);
    receiver.feed(packets, time(now, 1000));
    receiver.push(lost, time(now, 1300));
    assert_eq!(receiver.plis, 0);
    assert_eq!(receiver.decoded.last().unwrap().1, inter);
}

#[test]
fn a_dropped_frame_is_no_longer_asked_for() {
    let now = Instant::now();
    let mut encoder = Encoder::new(100);
    let mut receiver = timed_path(now, &mut encoder, 200);

    let mut packets = encoder.encode(&frame(4, false, 4000));
    assert_eq!(packets.len(), 4);
    let lost = packets.remove(1).sequence_number;
    receiver.feed(packets, time(now, 1000));
    receiver.poll(time(now, 1249));
    assert_eq!(receiver.nacks, [lost]);
    // Asked again after a round trip, then given up together with its frame at 1550.
    receiver.poll(time(now, 1250));
    assert_eq!(receiver.nacks, [lost, lost]);
    receiver.poll(time(now, 1550));
    assert_eq!(receiver.plis, 1);
    receiver.feed(encoder.encode(&frame(5, false, 100)), time(now, 1600));
    receiver.poll(time(now, 1800));
    receiver.poll(time(now, 2100));
    assert_eq!(receiver.nacks, [lost, lost]);
}

#[test]
fn a_dropped_frame_is_given_up_although_the_next_one_waits() {
    let now = Instant::now();
    let mut encoder = Encoder::new(100);
    let mut receiver = timed_path(now, &mut encoder, 200);

    let head = encoder.encode(&frame(4, false, 4000));
    receiver.feed(head[..2].to_vec(), time(now, 1000));
    let next = encoder.encode(&frame(5, false, 2000));
    receiver.feed(next, time(now, 1280));
    let tail = [head[2].sequence_number, head[3].sequence_number];
    assert_eq!(receiver.nacks, tail);
    receiver.poll(time(now, 1550));
    receiver.poll(time(now, 1730));
    assert_eq!(receiver.nacks, tail, "asked for a frame that was dropped");
}

#[test]
fn the_late_tail_of_a_dropped_frame_is_not_asked_for() {
    let now = Instant::now();
    let mut encoder = Encoder::new(100);
    let mut receiver = timed_path(now, &mut encoder, 200);

    let slow = encoder.encode(&frame(4, false, 4000));
    receiver.feed(slow[..2].to_vec(), time(now, 1000));
    receiver.poll(time(now, 1550));
    assert_eq!(receiver.plis, 1);
    receiver.push(slow[3].clone(), time(now, 1600));
    receiver.feed(encoder.encode(&frame(5, false, 100)), time(now, 1610));
    assert!(receiver.nacks.is_empty(), "{:?}", receiver.nacks);
}

#[test]
fn while_the_decoder_waits_only_a_keyframe_is_repaired() {
    let now = Instant::now();
    let mut encoder = Encoder::new(100);
    let mut receiver = timed_path(now, &mut encoder, 200);
    let mut packets = encoder.encode(&frame(4, false, 3000));
    packets.remove(1);
    receiver.feed(packets, time(now, 1000));
    receiver.poll(time(now, 1550));
    assert_eq!(receiver.plis, 1);
    receiver.nacks.clear();

    // Its successors are of no use, so neither are their lost packets.
    let mut next = encoder.encode(&frame(5, false, 3000));
    next.remove(1);
    receiver.feed(next, time(now, 1560));
    receiver.poll(time(now, 2100));
    assert!(receiver.nacks.is_empty(), "{:?}", receiver.nacks);

    let key = keyframe_with_parameters(6);
    let mut packets = encoder.encode(&key);
    let lost = packets.remove(1);
    receiver.feed(packets, time(now, 2200));
    assert_eq!(receiver.nacks, [lost.sequence_number]);
    receiver.push(lost, time(now, 2400));
    assert_eq!(receiver.decoded.len(), 1);
    assert_eq!(receiver.decoded[0].1, key);
}

#[test]
fn one_slow_repair_does_not_stretch_the_window() {
    let now = Instant::now();
    let mut encoder = Encoder::new(100);
    let mut receiver = timed_path(now, &mut encoder, 300);
    // As when a first request is lost: the repair comes much later than the path needs.
    let mut packets = encoder.encode(&frame(4, false, 3000));
    let late = packets.remove(1);
    receiver.feed(packets, time(now, 1000));
    receiver.push(late, time(now, 1900));
    receiver.feed(
        encoder.encode(&keyframe_with_parameters(5)),
        time(now, 1910),
    );
    receiver.plis = 0;

    let mut packets = encoder.encode(&frame(6, false, 3000));
    packets.remove(1);
    receiver.feed(packets, time(now, 2100));
    receiver.poll(time(now, 2700));
    assert_eq!(receiver.plis, 1, "the window grew with one slow repair");
}

#[test]
fn an_outage_is_left_to_a_keyframe() {
    let now = Instant::now();
    let mut encoder = Encoder::new(100);
    let mut receiver = timed_path(now, &mut encoder, 200);

    encoder.seq += 1000;
    let mut packets = encoder.encode(&frame(4, false, 3000));
    let lost = packets.remove(1);
    receiver.feed(packets, time(now, 1000));
    assert_eq!(receiver.nacks, [lost.sequence_number], "replayed an outage");
    receiver.poll(time(now, 1550));
    assert_eq!(receiver.plis, 1);
}

#[test]
fn a_second_request_can_still_repair_the_frame() {
    let now = Instant::now();
    let mut encoder = Encoder::new(100);
    let mut receiver = timed_path(now, &mut encoder, 200);
    let inter = frame(4, false, 3000);
    let mut packets = encoder.encode(&inter);
    let lost = packets.remove(1);
    receiver.feed(packets, time(now, 1000));
    // The first repair is lost too: asked again 1.25 round trips later, answered one after that.
    receiver.poll(time(now, 1250));
    assert_eq!(receiver.nacks, [lost.sequence_number; 2]);
    receiver.push(lost, time(now, 1450));
    assert_eq!(receiver.plis, 0);
    assert_eq!(receiver.decoded[0].1, inter);
}

#[test]
fn the_wait_for_a_second_request_has_a_ceiling() {
    let now = Instant::now();
    let mut encoder = Encoder::new(100);
    let mut receiver = timed_path(now, &mut encoder, 300);
    let mut packets = encoder.encode(&frame(4, false, 3000));
    packets.remove(1);
    receiver.feed(packets, time(now, 1000));
    receiver.poll(time(now, 1599));
    assert_eq!(receiver.plis, 0);
    receiver.poll(time(now, 1600));
    assert_eq!(receiver.plis, 1);
}

#[test]
fn a_lost_packet_is_asked_for_a_few_times_at_most() {
    let now = Instant::now();
    let mut encoder = Encoder::new(100);
    let mut receiver = Harness::with(JitterConfig::default());
    // A keyframe that takes seconds to arrive, one packet of it lost.
    let mut key = keyframe_with_parameters(1);
    key.extend_from_slice(&frame(1, true, 40_000));
    let mut packets = encoder.encode(&key);
    let lost = packets.remove(1).sequence_number;
    let mut at = 0;
    for packet in packets {
        receiver.push(packet, time(now, at));
        receiver.poll(time(now, at + 90));
        at += 100;
    }
    assert_eq!(receiver.nacks, [lost; 4]);
    // No wake-up is left over for the packet that is no longer asked for.
    let after = time(now, at);
    let next = receiver.receiver.next_deadline(after);
    assert!(next.is_none_or(|next| next > after), "{next:?}");
}

#[test]
fn the_tail_of_a_dropped_frame_is_asked_for_only_once() {
    let now = Instant::now();
    let mut encoder = Encoder::new(100);
    let mut receiver = timed_path(now, &mut encoder, 200);

    let mut slow = encoder.encode(&frame(4, false, 4000));
    let tail = slow.split_off(2);
    receiver.feed(slow, time(now, 1000));
    receiver.poll(time(now, 1550));
    assert_eq!(receiver.plis, 1);
    // The screen stood still since, so what comes next is the keyframe asked for.
    let key = keyframe_with_parameters(5);
    let mut packets = encoder.encode(&key);
    let rest = packets.split_off(1);
    receiver.feed(packets, time(now, 1800));
    let wanted: Vec<u16> = tail.iter().map(|packet| packet.sequence_number).collect();
    assert_eq!(receiver.nacks, wanted);
    // The repairs come, too late for their frame.
    receiver.feed(tail, time(now, 2000));
    receiver.feed(rest, time(now, 2010));
    receiver.poll(time(now, 2600));
    assert_eq!(receiver.nacks, wanted, "asked for again");
    assert_eq!(receiver.decoded[0].1, key);
}

#[test]
fn a_new_viewer_waits_for_the_first_keyframe_without_asking() {
    let now = Instant::now();
    let mut encoder = Encoder::new(100);
    let mut receiver = Harness::with(JitterConfig::default());
    receiver.receiver.await_parameters();
    let key = keyframe_with_parameters(1);
    receiver.feed(encoder.encode(&key), now);
    receiver.poll(time(now, 150));
    assert_eq!(receiver.plis, 0);
    assert_eq!(receiver.decoded[0].1, key);

    // Joining in the middle of the stream still asks for one.
    let mut late = Harness::with(JitterConfig::default());
    late.receiver.await_parameters();
    late.feed(encoder.encode(&frame(2, true, 100)), now);
    late.poll(time(now, 150));
    assert_eq!(late.plis, 1);
    assert!(late.decoded.is_empty());
}
