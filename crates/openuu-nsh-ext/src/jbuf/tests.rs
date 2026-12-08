use std::time::{Duration, Instant};

use bytes::Bytes;

use super::h264::assemble_annexb;
use super::keygate::{GateAction, KeyframeGate};
use super::{DropReason, FrameVerdict, JitterBuffer, JitterConfig, RtpIn};

fn test_config() -> JitterConfig {
    JitterConfig {
        frame_timeout: Duration::from_millis(50),
        ..JitterConfig::default()
    }
}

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
    let mut buffer = JitterBuffer::new(test_config());
    assert!(
        buffer
            .push(packet(seq, 100, true, b"bootstrap"), now)
            .is_empty()
    );
    // The first observed frame is structurally complete but unanchored;
    // resolving it still establishes the sequence cursor for later frames.
    assert!(matches!(
        buffer.poll(ms(now, 50)).as_slice(),
        [FrameVerdict::Complete(frame)] if !frame.head_anchored
    ));
    buffer
}

fn anchored_default(seq: u16, now: Instant) -> JitterBuffer {
    let mut buffer = JitterBuffer::new(JitterConfig::default());
    assert!(
        buffer
            .push(packet(seq, 100, true, b"bootstrap"), now)
            .is_empty()
    );
    assert!(matches!(
        buffer.poll(ms(now, 150)).as_slice(),
        [FrameVerdict::Complete(frame)] if !frame.head_anchored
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
fn frames_spanning_beyond_fifty_milliseconds_complete_with_default_window() {
    let now = Instant::now();
    let mut buffer = anchored_default(99, now);
    buffer.push(packet(100, 200, false, b"a"), ms(now, 60));
    buffer.push(packet(101, 200, false, b"b"), ms(now, 100));
    buffer.push(packet(102, 200, true, b"c"), ms(now, 140));
    assert_eq!(
        complete(buffer.poll(ms(now, 290))),
        vec![(200, b"abc".to_vec())]
    );
}

#[test]
fn retransmission_after_nack_round_trip_is_adopted_with_default_window() {
    let now = Instant::now();
    let mut buffer = anchored_default(99, now);
    buffer.push(packet(100, 200, false, b"a"), ms(now, 60));
    buffer.push(packet(102, 200, true, b"c"), ms(now, 61));
    // A retransmission of the missing middle packet arrives after a 100 ms
    // NACK tick plus 20 ms of propagation.
    buffer.push(packet(101, 200, false, b"b"), ms(now, 180));
    assert!(buffer.poll(ms(now, 270)).is_empty());
    assert_eq!(
        complete(buffer.poll(ms(now, 330))),
        vec![(200, b"abc".to_vec())]
    );
}

#[test]
fn reordered_packets_are_assembled_in_sequence_order() {
    let now = Instant::now();
    let mut buffer = anchored(99, now);
    buffer.push(packet(102, 200, true, b"c"), ms(now, 60));
    buffer.push(packet(100, 200, false, b"a"), ms(now, 65));
    buffer.push(packet(101, 200, false, b"b"), ms(now, 70));
    assert!(buffer.poll(ms(now, 119)).is_empty());
    assert_eq!(
        complete(buffer.poll(ms(now, 120))),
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
    let mut got = complete(buffer.poll(ms(now, 110)));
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
        buffer.poll(ms(now, 111)).as_slice(),
        [FrameVerdict::Dropped { .. }]
    ));
    // Missing head packet 103: the frame's head is unprovable; jbuf surfaces
    // it as unanchored and the codec layer must reject the fragment.
    buffer.push(packet(104, 300, true, b"head lost"), ms(now, 120));
    assert!(matches!(
        buffer.poll(ms(now, 170)).as_slice(),
        [FrameVerdict::Complete(frame)] if !frame.head_anchored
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
        [FrameVerdict::Complete(frame)] if !frame.head_anchored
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
        complete(buffer.poll(ms(now, 120))),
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
    // Without the missing tail, the next frame's start is unknown too: the
    // codec layer decides whether the content is a self-contained keyframe.
    buffer.push(packet(102, 300, true, b"unknown"), ms(now, 120));
    assert!(matches!(
        buffer.poll(ms(now, 170)).as_slice(),
        [FrameVerdict::Complete(frame)] if !frame.head_anchored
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
        complete(buffer.poll(ms(now, 112))),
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
        buffer.poll(ms(now, 111)).as_slice(),
        [FrameVerdict::Dropped { .. }]
    ));
    buffer.push(packet(102, 300, true, b"unverified"), ms(now, 120));
    assert!(matches!(
        buffer.poll(ms(now, 170)).as_slice(),
        [FrameVerdict::Complete(frame)] if !frame.head_anchored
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
fn many_buffered_frames_preserve_order_and_bytes() {
    let now = Instant::now();
    let mut buffer = anchored(99, now);
    let mut seq = 100u16;
    let mut expected = Vec::new();
    for index in 0..64u32 {
        let timestamp = 200 + index;
        for packet_index in 0..128 {
            buffer.push(
                packet(seq, timestamp, packet_index == 127, b"x"),
                ms(now, 60),
            );
            seq = seq.wrapping_add(1);
        }
        expected.push((timestamp, vec![b'x'; 128]));
    }
    assert_eq!(complete(buffer.poll(ms(now, 110))), expected);
}

#[test]
fn completed_packet_storage_can_be_reused() {
    let now = Instant::now();
    let mut buffer = anchored(99, now);
    buffer.push(packet(100, 200, true, b"first"), ms(now, 60));
    let FrameVerdict::Complete(first) = buffer.poll(ms(now, 110)).pop().unwrap() else {
        panic!("expected a complete frame");
    };
    assert_eq!(first.packets.concat(), b"first");
    let storage = first.packets.as_ptr();
    buffer.recycle_packets(first.packets);

    buffer.push(packet(101, 300, true, b"second"), ms(now, 120));
    let FrameVerdict::Complete(second) = buffer.poll(ms(now, 170)).pop().unwrap() else {
        panic!("expected a complete frame");
    };
    assert_eq!(second.packets.concat(), b"second");
    assert_eq!(second.packets.as_ptr(), storage);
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
            [FrameVerdict::Complete(frame)] if !frame.head_anchored
        ));
        buffer.push(packet(seq + 3, 300, true, b"new"), ms(now, 120));
        assert_eq!(
            complete(buffer.poll(ms(now, 170))),
            vec![(300, b"new".to_vec())]
        );
    }
}

#[test]
fn sequence_and_timestamp_restart_after_stall_recovers() {
    let now = Instant::now();
    let mut buffer = JitterBuffer::new(test_config());
    buffer.push(packet(1000, 900_000, true, b"old"), now);
    buffer.poll(ms(now, 50));

    assert!(
        buffer
            .push(packet(10, 3000, false, b"a"), ms(now, 5060))
            .is_empty()
    );
    assert!(
        buffer
            .push(packet(11, 3000, true, b"b"), ms(now, 5061))
            .is_empty()
    );
    let reset = buffer.push(packet(12, 6000, true, b"c"), ms(now, 5093));
    assert!(matches!(
        reset.as_slice(),
        [FrameVerdict::Dropped {
            reason: DropReason::StreamReset,
            ..
        }]
    ));
    assert!(matches!(
        buffer.poll(ms(now, 5143)).as_slice(),
        [FrameVerdict::Complete(frame)] if !frame.head_anchored
    ));
    buffer.push(packet(13, 9000, true, b"new"), ms(now, 5150));
    assert_eq!(
        complete(buffer.poll(ms(now, 5200))),
        vec![(9000, b"new".to_vec())]
    );
}

#[test]
fn restart_candidates_cannot_anchor_each_other() {
    let now = Instant::now();
    let mut buffer = anchored(1000, now);
    buffer.push(packet(10, 200, true, b"old-frame"), ms(now, 60));
    buffer.push(packet(11, 300, false, b"head"), ms(now, 61));
    let reset = buffer.push(packet(12, 300, true, b"tail"), ms(now, 62));
    assert!(matches!(
        reset.as_slice(),
        [FrameVerdict::Dropped {
            reason: DropReason::StreamReset,
            ..
        }]
    ));
    buffer.push(packet(10, 200, true, b"late"), ms(now, 65));
    assert!(matches!(
        buffer.poll(ms(now, 112)).as_slice(),
        [FrameVerdict::Complete(frame)] if !frame.head_anchored
    ));
}

#[test]
fn restart_can_reuse_a_recent_timestamp_after_stall() {
    let now = Instant::now();
    let mut buffer = anchored(1000, now);
    buffer.push(packet(10, 100, false, b"a"), ms(now, 5060));
    buffer.push(packet(11, 100, true, b"b"), ms(now, 5061));
    let reset = buffer.push(packet(12, 50, true, b"c"), ms(now, 5093));
    assert!(matches!(
        reset.as_slice(),
        [FrameVerdict::Dropped {
            reason: DropReason::StreamReset,
            ..
        }]
    ));
    assert!(matches!(
        buffer.poll(ms(now, 5143)).as_slice(),
        [FrameVerdict::Complete(frame)] if !frame.head_anchored
    ));
}

#[test]
fn out_of_order_old_head_cannot_form_a_partial_frame() {
    let now = Instant::now();
    let mut buffer = anchored(100, now);
    buffer.push(packet(101, 200, true, b"tail"), ms(now, 60));
    buffer.push(packet(100, 200, false, b"head"), ms(now, 61));
    assert!(matches!(
        buffer.poll(ms(now, 110)).as_slice(),
        [FrameVerdict::Complete(frame)] if !frame.head_anchored
    ));
    buffer.push(packet(102, 300, true, b"after"), ms(now, 120));
    assert_eq!(
        complete(buffer.poll(ms(now, 170))),
        vec![(300, b"after".to_vec())]
    );
}

#[test]
fn newer_sequence_reusing_a_closed_timestamp_reports_loss() {
    let now = Instant::now();
    let mut buffer = anchored(100, now);
    let verdicts = buffer.push(packet(101, 100, true, b"reused-ts"), ms(now, 60));
    assert!(matches!(
        verdicts.as_slice(),
        [FrameVerdict::Dropped {
            reason: DropReason::Incomplete,
            ..
        }]
    ));
    // The ambiguous packet is not buffered, and the boundary for the next
    // frame stays unanchored rather than silently skipping the loss.
    buffer.push(packet(102, 200, true, b"next"), ms(now, 70));
    assert!(matches!(
        buffer.poll(ms(now, 220)).as_slice(),
        [FrameVerdict::Complete(frame)] if !frame.head_anchored
    ));
}

#[test]
fn closed_packets_cannot_restart_the_stream_after_silence() {
    let now = Instant::now();
    let mut buffer = anchored(1000, now);
    for (seq, ts) in [(1001, 200), (1002, 300), (1003, 400)] {
        buffer.push(
            packet(seq, ts, true, b"frame"),
            ms(now, 60 + u64::from(seq) - 1000),
        );
        buffer.poll(ms(now, 110 + u64::from(seq) - 1000));
    }
    for (seq, ts, at) in [(1001, 200, 5060), (1002, 300, 5061), (1003, 400, 5062)] {
        assert!(
            buffer
                .push(packet(seq, ts, true, b"replay"), ms(now, at))
                .is_empty()
        );
    }
    buffer.push(packet(1004, 500, true, b"next"), ms(now, 5120));
    assert_eq!(
        complete(buffer.poll(ms(now, 5170))),
        vec![(500, b"next".to_vec())]
    );
}

#[test]
fn old_packets_cannot_form_a_partial_frame_across_the_cursor() {
    let now = Instant::now();
    let mut buffer = anchored(100, now);
    buffer.push(packet(99, 200, false, b"missing-a"), ms(now, 60));
    buffer.push(packet(100, 200, false, b"missing-b"), ms(now, 61));
    buffer.push(packet(101, 200, true, b"tail"), ms(now, 62));
    assert!(matches!(
        buffer.poll(ms(now, 112)).as_slice(),
        [FrameVerdict::Complete(frame)] if !frame.head_anchored
    ));
    buffer.push(packet(102, 300, true, b"after"), ms(now, 120));
    assert_eq!(
        complete(buffer.poll(ms(now, 170))),
        vec![(300, b"after".to_vec())]
    );
}

#[test]
fn duplicate_before_cursor_does_not_discard_the_next_frame() {
    let now = Instant::now();
    let mut buffer = anchored(100, now);
    buffer.push(packet(100, 100, true, b"duplicate"), ms(now, 60));
    buffer.push(packet(101, 200, true, b"next"), ms(now, 61));
    assert_eq!(
        complete(buffer.poll(ms(now, 111))),
        vec![(200, b"next".to_vec())]
    );
}

#[test]
fn one_stale_frame_after_silence_does_not_restart_the_stream() {
    let now = Instant::now();
    let mut buffer = anchored(1000, now);
    for seq in 900..=903 {
        assert!(
            buffer
                .push(packet(seq, 50, seq == 903, b"old"), ms(now, 5060))
                .is_empty()
        );
    }
    buffer.push(packet(1001, 200, true, b"next"), ms(now, 5120));
    assert_eq!(
        complete(buffer.poll(ms(now, 5170))),
        vec![(200, b"next".to_vec())]
    );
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
fn stap_a_idr_assembly_is_byte_exact() {
    let packet = Bytes::from_static(&[0x78, 0, 2, 0x67, 1, 0, 2, 0x65, 2]);
    let (annex_b, idr) = assemble_annexb(&[packet]).unwrap();
    assert!(idr);
    assert_eq!(annex_b, [0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x65, 2]);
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
