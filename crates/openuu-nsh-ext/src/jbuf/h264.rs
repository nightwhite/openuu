//! H.264 depayloading; the RTP frame buffer itself is codec-independent.

use bytes::Bytes;
use webrtc::rtp::codecs::h264::{FUA_NALU_TYPE, H264Packet, NALU_TYPE_BITMASK, STAPA_NALU_TYPE};
use webrtc::rtp::packetizer::Depacketizer as _;

const IDR_NALU_TYPE: u8 = 5;
const SEI_NALU_TYPE: u8 = 6;
const SPS_NALU_TYPE: u8 = 7;
const PPS_NALU_TYPE: u8 = 8;
const AUD_NALU_TYPE: u8 = 9;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssembleError {
    MalformedPayload,
    Depacketize,
}

struct NalInfo {
    nal_type: u8,
    nal_ref_idc: u8,
    /// RBSP bytes from the start of the NAL unit, when this unit can carry a
    /// slice header (FU-A only for the first fragment).
    head: Vec<u8>,
}

/// A STAP-A ends on a member boundary and contains only complete NAL units.
/// The upstream rtp 0.14 STAP-A parser indexes its length field without a
/// bounds check, so validation must happen before calling it.
fn stap_a_members(packet: &[u8]) -> Option<Vec<NalInfo>> {
    let mut offset = 1;
    let mut members = Vec::new();
    if offset == packet.len() {
        return None;
    }
    while offset < packet.len() {
        if offset + 2 > packet.len() {
            return None;
        }
        let len = u16::from_be_bytes([packet[offset], packet[offset + 1]]) as usize;
        offset += 2;
        if len == 0 || offset + len > packet.len() {
            return None;
        }
        let header = packet[offset];
        let nal_type = header & NALU_TYPE_BITMASK;
        if header & 0x80 != 0 || !(1..=23).contains(&nal_type) {
            return None;
        }
        members.push(NalInfo {
            nal_type,
            nal_ref_idc: header & 0x60,
            head: packet[offset + 1..offset + len].to_vec(),
        });
        offset += len;
    }
    Some(members)
}

/// Remove emulation-prevention bytes and parse Exp-Golomb values from the
/// start of a slice NAL unit.
struct BitReader {
    bits: Vec<u8>,
    position: usize,
}

impl BitReader {
    fn from_rbsp(input: &[u8]) -> Self {
        let mut bits = Vec::new();
        for byte in input {
            bits.extend((0..8).rev().map(|bit| (byte >> bit) & 1));
        }
        Self { bits, position: 0 }
    }

    /// Read one Exp-Golomb value, rejecting truncated or hostile inputs
    /// (more than 31 leading zeros).
    fn ue(&mut self) -> Option<u64> {
        let mut zeros = 0u32;
        loop {
            if self.position >= self.bits.len() {
                return None;
            }
            let bit = self.bits[self.position];
            self.position += 1;
            if bit == 1 {
                break;
            }
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        if self.position + zeros as usize > self.bits.len() {
            return None;
        }
        let mut suffix = 0u64;
        for _ in 0..zeros {
            suffix = (suffix << 1) | u64::from(self.bits[self.position]);
            self.position += 1;
        }
        Some((1u64 << zeros) - 1 + suffix)
    }
}

/// Strip emulation-prevention bytes from a NAL payload fragment.
fn unescape_prefix(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut zeros = 0;
    for &byte in input {
        if byte == 3 && zeros >= 2 {
            zeros = 0;
            continue;
        }
        if byte == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
        out.push(byte);
    }
    out
}

/// A complete access unit whose RTP payload structure has been validated.
pub(crate) struct ValidatedAccessUnit<'a> {
    packets: &'a [Bytes],
    idr: bool,
    nals: Vec<NalInfo>,
}

