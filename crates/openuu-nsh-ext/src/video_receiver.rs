//! H.264 receiver pipeline shared by the track handler and stream tests.

use std::time::{Duration, Instant};

use crate::jbuf::h264::{ValidatedAccessUnit, is_keyframe_packet};
use crate::jbuf::keygate::{DEFAULT_PLI_INTERVAL, GateAction, KeyframeGate};
use crate::jbuf::nack::Nacks;
use crate::jbuf::{FrameVerdict, JitterBuffer, JitterConfig, RtpIn};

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
    Frame { timestamp: u32, annex_b: Vec<u8> },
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
    fn repairs(&self) -> bool {
        self.gate.is_synced() || self.gate.is_keyframe_arriving()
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
        if self.gate.poll(now) {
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
        if !self.gate.is_synced() {
            return None;
        }
        let last = self.last_activity?;
        Some(last + IDLE_PLI_INTERVAL)
    }

    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        [
            self.buffer.next_deadline(),
            self.gate.next_deadline(now),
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

    use super::*;

    fn take_frame(events: Vec<VideoEvent>) -> Vec<u8> {
        events
            .into_iter()
            .find_map(|event| match event {
                VideoEvent::Frame { annex_b, .. } => Some(annex_b),
                VideoEvent::RequestKeyframe | VideoEvent::Nack(_) => None,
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
