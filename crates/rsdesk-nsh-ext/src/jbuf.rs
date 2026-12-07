//! Bounded, codec-independent RTP packet reordering and frame assembly.
//!
//! A frame consists of consecutive packets with the same RTP timestamp. The
//! marker bit, or the first packet with a different timestamp, ends it. The
//! buffer waits for the configured reorder window before resolving a frame.
//!
//! RTP does not identify the first packet of a video frame. Until a previous
//! boundary is known, a packet gap may be a missing frame head, not a whole
//! missing frame. We therefore discard that frame and request a keyframe;
//! guessing would allow a partial H.264 access unit to poison decoder state.
//!
//! The application reads `RSDESK_JITTER_BUFFER_MS` to override the 50 ms
//! timeout, clamped to 1–5000 ms. A fixed timeout can be shorter than a NACK
//! round trip on high-latency paths; RTT-adaptive sizing is not yet wired up.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::{Duration, Instant};

use bytes::Bytes;

pub mod h264;
pub mod keygate;

#[derive(Debug, Clone)]
pub struct JitterConfig {
    /// Reordering and playout delay; 50 ms is about 1.5 frames at 30 fps.
    pub frame_timeout: Duration,
    pub max_frames: usize,
    pub max_bytes: usize,
    pub max_packets: usize,
}

