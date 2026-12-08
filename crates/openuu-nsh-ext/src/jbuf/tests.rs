use std::time::{Duration, Instant};

use bytes::Bytes;

use super::h264::ValidatedAccessUnit;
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
fn anchored_complete_frames_emit_on_arrival_without_waiting() {
    let now = Instant::now();
    let mut buffer = anchored(99, now);
    buffer.push(packet(100, 200, false, b"a"), ms(now, 60));
    buffer.push(packet(101, 200, false, b"b"), ms(now, 100));
    // The completing packet resolves the frame immediately: marker plus
    // contiguous sequence plus anchored head need no reorder slack.
    let verdicts = buffer.push(packet(102, 200, true, b"c"), ms(now, 140));
    assert_eq!(complete(verdicts), vec![(200, b"abc".to_vec())]);
    assert!(buffer.poll(ms(now, 290)).is_empty());
}

#[test]
fn frames_spanning_beyond_fifty_milliseconds_complete_with_default_window() {
    let now = Instant::now();
    let mut buffer = anchored_default(99, now);
    buffer.push(packet(100, 200, false, b"a"), ms(now, 60));
    buffer.push(packet(101, 200, false, b"b"), ms(now, 100));
    let verdicts = buffer.push(packet(102, 200, true, b"c"), ms(now, 140));
    assert_eq!(complete(verdicts), vec![(200, b"abc".to_vec())]);
    assert!(buffer.poll(ms(now, 290)).is_empty());
}

#[test]
fn retransmission_after_nack_round_trip_is_adopted_with_default_window() {
    let now = Instant::now();
    let mut buffer = anchored_default(99, now);
    buffer.push(packet(100, 200, false, b"a"), ms(now, 60));
    buffer.push(packet(102, 200, true, b"c"), ms(now, 61));
    // A retransmission of the missing middle packet arrives after a 100 ms
    // NACK tick plus 20 ms of propagation, closing the gap long before the
    // inactivity window would expire.
    let verdicts = buffer.push(packet(101, 200, false, b"b"), ms(now, 180));
    assert_eq!(complete(verdicts), vec![(200, b"abc".to_vec())]);
    assert!(buffer.poll(ms(now, 330)).is_empty());
}

#[test]
fn reordered_packets_are_assembled_in_sequence_order() {
    let now = Instant::now();
    let mut buffer = anchored(99, now);
    buffer.push(packet(102, 200, true, b"c"), ms(now, 60));
    buffer.push(packet(100, 200, false, b"a"), ms(now, 65));
    let verdicts = buffer.push(packet(101, 200, false, b"b"), ms(now, 70));
    assert_eq!(complete(verdicts), vec![(200, b"abc".to_vec())]);
    assert!(buffer.poll(ms(now, 120)).is_empty());
}

#[test]
fn reordered_frames_are_emitted_in_sequence_order() {
    let now = Instant::now();
    let mut buffer = anchored(99, now);
    buffer.push(packet(102, 300, true, b"b"), ms(now, 60));
    buffer.push(packet(100, 200, false, b"x"), ms(now, 65));
    // Completing the earlier frame cascades into the buffered successor.
    let verdicts = buffer.push(packet(101, 200, true, b"a"), ms(now, 70));
    assert_eq!(
        complete(verdicts),
        vec![(200, b"xa".to_vec()), (300, b"b".to_vec())]
    );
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
    let verdicts = buffer.push(packet(105, 400, true, b"next"), ms(now, 180));
    assert_eq!(complete(verdicts), vec![(400, b"next".to_vec())]);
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
    let verdicts = buffer.push(packet(103, 400, true, b"anchored"), ms(now, 120));
    assert_eq!(complete(verdicts), vec![(400, b"anchored".to_vec())]);
}

#[test]
fn timestamp_transition_can_close_a_frame_without_marker() {
    let now = Instant::now();
    let mut buffer = anchored(99, now);
    buffer.push(packet(100, 200, false, b"a"), ms(now, 60));
    // The adjacent successor head proves the previous frame's boundary, and
    // the cascade resolves the successor too.
    let verdicts = buffer.push(packet(101, 300, true, b"b"), ms(now, 70));
    assert_eq!(
        complete(verdicts),
        vec![(200, b"a".to_vec()), (300, b"b".to_vec())]
    );
}

