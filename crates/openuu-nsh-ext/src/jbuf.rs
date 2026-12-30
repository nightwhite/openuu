//! Bounded, codec-independent RTP packet reordering and frame assembly.
//!
//! A frame consists of consecutive packets with the same RTP timestamp. The
//! marker bit, or the first packet with a different timestamp, ends it. A
//! frame whose head is anchored and whose contiguous packets end in a
//! terminator is already final, so it resolves the moment that proof
//! completes; anything with a gap or an unprovable head waits out the
//! configured window for retransmissions instead, unless the stream proves
//! itself corrupt earlier (a timestamp resuming after another timestamp is
//! impossible in a non-interleaved stream, so the epoch is destroyed at
//! once).
//!
//! RTP does not identify the first packet of a video frame. Until a previous
//! boundary is known, a packet gap may be a missing frame head, not a whole
//! missing frame. We therefore discard that frame and request a keyframe;
//! guessing would allow a partial H.264 access unit to poison decoder state.
//!
//! The application reads `OPENUU_JITTER_BUFFER_MS` to override the 150 ms
//! window, clamped to 1–5000 ms. The window is an inactivity timeout: each
//! accepted packet extends it, so large frames spread over slow links are not
//! dropped. The receiver widens it on long round trips, so that a packet it
//! asks for again can still land before its frame resolves.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use bytes::Bytes;

const RESTART_SILENCE: Duration = Duration::from_secs(5);
const RESTART_PROBATION_PACKETS: usize = 3;
/// A longer hole is an outage: a keyframe is cheaper than replaying it.
const LONGEST_HOLE: i64 = 256;

pub mod h264;
pub mod keygate;
pub(crate) mod nack;

#[derive(Debug, Clone)]
pub struct JitterConfig {
    /// Inactivity window for reordering and playout. The default leaves a
    /// retransmission on a short path time to repair a frame; playout latency
    /// follows the newest packet.
    pub frame_timeout: Duration,
    pub max_frames: usize,
    pub max_bytes: usize,
    pub max_packets: usize,
}

