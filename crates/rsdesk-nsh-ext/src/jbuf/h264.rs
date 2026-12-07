//! H.264 depayloading; the RTP frame buffer itself is codec-independent.

use bytes::Bytes;
use webrtc::rtp::codecs::h264::{FUA_NALU_TYPE, H264Packet, NALU_TYPE_BITMASK, STAPA_NALU_TYPE};
use webrtc::rtp::packetizer::Depacketizer as _;

const IDR_NALU_TYPE: u8 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssembleError {
    MalformedPayload,
    Depacketize,
}

/// A STAP-A ends on a member boundary and contains only complete NAL units.
/// The upstream rtp 0.14 STAP-A parser indexes its length field without a
/// bounds check, so validation must happen before calling it.
fn valid_stap_a(packet: &[u8]) -> bool {
    let mut offset = 1;
    if offset == packet.len() {
        return false;
    }
    while offset < packet.len() {
        if offset + 2 > packet.len() {
            return false;
        }
        let len = u16::from_be_bytes([packet[offset], packet[offset + 1]]) as usize;
        offset += 2;
        if len == 0 || offset + len > packet.len() {
            return false;
        }
        if packet[offset] & 0x80 != 0 || !(1..=23).contains(&(packet[offset] & NALU_TYPE_BITMASK)) {
            return false;
        }
        offset += len;
    }
    true
}

/// Assemble a validated access unit into Annex-B and report whether it has
/// an IDR. Missing or malformed FU-A starts/ends make the whole unit unsafe.
pub fn assemble_annexb(packets: &[Bytes]) -> Result<(Vec<u8>, bool), AssembleError> {
    let mut fu: Option<u8> = None;
    let mut idr = false;
    for packet in packets {
        let Some(&header) = packet.first() else {
            return Err(AssembleError::MalformedPayload);
        };
        if header & 0x80 != 0 {
            return Err(AssembleError::MalformedPayload);
        }
        let nal_type = header & NALU_TYPE_BITMASK;
        match nal_type {
            1..=23 if fu.is_none() => idr |= nal_type == IDR_NALU_TYPE,
            STAPA_NALU_TYPE if fu.is_none() && valid_stap_a(packet) => {
                let mut offset = 1;
                while offset < packet.len() {
                    let len = u16::from_be_bytes([packet[offset], packet[offset + 1]]) as usize;
                    offset += 2;
                    idr |= packet[offset] & NALU_TYPE_BITMASK == IDR_NALU_TYPE;
                    offset += len;
                }
            }
            FUA_NALU_TYPE if packet.len() > 2 => {
                let flags = packet[1];
                let start = flags & 0x80 != 0;
                let end = flags & 0x40 != 0;
                let kind = flags & NALU_TYPE_BITMASK;
                let identity = (header & 0xe0) | kind;
                if flags & 0x20 != 0 || start && end || !(1..=23).contains(&kind) {
                    return Err(AssembleError::MalformedPayload);
                }
                if start {
                    if fu.replace(identity).is_some() {
                        return Err(AssembleError::MalformedPayload);
                    }
                } else if fu != Some(identity) {
                    return Err(AssembleError::MalformedPayload);
                }
                idr |= kind == IDR_NALU_TYPE;
                if end {
                    fu = None;
                }
            }
            _ => return Err(AssembleError::MalformedPayload),
        }
    }
    if fu.is_some() || packets.is_empty() {
        return Err(AssembleError::MalformedPayload);
    }

    let mut depacketizer = H264Packet::default();
    let mut out = Vec::new();
    for packet in packets {
        let chunk = depacketizer
            .depacketize(packet)
            .map_err(|_| AssembleError::Depacketize)?;
        out.extend_from_slice(&chunk);
    }
    if out.is_empty() {
        return Err(AssembleError::MalformedPayload);
    }
    Ok((out, idr))
}
