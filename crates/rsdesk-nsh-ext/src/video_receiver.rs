//! H.264 receiver pipeline shared by the track handler and stream tests.

use std::time::{Duration, Instant};

use crate::jbuf::h264::assemble_annexb;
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

impl RtpClock {
    pub fn pts_us(&mut self, timestamp: u32) -> i64 {
        if let Some(previous) = self.previous {
            // A normal u32 wrap is positive in the signed half-range. If the
            // sender's clock jumps backward, keep the timeline monotonic.
            let delta = (timestamp.wrapping_sub(previous) as i32).max(1);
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
    last_packet: Option<Instant>,
    last_idle_pli: Option<Instant>,
}

impl VideoReceiver {
    pub fn new(config: JitterConfig) -> Self {
        Self {
            buffer: JitterBuffer::new(config),
            gate: KeyframeGate::default(),
            last_packet: None,
            last_idle_pli: None,
        }
    }

    pub fn push(&mut self, packet: RtpIn, now: Instant) -> Vec<VideoEvent> {
        self.last_packet = Some(now);
        let verdicts = self.buffer.push(packet, now);
        self.handle(verdicts, now)
    }

    pub fn poll(&mut self, now: Instant) -> Vec<VideoEvent> {
        let verdicts = self.buffer.poll(now);
        let mut events = self.handle(verdicts, now);
        if self.gate.poll(now) {
            events.push(VideoEvent::RequestKeyframe);
        } else if self.idle_deadline().is_some_and(|deadline| now >= deadline) {
            // A completely lost last frame leaves no sequence gap to see.
            // During long silence, probe for an IDR even when synchronized.
            self.last_idle_pli = Some(now);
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
        let last = self.last_packet?;
        Some(self.last_idle_pli.map_or(last, |pli| last.max(pli)) + IDLE_PLI_INTERVAL)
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
                FrameVerdict::Complete(frame) => match assemble_annexb(&frame.packets) {
                    Ok((annex_b, idr)) => {
                        let decision = self.gate.on_frame(idr, now);
                        if decision.request_keyframe {
                            events.push(VideoEvent::RequestKeyframe);
                        }
                        if decision.action == GateAction::Decode {
                            events.push(VideoEvent::Frame {
                                timestamp: frame.timestamp,
                                annex_b,
                            });
                        }
                    }
                    Err(_) => {
                        if self.gate.on_loss(now).request_keyframe {
                            events.push(VideoEvent::RequestKeyframe);
                        }
                    }
                },
                FrameVerdict::Dropped { .. } => {
                    // A predictive H.264 decoder must not receive further
                    // inter frames after any loss until an IDR restores its
                    // reference state (RFC 6184 / RFC 4585 PLI).
                    if self.gate.on_loss(now).request_keyframe {
                        events.push(VideoEvent::RequestKeyframe);
                    }
                }
            }
        }
        events
    }
}