#[test]
fn missing_marker_with_cross_frame_reordering_uses_adjacent_timestamp() {
    let now = Instant::now();
    let mut buffer = anchored(99, now);
    buffer.push(packet(102, 300, true, b"b"), ms(now, 60));
    buffer.push(packet(101, 200, false, b"y"), ms(now, 65));
    let verdicts = buffer.push(packet(100, 200, false, b"x"), ms(now, 70));
    assert_eq!(
        complete(verdicts),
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
    let verdicts = buffer.push(packet(100, 200, true, b"one"), ms(now, 60));
    assert_eq!(complete(verdicts), vec![(200, b"one".to_vec())]);
    assert!(
        buffer
            .push(packet(100, 200, true, b"duplicate"), ms(now, 61))
            .is_empty()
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
    let verdicts = buffer.push(packet(65535, 10, false, b"b"), ms(now, 62));
    assert_eq!(complete(verdicts), vec![(10, b"abc".to_vec())]);
    let verdicts = buffer.push(packet(1, u32::MAX - 4, true, b"jump"), ms(now, 120));
    assert_eq!(complete(verdicts), vec![(u32::MAX - 4, b"jump".to_vec())]);
    let verdicts = buffer.push(packet(2, 5, true, b"wrap"), ms(now, 180));
    assert_eq!(complete(verdicts), vec![(5, b"wrap".to_vec())]);
}

#[test]
fn premature_marker_does_not_create_a_false_boundary() {
    let now = Instant::now();
    let mut buffer = anchored(99, now);
    // The marker packet arrives late and out of order; once it lands, the
    // scan can see a packet of the same timestamp after the marker, so the
    // frame must be dropped as invalid rather than decoded in two pieces.
    buffer.push(packet(100, 200, false, b"head"), ms(now, 60));
    buffer.push(packet(102, 200, false, b"after marker"), ms(now, 61));
    assert!(
        buffer
            .push(packet(101, 200, true, b"early marker"), ms(now, 62))
            .is_empty()
    );
    assert!(matches!(
        buffer.poll(ms(now, 112)).as_slice(),
        [FrameVerdict::Dropped { .. }]
    ));
    buffer.push(packet(103, 300, true, b"unverified"), ms(now, 120));
    assert!(matches!(
        buffer.poll(ms(now, 170)).as_slice(),
        [FrameVerdict::Complete(frame)] if !frame.head_anchored
    ));
}

#[test]
fn interleaved_timestamps_are_dropped_without_panicking() {
    let now = Instant::now();
    let mut buffer = anchored(99, now);
    // A gap keeps the leading frame incomplete, so the interleaving packet
    // is visible to the scan: sequence order 100(ts200), 101(ts300),
    // 102(ts200) proves timestamp 200 resumed after 300 — a corrupt epoch.
    buffer.push(packet(100, 200, false, b"a"), ms(now, 60));
    buffer.push(packet(102, 200, true, b"c"), ms(now, 61));
    let verdicts = buffer.push(packet(101, 300, true, b"b"), ms(now, 62));
    assert!(
        verdicts
            .iter()
            .any(|v| matches!(v, FrameVerdict::Dropped { .. }))
    );
    // Nothing may escape a corrupt epoch: no complete frame leaks from it.
    assert!(complete(verdicts).is_empty());
    assert!(buffer.next_deadline().is_none());
}

#[test]
fn interleaving_visible_after_an_emission_reports_loss() {
    let now = Instant::now();
    let mut buffer = anchored(99, now);
    buffer.push(packet(100, 200, false, b"a"), ms(now, 60));
    // The adjacent successor proves the boundary before the interleaving
    // packet arrives; the frame is complete and final by capture order.
    let verdicts = buffer.push(packet(101, 300, true, b"b"), ms(now, 61));
    assert_eq!(
        complete(verdicts),
        vec![(200, b"a".to_vec()), (300, b"b".to_vec())]
    );
    // A packet of the already-closed timestamp cannot extend it retroactively;
    // with a newer sequence it is ambiguous reuse and must surface as loss.
    let verdicts = buffer.push(packet(102, 200, true, b"c"), ms(now, 62));
    assert!(matches!(
        verdicts.as_slice(),
        [FrameVerdict::Dropped {
            reason: DropReason::Incomplete,
            ..
        }]
    ));
}

#[test]
fn many_buffered_frames_preserve_order_and_bytes() {
    let now = Instant::now();
    let mut buffer = anchored(99, now);
    let mut seq = 100u16;
    let mut expected = Vec::new();
    let mut got = Vec::new();
    for index in 0..64u32 {
        let timestamp = 200 + index;
        for packet_index in 0..128 {
            let verdicts = buffer.push(
                packet(seq, timestamp, packet_index == 127, b"x"),
                ms(now, 60),
            );
            got.extend(complete(verdicts));
            seq = seq.wrapping_add(1);
        }
        expected.push((timestamp, vec![b'x'; 128]));
    }
    assert_eq!(got, expected);
    assert!(buffer.poll(ms(now, 110)).is_empty());
}

#[test]
fn completed_packet_storage_can_be_reused() {
    let now = Instant::now();
    let mut buffer = anchored(99, now);
    let verdicts = buffer.push(packet(100, 200, true, b"first"), ms(now, 60));
    let FrameVerdict::Complete(first) = verdicts.into_iter().next().unwrap() else {
        panic!("expected a complete frame");
    };
    assert_eq!(first.packets.concat(), b"first");
    let storage = first.packets.as_ptr();
    buffer.recycle_packets(first.packets);

    let verdicts = buffer.push(packet(101, 300, true, b"second"), ms(now, 120));
    let FrameVerdict::Complete(second) = verdicts.into_iter().next().unwrap() else {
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
        let verdicts = buffer.push(packet(seq + 3, 300, true, b"new"), ms(now, 120));
        assert_eq!(complete(verdicts), vec![(300, b"new".to_vec())]);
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
    let verdicts = buffer.push(packet(13, 9000, true, b"new"), ms(now, 5150));
    assert_eq!(complete(verdicts), vec![(9000, b"new".to_vec())]);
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
    let verdicts = buffer.push(packet(1004, 500, true, b"next"), ms(now, 5120));
    assert_eq!(complete(verdicts), vec![(500, b"next".to_vec())]);
}

#[test]
fn overflow_dropped_timestamps_cannot_impersonate_a_restart() {
    let now = Instant::now();
    let config = JitterConfig {
        max_bytes: 32,
        ..test_config()
    };
    let mut buffer = JitterBuffer::new(config);
    assert!(
        buffer
            .push(packet(1000, 1000, true, b"base"), now)
            .is_empty()
    );
    assert!(matches!(
        buffer.poll(ms(now, 50)).as_slice(),
        [FrameVerdict::Complete(frame)] if !frame.head_anchored
    ));
    // The overflowed frame at ts 2000 is discarded wholesale.
    let verdicts = buffer.push(packet(1001, 2000, false, &[0u8; 64]), ms(now, 60));
    assert!(matches!(
        verdicts.as_slice(),
        [FrameVerdict::Dropped {
            reason: DropReason::Overflow,
            ..
        }]
    ));
    // A live frame is pending but not yet closed when three consecutive
    // late retransmissions of the overflowed frame arrive. Only because the
    // overflow closed ts 2000 do these packets fail the forward proof as
    // replay of known-old data; otherwise they would impersonate a restart
    // and reset the healthy stream. Sequences 998..1000 straddle consumed
    // (the bootstrap consumed 1000 pre-overflow — replaying it is replay of
    // the closed base frame, whose timestamp 1000 is also closed, so this
    // run is consecutively old-looking either way).
    buffer.push(packet(1002, 3000, false, b"live"), ms(now, 62));
    for seq in [998u16, 999] {
        assert!(
            buffer
                .push(packet(seq, 2000, false, b"replay"), ms(now, 70))
                .is_empty()
        );
    }
    assert!(
        buffer
            .push(packet(1000, 2000, true, b"replay"), ms(now, 71))
            .is_empty()
    );
    // The live frame must survive unharmed in the buffer — a spurious reset
    // would have destroyed it.
    assert!(buffer.next_deadline().is_some());
    buffer.push(packet(1003, 3000, true, b"tail"), ms(now, 72));
    assert!(matches!(
        buffer.poll(ms(now, 122)).as_slice(),
        [FrameVerdict::Complete(frame)] if frame.timestamp == 3000
    ));
}

#[test]
fn corrupt_dropped_timestamps_cannot_impersonate_a_restart() {
    let now = Instant::now();
    let mut buffer = anchored(1000, now);
    // A gap keeps the leading frame incomplete while interleaving becomes
    // visible: 1001(ts2000), 1002(ts3000), 1003(ts2000) — timestamp 2000
    // resuming after 3000 destroys the epoch without closing any frame.
    buffer.push(packet(1001, 2000, false, b"a"), ms(now, 60));
    buffer.push(packet(1003, 2000, true, b"c"), ms(now, 61));
    let verdicts = buffer.push(packet(1002, 3000, true, b"b"), ms(now, 62));
    assert!(matches!(
        verdicts.as_slice(),
        [FrameVerdict::Dropped {
            reason: DropReason::Incomplete,
            ..
        }]
    ));
    assert!(buffer.next_deadline().is_none());
    // Three consecutive retransmissions of the destroyed frames must not
    // pass the forward proof: both timestamps were closed by the discard.
    let mut saw_reset = false;
    for (seq, ts) in [(998u16, 2000u32), (999, 2000), (1000, 3000)] {
        let verdicts = buffer.push(packet(seq, ts, seq == 1000, b"replay"), ms(now, 70));
        saw_reset |= verdicts.iter().any(|v| {
            matches!(
                v,
                FrameVerdict::Dropped {
                    reason: DropReason::StreamReset,
                    ..
                }
            )
        });
    }
    assert!(
        !saw_reset,
        "destroyed timestamps must not impersonate a restart"
    );
}

#[test]
fn frame_exposed_by_internal_poll_emits_without_waiting() {
    let now = Instant::now();
    let mut buffer = anchored(99, now);
    // Frame A (ts 200) has a gap and cannot complete. Frame B (ts 300) is
    // fully buffered behind it but cannot anchor until A resolves.
    buffer.push(packet(100, 200, false, b"a"), ms(now, 60));
    buffer.push(packet(102, 200, true, b"c"), ms(now, 61));
    buffer.push(packet(103, 300, false, b"x"), ms(now, 62));
    buffer.push(packet(104, 300, true, b"y"), ms(now, 63));
    // A's inactivity deadline passes; the next push's internal poll
    // force-resolves A and exposes B as anchored. B must emit immediately
    // on this push even though the packet itself is unrelated to B —
    // waiting for B's own deadline would regress the fast path.
    let verdicts = buffer.push(packet(106, 400, false, b"z"), ms(now, 115));
    assert!(
        verdicts.iter().any(|v| matches!(
            v,
            FrameVerdict::Complete(frame) if frame.head_anchored && frame.timestamp == 300
        )),
        "frame exposed by the internal poll must emit at push time: {verdicts:?}"
    );
}

#[test]
fn retransmission_in_probation_does_not_veto_a_forward_restart() {
    let now = Instant::now();
    let mut buffer = anchored(1000, now);
    let verdicts = buffer.push(packet(1001, 200, true, b"closed"), ms(now, 60));
    assert_eq!(complete(verdicts), vec![(200, b"closed".to_vec())]);
    // consumed is 1001, so probation candidates are packets with seq <=
    // 1001. A stream restart rewinds sequence numbers into exactly that
    // range — and in a lossy network a NACK retransmission of the closed
    // frame interleaves with the run. The forward proof must still fire:
    // the retransmission is explainable replay, not evidence against a
    // restart. (Pre-fix: the closed candidate vetoed the proof entirely.)
    assert!(
        buffer
            .push(packet(999, 200, true, b"replay"), ms(now, 70))
            .is_empty()
    );
    assert!(
        buffer
            .push(packet(1000, 5000, false, b"restart-a"), ms(now, 71))
            .is_empty()
    );
    let verdicts = buffer.push(packet(1001, 6000, true, b"restart-b"), ms(now, 72));
    assert!(
        verdicts.iter().any(|v| matches!(
            v,
            FrameVerdict::Dropped {
                reason: DropReason::StreamReset,
                ..
            }
        )),
        "the restart must be detected despite the interleaved retransmission: {verdicts:?}"
    );
}

#[test]
fn protection_survives_more_than_eight_marks_and_prunes_on_resolve() {
    let now = Instant::now();
    let mut buffer = anchored(100, now);
    // Nine in-flight frames each collect probation evidence. Regression:
    // the FIFO bound of eight used to evict the first frame's protection
    // while it was still buffered, letting it emit as head-anchored.
    for seq in (92..=99u16).rev() {
        let ts = 2000 + u32::from(99 - seq);
        buffer.push(packet(seq, ts, false, b"evidence"), ms(now, 60));
    }
    for index in 0..8u16 {
        let seq = 101 + index * 2;
        let ts = 2000 + u32::from(index);
        buffer.push(packet(seq, ts, false, b"part"), ms(now, 61));
    }
    // The ninth frame needs evidence of its own timestamp before creation.
    buffer.push(packet(91, 2008, false, b"evidence"), ms(now, 62));
    buffer.push(packet(117, 2008, false, b"part"), ms(now, 63));
    // Completing the first frame must NOT fast-emit: its head is unprovable
    // and the protection must still be there even after nine marks.
    let verdicts = buffer.push(packet(102, 2000, true, b"tail"), ms(now, 64));
    assert!(
        verdicts.is_empty(),
        "protected frame must wait for the window, got {verdicts:?}"
    );
    let verdicts = buffer.poll(ms(now, 114));
    assert!(
        verdicts.iter().any(|v| matches!(
            v,
            FrameVerdict::Complete(frame) if !frame.head_anchored && frame.timestamp == 2000
        )),
        "the protected frame must resolve as unanchored: {verdicts:?}"
    );
    // No frame may have emitted as anchored anywhere in this scenario.
    assert!(
        !verdicts.iter().any(|v| matches!(
            v,
            FrameVerdict::Complete(frame) if frame.head_anchored
        )),
        "no protected frame may emit as anchored: {verdicts:?}"
    );
    // Once resolved, the entry is pruned: a fresh frame reusing the
    // timestamp shape is no longer influenced by the old evidence.
    assert!(
        !buffer.unanchored_timestamps.contains(&2000),
        "resolved timestamps must be pruned from the unanchored list"
    );
}

#[test]
fn retransmissions_of_closed_frames_are_not_evidence() {
    let now = Instant::now();
    let mut buffer = anchored(100, now);
    // Complete a frame so its timestamp enters the closed ring.
    let verdicts = buffer.push(packet(101, 200, true, b"live"), ms(now, 60));
    assert_eq!(complete(verdicts), vec![(200, b"live".to_vec())]);
    // Its NACK retransmission arrives with a consumed sequence number. It
    // must be ignored silently — not recorded as restart evidence.
    assert!(
        buffer
            .push(packet(101, 200, true, b"live"), ms(now, 170))
            .is_empty()
    );
    assert!(
        buffer.drop_evidence.is_empty(),
        "retransmissions of closed frames must not become evidence: {:?}",
        buffer.drop_evidence
    );
    assert!(
        !buffer.unanchored_timestamps.contains(&200),
        "retransmissions must not poison the unanchored list"
    );
    // A following in-flight frame must not be poisoned by that noise.
    buffer.push(packet(102, 300, false, b"head"), ms(now, 180));
    let verdicts = buffer.push(packet(103, 300, true, b"tail"), ms(now, 181));
    assert!(
        complete(verdicts)
            .iter()
            .any(|(ts, data)| *ts == 300 && data == b"headtail"),
        "frame after retransmission noise must still emit anchored"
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
    let verdicts = buffer.push(packet(102, 300, true, b"after"), ms(now, 120));
    assert_eq!(complete(verdicts), vec![(300, b"after".to_vec())]);
}

#[test]
fn duplicate_before_cursor_does_not_discard_the_next_frame() {
    let now = Instant::now();
    let mut buffer = anchored(100, now);
    buffer.push(packet(100, 100, true, b"duplicate"), ms(now, 60));
    let verdicts = buffer.push(packet(101, 200, true, b"next"), ms(now, 61));
    assert_eq!(complete(verdicts), vec![(200, b"next".to_vec())]);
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
    let verdicts = buffer.push(packet(1001, 200, true, b"next"), ms(now, 5120));
    assert_eq!(complete(verdicts), vec![(200, b"next".to_vec())]);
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

fn assemble(packets: &[Bytes]) -> Result<(Vec<u8>, bool), super::h264::AssembleError> {
    let access_unit = ValidatedAccessUnit::parse(packets)?;
    let mut out = Vec::new();
    access_unit.write_annexb(&mut out)?;
    Ok((out, access_unit.is_idr()))
}

#[test]
fn stap_a_idr_assembly_is_byte_exact() {
    let packet = Bytes::from_static(&[0x78, 0, 2, 0x67, 1, 0, 2, 0x65, 2]);
    let (annex_b, idr) = assemble(&[packet]).unwrap();
    assert!(idr);
    assert_eq!(annex_b, [0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x65, 2]);
}

#[test]
fn h264_rejects_incomplete_fu_and_malformed_stap_without_panicking() {
    let b = |slice: &'static [u8]| Bytes::from_static(slice);
    let start = b(&[0x7c, 0x85, 0xaa]);
    let middle = b(&[0x7c, 0x05, 0xbb]);
    let end = b(&[0x7c, 0x45, 0xcc]);
    assert!(assemble(&[start.clone(), middle.clone()]).is_err());
    assert!(assemble(&[middle.clone(), end.clone()]).is_err());
    assert!(assemble(&[start.clone(), b(&[0x7c, 0x41, 0xdd])]).is_err());
    assert!(assemble(&[b(&[24, 0, 2, 0x67, 0, 0])]).is_err());
    assert!(assemble(&[b(&[24, 0, 3, 0xe5, 1, 2])]).is_err());
    let (annex_b, idr) = assemble(&[start, middle, end]).unwrap();
    assert!(idr);
    assert_eq!(annex_b, [0, 0, 0, 1, 0x65, 0xaa, 0xbb, 0xcc]);
}

#[test]
fn short_legal_nals_are_accepted_by_the_parser() {
    // End-of-stream/sequence is a single byte, AUD is two, and filler can
    // carry a one-byte payload — all legal NAL shapes the transport parser
    // must accept rather than dropping the access unit as malformed.
    for packet in [
        &[0x0a][..],
        &[0x0b][..],
        &[0x09, 0x02][..],
        &[0x0c, 0xff][..],
        &[0x61, 1][..],
    ] {
        let input = [Bytes::copy_from_slice(packet)];
        assert!(
            ValidatedAccessUnit::parse(&input).is_ok(),
            "packet {packet:x?} must parse"
        );
    }
}

#[test]
fn mixed_idr_and_predictive_slices_are_not_keyframes() {
    // An access unit mixing an IDR slice with a predictive slice is not a
    // decoder entry point: the predictive half references broken state.
    let b = |slice: &'static [u8]| Bytes::from_static(slice);
    let stap = b(&[0x78, 0, 2, 0x65, 1, 0, 2, 0x41, 2]);
    let input = [stap];
    let access_unit = ValidatedAccessUnit::parse(&input).unwrap();
    assert!(!access_unit.is_idr());
    let pure = b(&[0x78, 0, 2, 0x65, 1, 0, 2, 0x65, 2]);
    let input = [pure];
    let access_unit = ValidatedAccessUnit::parse(&input).unwrap();
    assert!(access_unit.is_idr());
}

#[test]
fn stap_a_assembly_output_is_byte_exact_for_many_members() {
    let mut stap = vec![0x78];
    for index in 0..15u8 {
        stap.extend_from_slice(&[0, 2, 0x65, index]);
    }
    let packet = Bytes::copy_from_slice(&stap);
    let input = [packet];
    let access_unit = ValidatedAccessUnit::parse(&input).unwrap();
    let mut out = Vec::new();
    access_unit.write_annexb(&mut out).unwrap();
    let mut expected = Vec::new();
    for index in 0..15u8 {
        expected.extend_from_slice(&[0, 0, 0, 1, 0x65, index]);
    }
    assert_eq!(out, expected);
}

#[test]
fn stap_a_member_count_is_capped() {
    // Thousands of tiny members would cost thousands of per-NAL metadata
    // allocations during validation; beyond the cap the unit is malformed.
    let mut stap = vec![0x78];
    for index in 0..4100u16 {
        stap.extend_from_slice(&[0, 3, 0x65, (index % 200) as u8, 0]);
    }
    let packet = Bytes::copy_from_slice(&stap);
    assert!(ValidatedAccessUnit::parse(&[packet]).is_err());
}

#[test]
fn self_contained_idr_requires_a_matching_parameter_chain() {
    // SPS(id 0) + PPS(id 1 → sps 0) + IDR slice referencing pps 1: chains.
    // Encoded with Exp-Golomb ue(0)/ue(1) bit patterns in minimal RBSP.
    fn ue_bytes(values: &[u64]) -> Vec<u8> {
        let mut bits = Vec::new();
        for &value in values {
            let code_num = value + 1;
            let len = 64 - code_num.leading_zeros();
            bits.extend(std::iter::repeat_n(0u8, (len - 1) as usize));
            for bit in (0..len).rev() {
                bits.push(((code_num >> bit) & 1) as u8);
            }
        }
        let mut bytes = Vec::new();
        for chunk in bits.chunks(8) {
            let mut byte = 0u8;
            for (i, &bit) in chunk.iter().enumerate() {
                byte |= bit << (7 - i);
            }
            bytes.push(byte);
        }
        bytes
    }
    // SPS: profile/constraint/level bytes then ue(sps_id=0).
    let mut sps_body = vec![0x42, 0x00, 0x1f];
    sps_body.extend(ue_bytes(&[0]));
    let mut sps = vec![0x67];
    sps.extend(&sps_body);
    // PPS: ue(pps_id) then ue(sps_id).
    let pps_for = |pps_id: u64| {
        let mut pps = vec![0x68];
        pps.extend(ue_bytes(&[pps_id, 0]));
        pps
    };
    // IDR slice: ue(first_mb=0), ue(slice_type=2), ue(pps_id).
    let idr_for = |pps_id: u64| {
        let mut idr = vec![0x65];
        idr.extend(ue_bytes(&[0, 2, pps_id]));
        idr
    };
    let stap_of = |members: &[Vec<u8>]| {
        let mut stap = vec![0x78];
        for member in members {
            stap.extend_from_slice(&(member.len() as u16).to_be_bytes());
            stap.extend_from_slice(member);
        }
        Bytes::copy_from_slice(&stap)
    };

    // Matching chain: slice references pps 1, which exists and chains to sps 0.
    let good = stap_of(&[sps.clone(), pps_for(1), idr_for(1)]);
    let input = [good];
    let access_unit = ValidatedAccessUnit::parse(&input).unwrap();
    assert!(access_unit.self_contained_idr());

    // The slice references a PPS the unit does not carry.
    let missing_pps = stap_of(&[sps.clone(), pps_for(1), idr_for(5)]);
    let input = [missing_pps];
    let access_unit = ValidatedAccessUnit::parse(&input).unwrap();
    assert!(!access_unit.self_contained_idr());

    // The PPS chains to an SPS the unit does not carry.
    let wrong_sps = {
        let mut pps = vec![0x68];
        pps.extend(ue_bytes(&[1, 7]));
        stap_of(&[sps.clone(), pps, idr_for(1)])
    };
    let input = [wrong_sps];
    let access_unit = ValidatedAccessUnit::parse(&input).unwrap();
    assert!(!access_unit.self_contained_idr());

    // Truncated parameter sets carry no parseable ids at all.
    let shell = stap_of(&[vec![0x67], vec![0x68], idr_for(0)]);
    let input = [shell];
    let access_unit = ValidatedAccessUnit::parse(&input).unwrap();
    assert!(!access_unit.self_contained_idr());

    // A duplicate PPS id: the decoder keeps the LAST definition, so an
    // override chaining to a missing SPS must fail validation even though
    // the first definition chained fine.
    let overridden = {
        let mut pps_bad = vec![0x68];
        pps_bad.extend(ue_bytes(&[1, 7]));
        stap_of(&[sps.clone(), pps_for(1), pps_bad, idr_for(1)])
    };
    let input = [overridden];
    let access_unit = ValidatedAccessUnit::parse(&input).unwrap();
    assert!(!access_unit.self_contained_idr());

    // A second slice referencing a missing PPS invalidates the unit even
    // when the first slice's chain is intact.
    let second_slice_bad = stap_of(&[sps.clone(), pps_for(1), idr_for(1), idr_for(5)]);
    let input = [second_slice_bad];
    let access_unit = ValidatedAccessUnit::parse(&input).unwrap();
    assert!(!access_unit.self_contained_idr());

    // Out-of-range ids are not valid parameter sets.
    let bad_range = {
        let mut sps32 = vec![0x67, 0x42, 0x00, 0x1f];
        sps32.extend(ue_bytes(&[32]));
        let mut pps256 = vec![0x68];
        pps256.extend(ue_bytes(&[256, 32]));
        stap_of(&[sps32, pps256, idr_for(5)])
    };
    let input = [bad_range];
    assert!(ValidatedAccessUnit::parse(&input).is_ok());
    let access_unit = ValidatedAccessUnit::parse(&input).unwrap();
    assert!(!access_unit.self_contained_idr());

    // Filler data is legal and ignorable: it must not disqualify a valid
    // entry point.
    let with_filler = stap_of(&[sps.clone(), pps_for(1), vec![0x6c, 0xff], idr_for(1)]);
    let input = [with_filler];
    let access_unit = ValidatedAccessUnit::parse(&input).unwrap();
    assert!(access_unit.self_contained_idr());
}
