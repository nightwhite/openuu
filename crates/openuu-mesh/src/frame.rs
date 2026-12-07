//! OMR (openuu mesh relay) framing: the only bytes a relay ever handles.
//!
//! Wire format (20-byte header):
//!
//! ```text
//!   0..4   magic "OMR\x01"  (protocol version embedded in the magic —
//!                          a version bump is a new magic, old relays drop it)
//!   4..20  target RouteKey  (16 bytes, see model::RouteKey)
//!   20..   wireguard datagram, forwarded verbatim; handshake indexes may be
//!          inspected for bounded, untrusted session observations
//! ```
//!
//! Design notes:
//!
//! - **End-to-end.** The payload is a complete WireGuard datagram of the
//!   peer-to-peer session. The relay strips the header and forwards the rest
//!   byte-identically; there is no decrypt/re-encrypt path anywhere in this
//!   crate. (meshnet kept a legacy server-side decrypt-route-reencrypt path
//!   that could read plaintext; that design is explicitly not inherited.)
//! - **No sender field.** Authentication of the payload is WireGuard's job
//!   (the receiver's noise session verifies it). Sender validation on the
//!   relay is an anti-abuse control (`relay` module), not a routing input.
//! - **Everything** a peer sends via the relay path is framed — handshake
//!   initiations, rekeys, timer-driven keepalives included. meshnet's history
//!   shows what happens when only data packets get the relay header: bare
//!   rekey packets hit the relay, get mis-classified as direct peer traffic
//!   and poison endpoint state. Framing is therefore applied at the single
//!   egress choke point in `node`, never ad-hoc.
//! - Recognition is by magic prefix. WireGuard message types are 1..=4 in the
//!   first byte followed by three zero bytes, so "OMR\x01" cannot collide
//!   with any valid WireGuard datagram.

use crate::model::RouteKey;

pub const FRAME_MAGIC: [u8; 4] = *b"OMR\x01";
pub const FRAME_HEADER_LEN: usize = 4 + 16;

/// Wrap a WireGuard datagram for relay transport to `target`.
pub fn encode(target: &RouteKey, wireguard_datagram: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(FRAME_HEADER_LEN + wireguard_datagram.len());
    out.extend_from_slice(&FRAME_MAGIC);
    out.extend_from_slice(&target.0);
    out.extend_from_slice(wireguard_datagram);
    out
}

/// If `buf` is an OMR frame, return the target key and the inner WireGuard
/// datagram. Anything else — including truncated headers — is `None`.
pub fn decode(buf: &[u8]) -> Option<(RouteKey, &[u8])> {
    if buf.len() > FRAME_HEADER_LEN && buf[..4] == FRAME_MAGIC {
        let mut key = [0u8; 16];
        key.copy_from_slice(&buf[4..20]);
        Some((RouteKey(key), &buf[FRAME_HEADER_LEN..]))
    } else {
        None
    }
}

pub fn is_frame(buf: &[u8]) -> bool {
    buf.len() > FRAME_HEADER_LEN && buf[..4] == FRAME_MAGIC
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let key = RouteKey([7u8; 16]);
        let wg = [1u8, 0, 0, 0, 9, 9, 9, 9];
        let frame = encode(&key, &wg);
        assert_eq!(frame.len(), FRAME_HEADER_LEN + wg.len());
        let (k, payload) = decode(&frame).unwrap();
        assert_eq!(k, key);
        assert_eq!(payload, &wg);
    }

    #[test]
    fn rejects_non_frames() {
        assert!(!is_frame(&[1, 0, 0, 0, 9, 9])); // wireguard handshake init
        assert!(decode(b"OMR\x01").is_none()); // truncated header
        assert!(decode(b"OMR\x01xxxxxxxxxxxxxxxx").is_none()); // header but no payload
        assert!(decode(b"garbage...............!").is_none());
    }

    #[test]
    fn magic_cannot_collide_with_wireguard() {
        // WG data packet: type 4 LE + receiver index.
        let wg_data = [4u8, 0, 0, 0, 1, 2, 3, 4];
        assert!(!is_frame(&wg_data));
        // 'O' = 0x4f is not a valid WG message type and the following bytes
        // are non-zero, so neither direction of confusion is possible.
        assert_ne!(FRAME_MAGIC[0], 1);
        assert_ne!(FRAME_MAGIC[0], 4);
    }
}
