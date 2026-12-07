use std::time::{Duration, Instant};

use bytes::Bytes;

use super::h264::assemble_annexb;
use super::keygate::{GateAction, KeyframeGate};
use super::{DropReason, FrameVerdict, JitterBuffer, JitterConfig, RtpIn};

fn packet(seq: u16, ts: u32, marker: bool, data: &'static [u8]) -> RtpIn {
    RtpIn {
        sequence_number: seq,
        timestamp: ts,
        marker,
        payload: Bytes::from_static(data),
    }
}

fn ms(start: Instant, n: u64) -> Instant {
    start + Duration::from_millis(n)
}

fn anchored(seq: u16, now: Instant) -> JitterBuffer {
    let mut buffer = JitterBuffer::new(JitterConfig::default());
    assert!(
        buffer
            .push(packet(seq, 100, true, b"bootstrap"), now)
            .is_empty()
    );
    assert!(matches!(
        buffer.poll(ms(now, 50)).as_slice(),
        [FrameVerdict::Dropped {
            reason: DropReason::Incomplete,
            ..
        }]
    ));
    buffer
}

fn complete(verdicts: Vec<FrameVerdict>) -> Vec<(u32, Vec<u8>)> {
    verdicts
        .into_iter()
        .filter_map(|v| match v {
            FrameVerdict::Complete(frame) => Some((frame.timestamp, frame.packets.concat())),
            FrameVerdict::Dropped { .. } => None,
        })
        .collect()
}

#[test]
fn reordered_packets_are_assembled_in_sequence_order() {
    let now = Instant::now();
    let mut buffer = anchored(99, now);
    buffer.push(packet(102, 200, true, b"c"), ms(now, 60));
    buffer.push(packet(100, 200, false, b"a"), ms(now, 65));
    buffer.push(packet(101, 200, false, b"b"), ms(now, 70));
    assert!(buffer.poll(ms(now, 109)).is_empty());
    assert_eq!(
        complete(buffer.poll(ms(now, 110))),
        vec![(200, b"abc".to_vec())]
    );
}

#[test]
fn reordered_frames_are_emitted_in_sequence_order() {
    let now = Instant::now();
    let mut buffer = anchored(99, now);
    buffer.push(packet(102, 300, true, b"b"), ms(now, 60));
    buffer.push(packet(100, 200, false, b"x"), ms(now, 65));
    buffer.push(packet(101, 200, true, b"a"), ms(now, 70));
    let mut got = complete(buffer.poll(ms(now, 115)));
    got.extend(complete(buffer.poll(ms(now, 120))));
    assert_eq!(got, vec![(200, b"xa".to_vec()), (300, b"b".to_vec())]);
}

#[test]
fn interior_or_head_loss_drops_the_whole_frame() {
    let now = Instant::now();
    let mut buffer = anchored(99, now);
    buffer.push(packet(100, 200, false, b"a"), ms(now, 60));
    buffer.push(packet(102, 200, true, b"c"), ms(now, 61));
    assert!(matches!(
        buffer.poll(ms(now, 110)).as_slice(),
        [FrameVerdict::Dropped { .. }]
    ));
    // Missing head packet 103 must also discard the frame, not emit a suffix.
    buffer.push(packet(104, 300, true, b"head lost"), ms(now, 120));
    assert!(matches!(
        buffer.poll(ms(now, 170)).as_slice(),
        [FrameVerdict::Dropped { .. }]
    ));
    buffer.push(packet(105, 400, true, b"next"), ms(now, 180));
    assert_eq!(
        complete(buffer.poll(ms(now, 230))),
        vec![(400, b"next".to_vec())]
    );
}

#[test]
fn a_wholly_lost_frame_closes_the_next_unknown_boundary() {
    let now = Instant::now();
    let mut buffer = anchored(99, now);
    buffer.push(packet(102, 300, true, b"unknown head"), ms(now, 60));
    assert!(matches!(
        buffer.poll(ms(now, 110)).as_slice(),
        [FrameVerdict::Dropped { .. }]
    ));
    buffer.push(packet(103, 400, true, b"anchored"), ms(now, 120));
    assert_eq!(
        complete(buffer.poll(ms(now, 170))),
        vec![(400, b"anchored".to_vec())]
    );
}

