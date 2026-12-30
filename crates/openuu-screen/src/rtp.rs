//! The screen stream's frames in RTP payloads on the H.264 video track. A payload that starts with
//! NAL unit type 31, which H.264 leaves unused, is a piece of a screen frame; the second byte says
//! whether it is the first piece and whether the frame starts the stream over.

use crate::format::is_refresh;

pub const NAL: u8 = 31;
const FIRST: u8 = 1;
const REFRESH: u8 = 2;
const HEADER: usize = 2;

/// Cuts a frame into payloads of at most `most` bytes.
pub fn payloads(frame: &[u8], most: usize) -> impl Iterator<Item = Vec<u8>> + '_ {
    let refresh = if is_refresh(frame) { REFRESH } else { 0 };
    frame
        .chunks(most.saturating_sub(HEADER).max(1))
        .enumerate()
        .map(move |(index, chunk)| {
            let first = if index == 0 { FIRST } else { 0 };
            let mut payload = Vec::with_capacity(HEADER + chunk.len());
            payload.extend_from_slice(&[NAL, first | refresh]);
            payload.extend_from_slice(chunk);
            payload
        })
}

pub fn is_screen(payload: &[u8]) -> bool {
    payload.len() >= HEADER && payload[0] == NAL
}

/// Whether the payload is part of a frame that starts the stream over.
pub fn is_refresh_payload(payload: &[u8]) -> bool {
    is_screen(payload) && payload[1] & REFRESH != 0
}

/// The frame carried by its payloads in order, when they are exactly one whole frame.
pub fn assemble<P: AsRef<[u8]>>(payloads: &[P]) -> Option<Vec<u8>> {
    let mut frame = Vec::new();
    for (index, payload) in payloads.iter().enumerate() {
        let payload = payload.as_ref();
        if !is_screen(payload) || (payload[1] & FIRST != 0) != (index == 0) {
            return None;
        }
        frame.extend_from_slice(&payload[HEADER..]);
    }
    (!frame.is_empty()).then_some(frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_survive_being_cut() {
        let frame: Vec<u8> = [1, 1]
            .into_iter()
            .chain((0..5000).map(|i| i as u8))
            .collect();
        let payloads: Vec<_> = payloads(&frame, 1180).collect();
        assert_eq!(payloads.len(), 5);
        assert!(
            payloads
                .iter()
                .all(|p| p.len() <= 1180 && is_refresh_payload(p))
        );
        assert_eq!(assemble(&payloads).as_deref(), Some(&frame[..]));
        // A missing head or a second head is not a frame.
        assert_eq!(assemble(&payloads[1..]), None);
        let twice = [payloads[0].clone(), payloads[0].clone()];
        assert_eq!(assemble(&twice), None);
        assert!(!is_screen(&[0x61, 0]));
    }
}
