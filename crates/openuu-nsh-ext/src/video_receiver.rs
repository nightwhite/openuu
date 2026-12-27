//! H.264 receiver pipeline shared by the track handler and stream tests.

use std::time::{Duration, Instant};

use crate::jbuf::h264::ValidatedAccessUnit;
use crate::jbuf::keygate::{GateAction, KeyframeGate};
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

pub enum VideoEvent {
    Frame { timestamp: u32, annex_b: Vec<u8> },
    RequestKeyframe,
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

pub struct VideoReceiver {
    buffer: JitterBuffer,
    gate: KeyframeGate,
    needs_parameters: bool,
    last_activity: Option<Instant>,
    annex_b_scratch: Vec<u8>,
}

impl VideoReceiver {
    pub fn new(config: JitterConfig) -> Self {
        Self {
            buffer: JitterBuffer::new(config),
            gate: KeyframeGate::default(),
            needs_parameters: false,
            last_activity: None,
            annex_b_scratch: Vec::new(),
        }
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
        let progress = self.buffer.last_progress();
        let verdicts = self.buffer.push(packet, now);
        if self.buffer.last_progress() != progress || !verdicts.is_empty() {
            self.observe_activity(now);
        }
        self.handle(verdicts, now)
    }

    pub fn poll(&mut self, now: Instant) -> Vec<VideoEvent> {
        let verdicts = self.buffer.poll(now);
        if !verdicts.is_empty() {
            self.observe_activity(now);
        }
        let mut events = self.handle(verdicts, now);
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
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn handle(&mut self, verdicts: Vec<FrameVerdict>, now: Instant) -> Vec<VideoEvent> {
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
                VideoEvent::RequestKeyframe => None,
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