#[test]
fn timestamp_transition_can_close_a_frame_without_marker() {
    let now = Instant::now();
    let mut buffer = anchored(99, now);
    buffer.push(packet(100, 200, false, b"a"), ms(now, 60));
    buffer.push(packet(101, 300, true, b"b"), ms(now, 70));
    assert_eq!(
        complete(buffer.poll(ms(now, 110))),
        vec![(200, b"a".to_vec())]
    );
    assert_eq!(
        complete(buffer.poll(ms(now, 120))),
        vec![(300, b"b".to_vec())]
    );
}

#[test]
fn missing_marker_with_cross_frame_reordering_uses_adjacent_timestamp() {
    let now = Instant::now();
    let mut buffer = anchored(99, now);
    buffer.push(packet(102, 300, true, b"b"), ms(now, 60));
    buffer.push(packet(101, 200, false, b"y"), ms(now, 65));
    buffer.push(packet(100, 200, false, b"x"), ms(now, 70));
    assert_eq!(
        complete(buffer.poll(ms(now, 115))),
        vec![(200, b"xy".to_vec()), (300, b"b".to_vec())]
    );
}

#[test]
fn timeout_drops_missing_tail_even_in_silence() {
    let now = Instant::now();
    let mut buffer = anchored(99, now);
    buffer.push(packet(100, 200, false, b"partial"), ms(now, 60));
    assert!(matches!(
        buffer.poll(ms(now, 110)).as_slice(),
        [FrameVerdict::Dropped { .. }]
    ));
    // Without the missing tail, the next frame's start is unknown too.
    buffer.push(packet(102, 300, true, b"unknown"), ms(now, 120));
    assert!(matches!(
        buffer.poll(ms(now, 170)).as_slice(),
        [FrameVerdict::Dropped { .. }]
    ));
}

#[test]
fn duplicates_and_late_packets_cannot_reopen_frames() {
    let now = Instant::now();
    let mut buffer = anchored(99, now);
    buffer.push(packet(100, 200, true, b"one"), ms(now, 60));
    buffer.push(packet(100, 200, true, b"duplicate"), ms(now, 61));
    assert_eq!(
        complete(buffer.poll(ms(now, 110))),
        vec![(200, b"one".to_vec())]
    );
    assert!(
        buffer
            .push(packet(100, 200, true, b"late"), ms(now, 120))
            .is_empty()
    );
    assert!(buffer.next_deadline().is_none());
}

#[test]
fn sequence_wrap_and_timestamp_jumps_preserve_order() {
    let now = Instant::now();
    let mut buffer = anchored(65533, now);
    buffer.push(packet(0, 10, true, b"c"), ms(now, 60));
    buffer.push(packet(65534, 10, false, b"a"), ms(now, 61));
    buffer.push(packet(65535, 10, false, b"b"), ms(now, 62));
    assert_eq!(
        complete(buffer.poll(ms(now, 110))),
        vec![(10, b"abc".to_vec())]
    );
    buffer.push(packet(1, u32::MAX - 4, true, b"jump"), ms(now, 120));
    assert_eq!(
        complete(buffer.poll(ms(now, 170))),
        vec![(u32::MAX - 4, b"jump".to_vec())]
    );
    buffer.push(packet(2, 5, true, b"wrap"), ms(now, 180));
    assert_eq!(
        complete(buffer.poll(ms(now, 230))),
        vec![(5, b"wrap".to_vec())]
    );
}

#[test]
fn premature_marker_does_not_create_a_false_boundary() {
    let now = Instant::now();
    let mut buffer = anchored(99, now);
    buffer.push(packet(100, 200, true, b"early marker"), ms(now, 60));
    buffer.push(packet(101, 200, false, b"tail missing"), ms(now, 61));
    assert!(matches!(
        buffer.poll(ms(now, 110)).as_slice(),
        [FrameVerdict::Dropped { .. }]
    ));
    buffer.push(packet(102, 300, true, b"unverified"), ms(now, 120));
    assert!(matches!(
        buffer.poll(ms(now, 170)).as_slice(),
        [FrameVerdict::Dropped { .. }]
    ));
}