impl Default for JitterConfig {
    fn default() -> Self {
        Self {
            frame_timeout: Duration::from_millis(150),
            // Four seconds at 60 fps can wait behind a frame under repair.
            max_frames: 256,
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
    /// False when the frame's head cannot be proven from sequence order:
    /// the codec layer must validate the content before decoding it.
    pub head_anchored: bool,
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
    Dropped {
        timestamp: u32,
        reason: DropReason,
        /// One of the frame's packets, which tells the codec layer whose loss this is. `None` when
        /// other frames may have been lost with it.
        packet: Option<Bytes>,
    },
}

struct Packet {
    timestamp: u32,
    marker: bool,
    payload: Bytes,
}

struct PendingFrame {
    last_seen: Instant,
    last_seq: i64,
}

/// One instance is used per RTP track and is driven from a single task.
pub struct JitterBuffer {
    config: JitterConfig,
    packets: BTreeMap<i64, Packet>,
    frames: HashMap<u32, PendingFrame>,
    packet_scratch: Vec<Bytes>,
    bytes: usize,
    max_seq: Option<i64>,
    /// Expected sequence at the beginning of the next frame, when the
    /// boundary was proven by a natural frame end. Unlike `consumed`, this
    /// is cleared whenever epoch state is destroyed: a rewound consumed
    /// after a restart artificially satisfies consumed+1 == first and must
    /// not count as proof that the replayed frame's head arrived.
    cursor: Option<i64>,
    /// Late packets at or below this sequence have already been resolved.
    consumed: Option<i64>,
    /// Prevent a late retransmission from reopening a resolved timestamp.
    closed_timestamps: VecDeque<u32>,
    /// Most recent accepted packet, excluding duplicates and late packets.
    last_progress: Option<Instant>,
    /// First accepted sequence of this epoch; older sequences cannot be
    /// retransmissions of the current stream.
    epoch_start: Option<u16>,
    /// Frames whose head packets are in restart probation must not decode.
    /// Entries live exactly as long as their frame is in flight: they are
    /// pruned when the frame resolves and cleared with the epoch, so the
    /// set is bounded by the in-flight frame count.
    unanchored_timestamps: HashSet<u32>,
    /// Most recent accepted timestamp, excluding duplicates and late packets.
    last_progress_timestamp: Option<u32>,
    /// Small probation buffer for a possible same-SSRC sequence reset.
    restart_candidates: Vec<RtpIn>,
    /// Bounded evidence of old-looking packet timestamps: a frame head can
    /// be proven missing even after probation resets or trims its entries.
    drop_evidence: Vec<u32>,
}

impl JitterBuffer {
    pub fn new(config: JitterConfig) -> Self {
        Self {
            config,
            packets: BTreeMap::new(),
            frames: HashMap::new(),
            packet_scratch: Vec::new(),
            bytes: 0,
            max_seq: None,
            cursor: None,
            consumed: None,
            closed_timestamps: VecDeque::new(),
            last_progress: None,
            epoch_start: None,
            unanchored_timestamps: HashSet::new(),
            last_progress_timestamp: None,
            restart_candidates: Vec::new(),
            drop_evidence: Vec::new(),
        }
    }

    fn extend_seq(&self, seq: u16) -> i64 {
        match self.max_seq {
            None => i64::from(seq),
            Some(max) => max + i64::from(seq.wrapping_sub(max as u16) as i16),
        }
    }

    fn clear_pending(&mut self) {
        self.packets.clear();
        self.frames.clear();
        self.bytes = 0;
        self.cursor = None;
        self.unanchored_timestamps.clear();
    }

    fn mark_unanchored(&mut self, timestamp: u32) {
        // Entries live exactly as long as their frame is in flight: they are
        // pruned when the frame resolves and cleared with the epoch, so no
        // eviction can strip protection from a frame that still needs it,
        // and no stale entry survives to false-positive on timestamp reuse.
        self.unanchored_timestamps.insert(timestamp);
    }

    fn close_timestamp(&mut self, timestamp: u32) {
        self.closed_timestamps.push_back(timestamp);
        if self.closed_timestamps.len() > self.config.max_frames.max(1) {
            self.closed_timestamps.pop_front();
        }
    }

    /// Frames discarded wholesale must still count as closed: their late
    /// retransmissions are replay of known-old data, not forward content.
    /// Without this, the restart proof mistakes them for a fresh stream and
    /// wipes healthy in-flight frames in a spurious reset. Closure order
    /// follows capture order (per-frame last sequence) so that the ring's
    /// back is the newest timestamp the restart watermark expects.
    fn close_pending_timestamps(&mut self) {
        let mut pending: Vec<(i64, u32)> = self
            .frames
            .iter()
            .map(|(&timestamp, frame)| (frame.last_seq, timestamp))
            .collect();
        pending.sort_unstable();
        for (_, timestamp) in pending {
            self.close_timestamp(timestamp);
        }
    }

    pub(crate) fn recycle_packets(&mut self, mut packets: Vec<Bytes>) {
        packets.clear();
        if packets.capacity() > self.packet_scratch.capacity()
            && packets.capacity() <= self.config.max_bytes
        {
            self.packet_scratch = packets;
        }
    }

    pub(crate) fn set_frame_timeout(&mut self, frame_timeout: Duration) {
        self.config.frame_timeout = frame_timeout;
    }

    /// Whether packets of this frame are waiting here for the rest of it.
    pub(crate) fn holds(&self, timestamp: u32) -> bool {
        self.frames.contains_key(&timestamp)
    }

    /// Sequence numbers missing between the last resolved packet and the newest one, oldest
    /// first.
    pub(crate) fn missing(&self) -> impl Iterator<Item = u16> + '_ {
        let mut next = match self.consumed {
            Some(resolved) => resolved + 1,
            None => self.packets.keys().next().copied().unwrap_or(0),
        };
        self.packets.keys().flat_map(move |&seq| {
            let start = next;
            next = next.max(seq + 1);
            let hole = if seq - start > LONGEST_HOLE {
                seq..seq
            } else {
                start..seq
            };
            hole.map(|missing| missing as u16)
        })
    }

    pub(crate) fn last_progress(&self) -> Option<Instant> {
        self.last_progress
    }

    pub(crate) fn max_bytes(&self) -> usize {
        self.config.max_bytes
    }

    /// Insert a packet and resolve any frames whose reorder window expired.
    pub fn push(&mut self, packet: RtpIn, now: Instant) -> Vec<FrameVerdict> {
        // An overdue packet cannot resurrect an already expired frame just
        // because the caller happened to read it before its timer fired.
        let mut result = self.poll(now);
        let seq = self.extend_seq(packet.sequence_number);
        if self.packets.contains_key(&seq) {
            return result;
        }
        if self.consumed.is_some_and(|last| seq <= last) {
            self.observe_restart(packet, now, &mut result);
            return result;
        }
        if self.closed_timestamps.contains(&packet.timestamp) {
            // Newer than everything consumed: either the rest of a frame that
            // was given up on, answering a request, or a reused timestamp
            // within the deduplication window. The latter may be genuine
            // forward content (an IDR!) that must not vanish silently, since
            // predictive frames after it would poison the reference chain.
            // Drop it as loss and let the keyframe gate request recovery; the
            // codec layer cannot validate it because its continuity is
            // unprovable either way. It counts as seen, or it would be asked
            // for again until the next frame resolves.
            self.consumed = Some(seq);
            self.cursor = None;
            result.push(FrameVerdict::Dropped {
                timestamp: packet.timestamp,
                reason: DropReason::Incomplete,
                packet: Some(packet.payload),
            });
            return result;
        }
        if self.drop_evidence.contains(&packet.timestamp) {
            // Evidence already showed older sequence numbers for this frame:
            // its head is unprovable and no tail may be decoded.
            self.mark_unanchored(packet.timestamp);
        }
        self.epoch_start.get_or_insert(packet.sequence_number);
        self.max_seq = Some(self.max_seq.map_or(seq, |max| max.max(seq)));
        self.last_progress = Some(now);
        self.last_progress_timestamp = Some(packet.timestamp);
        self.bytes += packet.payload.len();
        self.frames
            .entry(packet.timestamp)
            .and_modify(|frame| {
                frame.last_seq = frame.last_seq.max(seq);
                frame.last_seen = frame.last_seen.max(now);
            })
            .or_insert(PendingFrame {
                last_seen: now,
                last_seq: seq,
            });
        self.packets.insert(
            seq,
            Packet {
                timestamp: packet.timestamp,
                marker: packet.marker,
                payload: packet.payload,
            },
        );

        if self.packets.len() > self.config.max_packets
            || self.frames.len() > self.config.max_frames
            || self.bytes > self.config.max_bytes
        {
            // A cap hit is loss. Clear the epoch and wait for a new boundary;
            // partial data must never escape just to satisfy a memory limit.
            let timestamp = self.packets.first_key_value().unwrap().1.timestamp;
            self.consumed = self.packets.last_key_value().map(|(&seq, _)| seq);
            self.close_pending_timestamps();
            self.clear_pending();
            result.push(FrameVerdict::Dropped {
                timestamp,
                reason: DropReason::Overflow,
                packet: None,
            });
            return result;
        }

        // Fast path: a frame proven complete — anchored head, contiguous
        // sequence, terminator received — needs no reorder slack: nothing
        // still in flight can change its payload, so waiting out the
        // inactivity window would only add decode latency. Frames with gaps
        // or unprovable heads still wait for retransmissions as before.
        // The scan runs for every packet: it is the only place corrupt
        // epochs are detected early, and frames can become resolvable when
        // this push's internal poll advanced the cursor — conditions no
        // insertion-local test can see.
        while let Some(verdict) = self.resolve_leading(true) {
            result.push(verdict);
        }
        result
    }

    fn observe_restart(&mut self, packet: RtpIn, now: Instant, out: &mut Vec<FrameVerdict>) {
        // Fast-path emission routes retransmissions of recently completed
        // frames here (their sequence numbers are consumed by definition).
        // While their timestamp is still in the closed ring they are replay
        // of known-resolved content, not evidence of anything: skip recording
        // them or every repaired frame in a lossy network would evict
        // genuine splice evidence and poison the unanchored list. Once the
        // ring evicts the timestamp (`max_frames`), the distinction is lost —
        // accepted: such extreme-delay packets are indistinguishable from
        // restart evidence anyway.
        let retransmission_of_closed = self.closed_timestamps.contains(&packet.timestamp);
        if !retransmission_of_closed {
            if self.drop_evidence.len() == 8 {
                self.drop_evidence.remove(0);
            }
            self.drop_evidence.push(packet.timestamp);
        }
        // Keep only a small run of consecutive old-looking packets. A newer
        // timestamp can confirm a restart immediately; a backward clock is
        // ambiguous with retransmission, so it also needs prolonged silence
        // and progress across frame timestamps.
        // Sequence continuity is required across timestamps. Within one
        // timestamp a small backward timestamp jitter is tolerable, but an
        // ambiguous reset still needs fresh backward evidence before it can
        // fire.
        if self
            .restart_candidates
            .last()
            .is_some_and(|last| packet.sequence_number != last.sequence_number.wrapping_add(1))
        {
            self.restart_candidates.clear();
        }
        if self.restart_candidates.len() == RESTART_PROBATION_PACKETS {
            self.restart_candidates.remove(0);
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
        if self.frames.contains_key(&packet.timestamp) {
            // A probation packet sharing its timestamp with in-flight packets
            // may be that frame's missing head. Never let the tail decode.
            // (A timestamp can never be in-flight and closed at once, so the
            // retransmission filter cannot weaken this protection.)
            self.mark_unanchored(packet.timestamp);
        }
        self.restart_candidates.push(packet);
        if self.restart_candidates.len() < RESTART_PROBATION_PACKETS {
            return;
        }

        // Every candidate must either sit forward of the watermark or be
        // explainable as a retransmission of an already-closed frame — a
        // backward candidate that is neither is evidence against a restart.
        // Fresh forward content (never resolved by this stream) must exist
        // in the run for the proof to fire; pure replay proves nothing.
        let forward = self.closed_timestamps.back().is_some_and(|&last_ts| {
            let forward_of = |candidate: &RtpIn| {
                let delta = candidate.timestamp.wrapping_sub(last_ts);
                delta != 0 && delta < (1 << 31)
            };
            self.restart_candidates.iter().all(|candidate| {
                forward_of(candidate) || self.closed_timestamps.contains(&candidate.timestamp)
            }) && self.restart_candidates.iter().any(|candidate| {
                forward_of(candidate) && !self.closed_timestamps.contains(&candidate.timestamp)
            })
        });
        let stalled = self
            .last_progress
            .is_some_and(|last| now.saturating_duration_since(last) >= RESTART_SILENCE);
        // A backward clock is ambiguous: the candidates must come after the
        // newest accepted timestamp and span multiple frame timestamps.
        // A backward clock is ambiguous with retransmission, except for two
        // proofs: sequence numbers before this receiver's epoch start cannot
        // belong to the current stream at all, and a stalled run spanning
        // frames with backward, never-resolved timestamps cannot be replay of
        // what this stream actually transmitted.
        let spans_frames = self.restart_candidates.first().unwrap().timestamp
            != self.restart_candidates.last().unwrap().timestamp;
        let fresh = self
            .restart_candidates
            .iter()
            .any(|candidate| !self.closed_timestamps.contains(&candidate.timestamp));
        let before_epoch = self.epoch_start.is_some_and(|start| {
            self.restart_candidates
                .iter()
                .any(|candidate| (candidate.sequence_number.wrapping_sub(start) as i16) < 0)
        });
        let backward = self
            .last_progress_timestamp
            .is_some_and(|progress| self.restart_candidates.first().unwrap().timestamp < progress);
        let crossed_frames = spans_frames && fresh && (before_epoch || (stalled && backward));
        if !forward && !(stalled && crossed_frames) {
            return;
        }

        let candidates = std::mem::take(&mut self.restart_candidates);
        let timestamp = candidates.last().unwrap().timestamp;
        let tail = candidates
            .iter()
            .rposition(|candidate| candidate.timestamp != timestamp)
            .map_or(0, |index| index + 1);
        let base_seq = i64::from(candidates[tail].sequence_number);
        self.clear_pending();
        self.max_seq = Some(base_seq);
        self.consumed = Some(base_seq - 1);
        self.epoch_start = None;
        self.unanchored_timestamps.clear();
        self.drop_evidence.clear();
        self.closed_timestamps.clear();
        self.last_progress = None;
        self.last_progress_timestamp = None;
        out.push(FrameVerdict::Dropped {
            timestamp,
            reason: DropReason::StreamReset,
            packet: None,
        });
        // Replay only one unanchored frame. Earlier probation packets must not
        // create a boundary that would let later probation data be decoded.
        for candidate in candidates.into_iter().skip(tail) {
            out.extend(self.push(candidate, now));
        }
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        let timestamp = self.packets.first_key_value()?.1.timestamp;
        // A misconfigured huge timeout must not expire frames early or spin
        // the caller on immediate deadlines: treat it as no timeout at all.
        self.frames[&timestamp]
            .last_seen
            .checked_add(self.config.frame_timeout)
    }

    /// Scan the leading frame and resolve it. With `complete_only`, only a
    /// frame proven complete (contiguous, bounded, terminator seen) is
    /// resolved — anything else stays buffered for the inactivity timeout,
    // so retransmissions can still repair it.
    fn resolve_leading(&mut self, complete_only: bool) -> Option<FrameVerdict> {
        let (&first, first_packet) = self.packets.first_key_value()?;
        let timestamp = first_packet.timestamp;
        let mut last = first;
        let mut previous = None;
        // Probation evidence for this frame is fully covered by the
        // timestamp-keyed unanchored list, which is marked both at accept
        // time and in probation — a sequence-number comparison here would
        // additionally mix raw u16 evidence with extended sequences.
        let head_anchored = self.cursor == Some(first)
            && self.consumed.is_none_or(|last| last + 1 == first)
            && !self.unanchored_timestamps.contains(&timestamp);
        let mut contiguous = true;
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
        let corrupt = successor.is_some_and(|next| self.frames[&timestamp].last_seq > next);

        // A timestamp transition proves the boundary only when there is
        // no sequence gap across it. If there is a gap, missing packets
        // could be either the previous tail or the successor's head.
        let transition_is_adjacent = successor == Some(last + 1);
        let boundary_known = (marker && !invalid_marker) || transition_is_adjacent;
        let complete = contiguous && boundary_known && !invalid_marker;

        if corrupt {
            // Timestamp resumption cannot heal: destroy the epoch as soon as
            // the scan can see it, in fast scans as well as forced ones.
            self.consumed = self.packets.last_key_value().map(|(&seq, _)| seq);
            self.close_pending_timestamps();
            self.clear_pending();
            return Some(FrameVerdict::Dropped {
                timestamp,
                reason: DropReason::Incomplete,
                packet: None,
            });
        }
        if complete_only && (!complete || !head_anchored) {
            // Fast resolution is only for frames whose content is final.
            // An unanchored frame's missing head may still be reordered in
            // flight — it carries the parameter sets a cold-start IDR needs —
            // so it must wait out the window for its best-effort content.
            return None;
        }

        let mut payloads = if complete {
            std::mem::take(&mut self.packet_scratch)
        } else {
            Vec::new()
        };
        let mut dropped = None;
        while self
            .packets
            .first_key_value()
            .is_some_and(|(_, packet)| packet.timestamp == timestamp)
        {
            let (_, packet) = self.packets.pop_first().unwrap();
            self.bytes -= packet.payload.len();
            if complete {
                payloads.push(packet.payload);
            } else if head_anchored {
                dropped.get_or_insert(packet.payload);
            }
        }
        self.frames.remove(&timestamp);
        // The frame is resolved; its unanchored protection has served its
        // purpose. Entries must not outlive the frames they guard.
        self.unanchored_timestamps.remove(&timestamp);
        self.close_timestamp(timestamp);
        self.consumed = Some(last);
        self.cursor = boundary_known.then_some(last + 1);

        Some(if complete {
            FrameVerdict::Complete(CompletedFrame {
                timestamp,
                packets: payloads,
                head_anchored,
            })
        } else {
            FrameVerdict::Dropped {
                timestamp,
                reason: DropReason::Incomplete,
                packet: dropped,
            }
        })
    }

    pub fn poll(&mut self, now: Instant) -> Vec<FrameVerdict> {
        let mut result = Vec::new();
        while self.next_deadline().is_some_and(|deadline| now >= deadline) {
            // The forced resolution never fails: an incomplete frame is a
            // drop verdict, which is still progress out of the buffer.
            if let Some(verdict) = self.resolve_leading(false) {
                result.push(verdict);
            } else {
                break;
            }
        }
        result
    }
}

#[cfg(test)]
mod tests;
