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
}

impl Harness {
    fn new() -> Self {
        Self {
            receiver: VideoReceiver::new(JitterConfig {
                frame_timeout: Duration::from_millis(50),
                ..JitterConfig::default()
            }),
            decoded: Vec::new(),
            plis: 0,
        }
    }

    fn record(&mut self, events: Vec<VideoEvent>) {
        for event in events {
            match event {
                VideoEvent::Frame { timestamp, annex_b } => self.decoded.push((timestamp, annex_b)),
                VideoEvent::RequestKeyframe => self.plis += 1,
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
