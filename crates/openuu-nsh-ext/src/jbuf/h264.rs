//! H.264 depayloading; the RTP frame buffer itself is codec-independent.

use bytes::Bytes;
use webrtc::rtp::codecs::h264::{
    AUD_NALU_TYPE, FILLER_NALU_TYPE, FUA_NALU_TYPE, NALU_REF_IDC_BITMASK, NALU_TYPE_BITMASK,
    PPS_NALU_TYPE, SPS_NALU_TYPE, STAPA_NALU_TYPE,
};

const IDR_NALU_TYPE: u8 = 5;
const SEI_NALU_TYPE: u8 = 6;

/// Slice and parameter-set headers needed for validation never exceed a few
/// bytes; 64 covers any plausible Exp-Golomb prefix without copying whole
/// payloads.
const HEAD_PREFIX_LEN: usize = 64;
/// Real encoders emit tens of slices per frame at most. The cap bounds
/// per-NAL metadata allocations against hostile STAP-A aggregation packets.
const MAX_NALS_PER_ACCESS_UNIT: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssembleError {
    MalformedPayload,
}

/// What the validation pass proved about one packet; the assembly pass uses
/// this layout instead of re-validating.
enum Entry {
    Single,
    Stap { members: Vec<(usize, usize)> },
    FuStart { header: u8 },
    FuMiddle,
}

struct NalInfo {
    nal_type: u8,
    nal_ref_idc: u8,
    /// RBSP bytes from the start of the NAL unit, truncated to the short
    /// prefix the slice/parameter-set validation actually reads.
    head: Vec<u8>,
}

/// Remove emulation-prevention bytes and parse Exp-Golomb values.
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

fn head_prefix(bytes: &[u8]) -> Vec<u8> {
    bytes[..bytes.len().min(HEAD_PREFIX_LEN)].to_vec()
}

/// A complete access unit whose RTP payload structure has been validated.
pub(crate) struct ValidatedAccessUnit<'a> {
    packets: &'a [Bytes],
    entries: Vec<Entry>,
    input_bytes: usize,
    idr: bool,
    nals: Vec<NalInfo>,
}