#[test]
fn interleaved_timestamps_are_dropped_without_panicking() {
    let now = Instant::now();
    let mut buffer = anchored(99, now);
    buffer.push(packet(100, 200, false, b"a"), ms(now, 60));
    buffer.push(packet(101, 300, true, b"b"), ms(now, 61));
    buffer.push(packet(102, 200, true, b"c"), ms(now, 62));
    let verdicts = buffer.poll(ms(now, 120));
    assert!(
        verdicts
            .iter()
            .any(|v| matches!(v, FrameVerdict::Dropped { .. }))
    );
    assert!(complete(verdicts).is_empty());
    assert!(buffer.next_deadline().is_none());
}

#[test]
fn sequence_restart_and_large_jump_recover() {
    for seq in [10u16, 40_000] {
        let now = Instant::now();
        let mut buffer = anchored(1000, now);
        assert!(
            buffer
                .push(packet(seq, 200, false, b"a"), ms(now, 60))
                .is_empty()
        );
        assert!(
            buffer
                .push(packet(seq + 1, 200, false, b"b"), ms(now, 61))
                .is_empty()
        );
        let reset = buffer.push(packet(seq + 2, 200, true, b"c"), ms(now, 62));
        assert!(
            reset
                .iter()
                .any(|v| matches!(v, FrameVerdict::Dropped { .. }))
        );
        // The first frame in the new epoch has an unknown head.
        assert!(matches!(
            buffer.poll(ms(now, 112)).as_slice(),
            [FrameVerdict::Dropped { .. }]
        ));
        buffer.push(packet(seq + 3, 300, true, b"new"), ms(now, 120));
        assert_eq!(
            complete(buffer.poll(ms(now, 170))),
            vec![(300, b"new".to_vec())]
        );
    }
}

#[test]
fn overflow_discards_pending_packets_and_unanchors() {
    let now = Instant::now();
    let config = JitterConfig {
        max_bytes: 3,
        ..JitterConfig::default()
    };
    let mut buffer = JitterBuffer::new(config);
    let events = buffer.push(packet(1, 200, false, b"long"), now);
    assert!(matches!(
        events.as_slice(),
        [FrameVerdict::Dropped {
            reason: DropReason::Overflow,
            ..
        }]
    ));
    assert!(buffer.next_deadline().is_none());
}

#[test]
fn gate_retries_pli_during_silence_and_stops_after_idr() {
    let now = Instant::now();
    let mut gate = KeyframeGate::default();
    assert!(gate.poll(now));
    assert!(!gate.poll(ms(now, 499)));
    assert!(gate.poll(ms(now, 500)));
    assert_eq!(gate.on_frame(true, ms(now, 510)).action, GateAction::Decode);
    assert!(!gate.poll(ms(now, 1010)));
    assert!(gate.on_loss(ms(now, 1100)).request_keyframe);
    assert!(gate.poll(ms(now, 1600)));
}

#[test]
fn h264_rejects_incomplete_fu_and_malformed_stap_without_panicking() {
    let b = |slice: &'static [u8]| Bytes::from_static(slice);
    let start = b(&[0x7c, 0x85, 0xaa]);
    let middle = b(&[0x7c, 0x05, 0xbb]);
    let end = b(&[0x7c, 0x45, 0xcc]);
    assert!(assemble_annexb(&[start.clone(), middle.clone()]).is_err());
    assert!(assemble_annexb(&[middle.clone(), end.clone()]).is_err());
    assert!(assemble_annexb(&[start.clone(), b(&[0x7c, 0x41, 0xdd])]).is_err());
    assert!(assemble_annexb(&[b(&[24, 0, 2, 0x67, 0, 0])]).is_err());
    assert!(assemble_annexb(&[b(&[24, 0, 3, 0xe5, 1, 2])]).is_err());
    let (annex_b, idr) = assemble_annexb(&[start, middle, end]).unwrap();
    assert!(idr);
    assert_eq!(annex_b, [0, 0, 0, 1, 0x65, 0xaa, 0xbb, 0xcc]);
}