impl Default for JitterConfig {
    fn default() -> Self {
        Self {
            frame_timeout: Duration::from_millis(50),
            max_frames: 64,
            max_bytes: 16 * 1024 * 1024,
            max_packets: 8192,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RtpIn {
    pub sequence_number: u16,
    pub timestamp: u32,
    pub marker: bool,
    pub payload: Bytes,
}

#[derive(Debug)]
pub struct CompletedFrame {
    pub timestamp: u32,
    pub packets: Vec<Bytes>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    /// A gap, missing boundary, or unknown frame start made the frame unsafe.
    Incomplete,
    /// The configured packet, frame, or byte limit was exceeded.
    Overflow,
    /// Consecutive packets indicate a sequence-number discontinuity.
    StreamReset,
}

#[derive(Debug)]
pub enum FrameVerdict {
    Complete(CompletedFrame),
    Dropped { timestamp: u32, reason: DropReason },
}

struct Packet {
    timestamp: u32,
    marker: bool,
    payload: Bytes,
}

/// One instance is used per RTP track and is driven from a single task.
pub struct JitterBuffer {
    config: JitterConfig,
    packets: BTreeMap<i64, Packet>,
    first_seen: HashMap<u32, Instant>,
    bytes: usize,
    max_seq: Option<i64>,
    /// Expected sequence at the beginning of the next frame, when known.
    cursor: Option<i64>,
    /// Late packets at or below this sequence have already been resolved.
    consumed: Option<i64>,
    /// Prevent a late retransmission from reopening a resolved timestamp.
    closed_timestamps: VecDeque<u32>,
    last_resolved_timestamp: Option<u32>,
    /// Small probation buffer for a possible same-SSRC sequence reset.
    restart_candidates: Vec<RtpIn>,
}

impl JitterBuffer {
    pub fn new(config: JitterConfig) -> Self {
        Self {
            config,
            packets: BTreeMap::new(),
            first_seen: HashMap::new(),
            bytes: 0,
            max_seq: None,
            cursor: None,
            consumed: None,
            closed_timestamps: VecDeque::new(),
            last_resolved_timestamp: None,
            restart_candidates: Vec::new(),
        }
    }

    fn extend_seq(&self, seq: u16) -> i64 {
        match self.max_seq {
            None => i64::from(seq),
            Some(max) => max + i64::from(seq.wrapping_sub(max as u16) as i16),
        }
    }

    /// Insert a packet and resolve any frames whose reorder window expired.
    pub fn push(&mut self, packet: RtpIn, now: Instant) -> Vec<FrameVerdict> {
        // An overdue packet cannot resurrect an already expired frame just
        // because the caller happened to read it before its timer fired.
        let mut result = self.poll(now);
        let seq = self.extend_seq(packet.sequence_number);
        if self.closed_timestamps.contains(&packet.timestamp) || self.packets.contains_key(&seq) {
            return result;
        }
        if self.consumed.is_some_and(|last| seq <= last) {
            self.observe_restart(packet, now, &mut result);
            return result;
        }
        self.restart_candidates.clear();
        self.max_seq = Some(self.max_seq.map_or(seq, |max| max.max(seq)));
        self.bytes += packet.payload.len();
        self.first_seen.entry(packet.timestamp).or_insert(now);
        self.packets.insert(
            seq,
            Packet {
                timestamp: packet.timestamp,
                marker: packet.marker,
                payload: packet.payload,
            },
        );

        if self.packets.len() > self.config.max_packets
            || self.first_seen.len() > self.config.max_frames
            || self.bytes > self.config.max_bytes
        {
            // A cap hit is loss. Clear the epoch and wait for a new boundary;
            // partial data must never escape just to satisfy a memory limit.
            let timestamp = self.packets.first_key_value().unwrap().1.timestamp;
            self.consumed = self.packets.last_key_value().map(|(&seq, _)| seq);
            self.packets.clear();
            self.first_seen.clear();
            self.bytes = 0;
            self.cursor = None;
            result.push(FrameVerdict::Dropped {
                timestamp,
                reason: DropReason::Overflow,
            });
        }
        result
    }

    fn observe_restart(&mut self, packet: RtpIn, now: Instant, out: &mut Vec<FrameVerdict>) {
        // A newer timestamp behind the consumed sequence could be a sender
        // restart or a gap of more than half the 16-bit sequence space. Wait
        // for three consecutive sequence numbers before changing epochs;
        // ordinary old retransmissions must not rewind the receiver.
        let Some(last_ts) = self.last_resolved_timestamp else {
            return;
        };
        let delta = packet.timestamp.wrapping_sub(last_ts);
        if delta == 0 || delta >= (1 << 31) {
            return;
        }
        if self.restart_candidates.last().is_some_and(|last| {
            packet.sequence_number != last.sequence_number.wrapping_add(1)
                || packet.timestamp.wrapping_sub(last.timestamp) >= (1 << 31)
        }) {
            self.restart_candidates.clear();
        }
        let candidate_bytes: usize = self
            .restart_candidates
            .iter()
            .map(|p| p.payload.len())
            .sum();
        if candidate_bytes.saturating_add(packet.payload.len()) > self.config.max_bytes {
            self.restart_candidates.clear();
            return;
        }
        self.restart_candidates.push(packet);
        if self.restart_candidates.len() < 3 {
            return;
        }

        let candidates = std::mem::take(&mut self.restart_candidates);
        let timestamp = candidates[0].timestamp;
        self.packets.clear();
        self.first_seen.clear();
        self.bytes = 0;
        self.max_seq = None;
        self.cursor = None;
        self.consumed = None;
        self.closed_timestamps.clear();
        self.last_resolved_timestamp = None;
        out.push(FrameVerdict::Dropped {
            timestamp,
            reason: DropReason::StreamReset,
        });
        for candidate in candidates {
            out.extend(self.push(candidate, now));
        }
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        let timestamp = self.packets.first_key_value()?.1.timestamp;
        Some(self.first_seen[&timestamp] + self.config.frame_timeout)
    }

    pub fn poll(&mut self, now: Instant) -> Vec<FrameVerdict> {
        let mut result = Vec::new();
        while self.next_deadline().is_some_and(|deadline| now >= deadline) {
            let (&first, first_packet) = self.packets.first_key_value().unwrap();
            let timestamp = first_packet.timestamp;
            let mut last = first;
            let mut previous = None;
            let mut contiguous = self.cursor == Some(first);
            let mut marker = false;
            let mut invalid_marker = false;
            let mut successor = None;

            for (&seq, packet) in &self.packets {
                if packet.timestamp != timestamp {
                    successor = Some(seq);
                    break;
                }
                if previous.is_some_and(|p| seq != p + 1) {
                    contiguous = false;
                }
                if marker {
                    // The marker must be the last packet of its timestamp.
                    invalid_marker = true;
                }
                marker |= packet.marker;
                previous = Some(seq);
                last = seq;
            }

            // A timestamp cannot resume after a different timestamp in a
            // non-interleaved video stream. Reject the buffered epoch: using
            // its first transition as a boundary could emit a partial frame.
            if successor.is_some_and(|next| {
                self.packets
                    .range((std::ops::Bound::Excluded(next), std::ops::Bound::Unbounded))
                    .any(|(_, packet)| packet.timestamp == timestamp)
            }) {
                self.consumed = self.packets.last_key_value().map(|(&seq, _)| seq);
                self.packets.clear();
                self.first_seen.clear();
                self.bytes = 0;
                self.cursor = None;
                result.push(FrameVerdict::Dropped {
                    timestamp,
                    reason: DropReason::Incomplete,
                });
                continue;
            }

            // A timestamp transition proves the boundary only when there is
            // no sequence gap across it. If there is a gap, missing packets
            // could be either the previous tail or the successor's head.
            let transition_is_adjacent = successor == Some(last + 1);
            let boundary_known = (marker && !invalid_marker) || transition_is_adjacent;
            let complete = contiguous && boundary_known && !invalid_marker;
            let mut payloads = Vec::new();
            while self
                .packets
                .first_key_value()
                .is_some_and(|(_, packet)| packet.timestamp == timestamp)
            {
                let (_, packet) = self.packets.pop_first().unwrap();
                self.bytes -= packet.payload.len();
                if complete {
                    payloads.push(packet.payload);
                }
            }
            self.first_seen.remove(&timestamp);
            self.closed_timestamps.push_back(timestamp);
            if self.closed_timestamps.len() > self.config.max_frames.max(1) {
                self.closed_timestamps.pop_front();
            }
            self.consumed = Some(last);
            self.last_resolved_timestamp = Some(timestamp);
            self.cursor = boundary_known.then_some(last + 1);

            result.push(if complete {
                FrameVerdict::Complete(CompletedFrame {
                    timestamp,
                    packets: payloads,
                })
            } else {
                FrameVerdict::Dropped {
                    timestamp,
                    reason: DropReason::Incomplete,
                }
            });
        }
        result
    }
}

#[cfg(test)]
mod tests;