impl<'a> ValidatedAccessUnit<'a> {
    pub(crate) fn parse(packets: &'a [Bytes]) -> Result<Self, AssembleError> {
        if packets.is_empty() {
            return Err(AssembleError::MalformedPayload);
        }
        let mut entries = Vec::with_capacity(packets.len());
        let mut fu: Option<u8> = None;
        let mut any_idr = false;
        let mut other_vcl = false;
        let mut nals: Vec<NalInfo> = Vec::new();
        let mut input_bytes = 0usize;
        for packet in packets {
            input_bytes = input_bytes.saturating_add(packet.len());
            let Some(&header) = packet.first() else {
                return Err(AssembleError::MalformedPayload);
            };
            if header & 0x80 != 0 {
                return Err(AssembleError::MalformedPayload);
            }
            let nal_type = header & NALU_TYPE_BITMASK;
            if fu.is_some() && nal_type != FUA_NALU_TYPE {
                return Err(AssembleError::MalformedPayload);
            }
            match nal_type {
                1..=23 if fu.is_none() => {
                    if nal_type != AUD_NALU_TYPE && packet.len() < 3 {
                        return Err(AssembleError::MalformedPayload);
                    }
                    any_idr |= nal_type == IDR_NALU_TYPE;
                    other_vcl |= matches!(nal_type, 1..=4);
                    if nals.len() >= MAX_NALS_PER_ACCESS_UNIT {
                        return Err(AssembleError::MalformedPayload);
                    }
                    nals.push(NalInfo {
                        nal_type,
                        nal_ref_idc: header & NALU_REF_IDC_BITMASK,
                        head: head_prefix(&packet[1..]),
                    });
                    entries.push(Entry::Single);
                }
                STAPA_NALU_TYPE if fu.is_none() => {
                    let mut members = Vec::new();
                    let mut offset = 1;
                    if offset == packet.len() {
                        return Err(AssembleError::MalformedPayload);
                    }
                    while offset < packet.len() {
                        if offset + 2 > packet.len() {
                            return Err(AssembleError::MalformedPayload);
                        }
                        let len = u16::from_be_bytes([packet[offset], packet[offset + 1]]) as usize;
                        offset += 2;
                        if len == 0 || offset + len > packet.len() {
                            return Err(AssembleError::MalformedPayload);
                        }
                        let member_header = packet[offset];
                        let member_type = member_header & NALU_TYPE_BITMASK;
                        if member_header & 0x80 != 0 || !(1..=23).contains(&member_type) {
                            return Err(AssembleError::MalformedPayload);
                        }
                        members.push((offset, len));
                        any_idr |= member_type == IDR_NALU_TYPE;
                        other_vcl |= matches!(member_type, 1..=4);
                        if nals.len() >= MAX_NALS_PER_ACCESS_UNIT {
                            return Err(AssembleError::MalformedPayload);
                        }
                        nals.push(NalInfo {
                            nal_type: member_type,
                            nal_ref_idc: member_header & NALU_REF_IDC_BITMASK,
                            head: head_prefix(&packet[offset + 1..offset + len]),
                        });
                        offset += len;
                    }
                    entries.push(Entry::Stap { members });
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
                        any_idr |= kind == IDR_NALU_TYPE;
                        other_vcl |= matches!(kind, 1..=4);
                        if nals.len() >= MAX_NALS_PER_ACCESS_UNIT {
                            return Err(AssembleError::MalformedPayload);
                        }
                        nals.push(NalInfo {
                            nal_type: kind,
                            nal_ref_idc: header & NALU_REF_IDC_BITMASK,
                            head: head_prefix(&packet[2..]),
                        });
                        entries.push(Entry::FuStart { header: identity });
                    } else {
                        if fu != Some(identity) {
                            return Err(AssembleError::MalformedPayload);
                        }
                        entries.push(Entry::FuMiddle);
                    }
                    if end {
                        fu = None;
                    }
                }
                _ => return Err(AssembleError::MalformedPayload),
            }
        }
        if fu.is_some() {
            return Err(AssembleError::MalformedPayload);
        }
        Ok(Self {
            packets,
            entries,
            input_bytes,
            idr: any_idr && !other_vcl,
            nals,
        })
    }

    /// True when every VCL slice in the unit is an IDR slice. Mixed
    /// IDR+predictive units are not decoder entry points: their predictive
    /// slices reference the very chain a keyframe is supposed to reset.
    pub(crate) fn is_idr(&self) -> bool {
        self.idr
    }

    /// True only for a self-contained H.264 entry point: parseable SPS/PPS
    /// precede every slice, the first slice's pps_id chains to an included
    /// PPS and that PPS chains to an included SPS, all slices are IDR, and
    /// the first slice starts at macroblock zero. Frames that cannot be
    /// proven complete by sequence order must not be decoded unless they
    /// pass this check.
    pub(crate) fn self_contained_idr(&self) -> bool {
        if !self.idr || self.nals.is_empty() {
            return false;
        }
        // Parameter sets use last-definition-wins semantics: a decoder keeps
        // the most recent set for each id, so validation must too. Ranges
        // come from H.264: sps id 0–31, pps id 0–255.
        let mut sps_ids: std::collections::HashMap<u64, ()> = std::collections::HashMap::new();
        let mut pps_chain: std::collections::HashMap<u64, u64> = std::collections::HashMap::new();
        let mut saw_vcl = false;
        let mut slice_chains = Vec::new();
        for nal in &self.nals {
            match nal.nal_type {
                SPS_NALU_TYPE | PPS_NALU_TYPE | IDR_NALU_TYPE if nal.nal_ref_idc == 0 => {
                    return false;
                }
                SPS_NALU_TYPE => {
                    if saw_vcl {
                        return false;
                    }
                    // SPS bodies begin with profile/constraint/level bytes;
                    // seq_parameter_set_id is the first Exp-Golomb value.
                    if nal.head.len() < 4 {
                        return false;
                    }
                    let rbsp = unescape_prefix(&nal.head[3..]);
                    let mut reader = BitReader::from_rbsp(&rbsp);
                    let Some(sps_id) = reader.ue() else {
                        return false;
                    };
                    if sps_id > 31 {
                        return false;
                    }
                    sps_ids.insert(sps_id, ());
                }
                PPS_NALU_TYPE => {
                    if saw_vcl {
                        return false;
                    }
                    let rbsp = unescape_prefix(&nal.head);
                    let mut reader = BitReader::from_rbsp(&rbsp);
                    let (Some(pps_id), Some(sps_id)) = (reader.ue(), reader.ue()) else {
                        return false;
                    };
                    if pps_id > 255 || sps_id > 31 {
                        return false;
                    }
                    pps_chain.insert(pps_id, sps_id);
                }
                // Filler data is legal in Baseline streams and explicitly
                // ignorable; it must not disqualify an entry point.
                AUD_NALU_TYPE | SEI_NALU_TYPE | FILLER_NALU_TYPE => {}
                IDR_NALU_TYPE => {
                    saw_vcl = true;
                    // Every IDR slice must be provable, not just the first:
                    // a later slice referencing a missing parameter set is
                    // exactly as undecodable as a first one would be.
                    let rbsp = unescape_prefix(&nal.head);
                    let mut reader = BitReader::from_rbsp(&rbsp);
                    let first_mb = reader.ue();
                    let slice_type = reader.ue();
                    let pps_id = reader.ue();
                    if !matches!(slice_type, Some(2 | 4 | 7 | 9)) {
                        return false;
                    }
                    let Some(pps_id) = pps_id else {
                        return false;
                    };
                    if pps_id > 255 {
                        return false;
                    }
                    if slice_chains.is_empty() && first_mb != Some(0) {
                        return false;
                    }
                    slice_chains.push(pps_id);
                }
                _ => return false,
            }
        }
        if !saw_vcl || sps_ids.is_empty() || slice_chains.is_empty() {
            return false;
        }
        // Every slice must reference a parameter set this unit actually
        // carries, and that set must chain to an included SPS — presence of
        // any SPS/PPS bytes is not proof of a usable decoder configuration.
        slice_chains.iter().all(|slice_pps| {
            pps_chain
                .get(slice_pps)
                .is_some_and(|sps_id| sps_ids.contains_key(sps_id))
        })
    }

    /// Assemble the validated unit into Annex-B in a single copy. The
    /// validation pass already proved every offset used here, so no
    /// re-parsing (and no second copy through the rtp depacketizer) is
    /// needed; output size stays proportional to the input.
    pub(crate) fn write_annexb(&self, out: &mut Vec<u8>) -> Result<(), AssembleError> {
        out.clear();
        out.reserve(self.input_bytes + 4 * self.nals.len());
        for (packet, entry) in self.packets.iter().zip(self.entries.iter()) {
            match entry {
                Entry::Single => {
                    out.extend_from_slice(&[0, 0, 0, 1]);
                    out.extend_from_slice(packet);
                }
                Entry::Stap { members } => {
                    for &(offset, len) in members {
                        out.extend_from_slice(&[0, 0, 0, 1]);
                        out.extend_from_slice(&packet[offset..offset + len]);
                    }
                }
                Entry::FuStart { header } => {
                    out.extend_from_slice(&[0, 0, 0, 1]);
                    out.push(*header);
                    out.extend_from_slice(&packet[2..]);
                }
                Entry::FuMiddle => {
                    out.extend_from_slice(&packet[2..]);
                }
            }
        }
        if out.is_empty() {
            return Err(AssembleError::MalformedPayload);
        }
        Ok(())
    }
}