impl<'a> ValidatedAccessUnit<'a> {
    pub(crate) fn parse(packets: &'a [Bytes]) -> Result<Self, AssembleError> {
        let mut fu: Option<u8> = None;
        let mut idr = false;
        let mut nals = Vec::new();
        for packet in packets {
            let Some(&header) = packet.first() else {
                return Err(AssembleError::MalformedPayload);
            };
            if header & 0x80 != 0 {
                return Err(AssembleError::MalformedPayload);
            }
            let nal_type = header & NALU_TYPE_BITMASK;
            match nal_type {
                1..=23 if fu.is_none() => {
                    idr |= nal_type == IDR_NALU_TYPE;
                    nals.push(NalInfo {
                        nal_type,
                        nal_ref_idc: header & 0x60,
                        head: packet[1..].to_vec(),
                    });
                }
                STAPA_NALU_TYPE if fu.is_none() => {
                    let members = stap_a_members(packet).ok_or(AssembleError::MalformedPayload)?;
                    idr |= members
                        .iter()
                        .any(|member| member.nal_type == IDR_NALU_TYPE);
                    nals.extend(members);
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
                        nals.push(NalInfo {
                            nal_type: kind,
                            nal_ref_idc: header & 0x60,
                            head: packet[2..].to_vec(),
                        });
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
        Ok(Self { packets, idr, nals })
    }

    pub(crate) fn is_idr(&self) -> bool {
        self.idr
    }

    /// True only for a self-contained H.264 entry point: SPS/PPS precede
    /// every slice, all slices are IDR, and the first slice starts at
    /// macroblock zero. Frames that cannot be proven complete by sequence
    /// order must not be decoded unless they pass this check.
    pub(crate) fn self_contained_idr(&self) -> bool {
        if self.nals.is_empty() {
            return false;
        }
        let mut sps = false;
        let mut pps = false;
        let mut saw_vcl = false;
        let mut first_vcl_validated = false;
        for nal in &self.nals {
            match nal.nal_type {
                SPS_NALU_TYPE | PPS_NALU_TYPE | IDR_NALU_TYPE if nal.nal_ref_idc == 0 => {
                    return false;
                }
                SPS_NALU_TYPE => {
                    if saw_vcl {
                        return false;
                    }
                    sps = true;
                }
                PPS_NALU_TYPE => {
                    if saw_vcl {
                        return false;
                    }
                    pps = true;
                }
                AUD_NALU_TYPE | SEI_NALU_TYPE => {}
                IDR_NALU_TYPE => {
                    saw_vcl = true;
                    if !first_vcl_validated {
                        first_vcl_validated = true;
                        let rbsp = unescape_prefix(&nal.head);
                        let mut reader = BitReader::from_rbsp(&rbsp);
                        let first_mb = reader.ue();
                        let slice_type = reader.ue();
                        let pps_id = reader.ue();
                        if first_mb != Some(0) {
                            return false;
                        }
                        if !matches!(slice_type, Some(2 | 4 | 7 | 9)) {
                            return false;
                        }
                        if pps_id.is_none() {
                            return false;
                        }
                    }
                }
                _ => return false,
            }
        }
        sps && pps && saw_vcl
    }

    pub(crate) fn write_annexb(&self, out: &mut Vec<u8>) -> Result<(), AssembleError> {
        out.clear();
        let mut depacketizer = H264Packet::default();
        for packet in self.packets {
            let chunk = depacketizer
                .depacketize(packet)
                .map_err(|_| AssembleError::Depacketize)?;
            out.extend_from_slice(&chunk);
        }
        if out.is_empty() {
            return Err(AssembleError::MalformedPayload);
        }
        Ok(())
    }
}

/// Assemble a validated access unit into Annex-B and report whether it has
/// an IDR. Missing or malformed FU-A starts/ends make the whole unit unsafe.
pub fn assemble_annexb(packets: &[Bytes]) -> Result<(Vec<u8>, bool), AssembleError> {
    let access_unit = ValidatedAccessUnit::parse(packets)?;
    let mut out = Vec::new();
    access_unit.write_annexb(&mut out)?;
    Ok((out, access_unit.is_idr()))
}
