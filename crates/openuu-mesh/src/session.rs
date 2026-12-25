//! Per-peer WireGuard session management, built on boringtun.
//!
//! # What this layer adds over raw `boringtun::noise::Tunn`
//!
//! boringtun implements one point-to-point WireGuard session — noise IK
//! handshake, transport data, keepalives, cookie replies, and session rotation
//! (rekey after time/bytes, rejection of replayed counters) entirely
//! internally. What it does *not* provide is the multi-peer plumbing a mesh
//! node needs, which is this module's job:
//!
//! 1. **Demultiplexing across session rotation.** Every outgoing WireGuard
//!    datagram carries a 32-bit receiver index chosen by the *receiving*
//!    side. boringtun derives session indices from the `index` passed to
//!    `Tunn::new` as `index << 8`, cycling only the low byte on rekey
//!    (`Handshake::inc_index` in boringtun 0.7.1). We therefore allocate one
//!    unique high-24-bit prefix per peer and demultiplex inbound datagrams by
//!    `receiver_idx >> 8` — stable across every rotation, which is exactly
//!    the correctness property meshnet eventually reached the same way after
//!    relearning it the hard way (their git history: naive full-index lookups
//!    broke on the first rekey).
//! 2. **Inbound handshake initiations carry no usable index** (the initiator
//!    cannot know the responder's). `hi24_of_datagram` returns `None` for
//!    them. The node checks their first MAC and decrypts the sender's key
//!    once, so a stranger's datagram costs the same with any number of peers.
//! 3. **Timed events.** `update_timers` surfaces rekey and keepalive
//!    datagrams. Callers must send them through the *same* relay-framing egress
//!    path as everything else (meshnet lesson #3 — bare timer packets poisoned
//!    relay endpoint state).

use boringtun::noise::rate_limiter::RateLimiter;
use boringtun::noise::{Packet, Tunn, TunnResult};
use boringtun::x25519::{PublicKey, StaticSecret};
use std::net::IpAddr;
use std::sync::Arc;

/// Owned output produced by one session operation.
#[derive(Debug)]
pub enum SessionOutput {
    /// Input consumed without an inner IP packet or outbound datagram.
    /// This can include a keepalive or a cookie reply; it is not used as
    /// proof of endpoint ownership.
    Consumed,
    /// Emit these bytes toward the peer. Never inspect or re-frame here —
    /// the node's egress path decides framing.
    Send(Vec<u8>),
    /// A full inner IP packet was decrypted and authenticated.
    InnerPacket(Vec<u8>),
    /// The datagram was not valid for this session (wrong peer, replay,
    /// corrupted, or unauthenticated). Never learn anything from its source.
    Rejected,
    /// Nothing happened (e.g. timer tick with nothing due).
    Idle,
}

/// One peer's WireGuard session plus the bookkeeping the mesh needs.
pub struct PeerSession {
    tunn: Tunn,
    /// The high-24-bit demux prefix this session was constructed with.
    hi24: u32,
    scratch: Vec<u8>,
}

impl PeerSession {
    /// `hi24` must be unique among all live peers of this node — see module
    /// docs. `keepalive_secs` drives WireGuard persistent keepalive; the
    /// deployment requires < 90 s (NLB idle timeout), 25 s is the WireGuard
    /// convention and a safe default.
    ///
    /// Reject low-order peer keys and a demux prefix that would be truncated
    /// by boringtun's left shift. Keepalives are bounded for the relay's UDP
    /// idle timeout.
    pub fn new(
        local_secret: &[u8; 32],
        peer_public: &[u8; 32],
        hi24: u32,
        keepalive_secs: u16,
    ) -> Result<Self, SessionError> {
        if hi24 >= 1 << 24 {
            return Err(SessionError::InvalidIndex);
        }
        if !(1..=60).contains(&keepalive_secs) {
            return Err(SessionError::InvalidKeepalive);
        }
        let secret = StaticSecret::from(*local_secret);
        let public = PublicKey::from(*peer_public);
        if !secret.diffie_hellman(&public).was_contributory() {
            return Err(SessionError::InvalidPublicKey);
        }
        // The node limits handshakes before they get here. A second limit would
        // ask for a cookie of its own, and a handshake can only carry one.
        let unlimited = Arc::new(RateLimiter::new(&PublicKey::from(&secret), u64::MAX));
        let tunn = Tunn::new(
            secret,
            public,
            None,
            Some(keepalive_secs),
            hi24,
            Some(unlimited),
        );
        Ok(Self {
            tunn,
            hi24,
            scratch: vec![0u8; 2048],
        })
    }

    pub fn hi24(&self) -> u32 {
        self.hi24
    }

    /// Whether packets can be encrypted right away instead of being queued.
    pub fn is_established(&self) -> bool {
        self.tunn.time_since_last_handshake().is_some()
    }

    /// Encrypt one inner IP packet for this peer. Produces either a datagram
    /// to send or (before the first handshake completes) a handshake
    /// initiation; boringtun queues the data packet internally and flushes it
    /// once the session establishes.
    pub fn encrypt_inner(&mut self, ip_packet: &[u8]) -> SessionOutput {
        if ip_packet.len().saturating_add(32) > self.scratch.len() {
            return SessionOutput::Rejected;
        }
        match self.tunn.encapsulate(ip_packet, &mut self.scratch) {
            TunnResult::WriteToNetwork(bytes) => SessionOutput::Send(bytes.to_vec()),
            TunnResult::Done => SessionOutput::Consumed,
            TunnResult::Err(_) => SessionOutput::Rejected,
            // encapsulate never yields WriteToTunnel*
            _ => SessionOutput::Idle,
        }
    }

    /// Feed one inbound datagram (already un-framed if it arrived via relay).
    /// `src_ip` feeds boringtun's cookie/reply rate limiter; pass the real
    /// source IP of the UDP datagram.
    pub fn decrypt_datagram(&mut self, src_ip: IpAddr, datagram: &[u8]) -> SessionOutput {
        if datagram.len() > self.scratch.len() {
            return SessionOutput::Rejected;
        }
        let result = self
            .tunn
            .decapsulate(Some(src_ip), datagram, &mut self.scratch);
        Self::classify(result)
    }

    /// boringtun flushes packets queued during handshake via empty
    /// decapsulate calls; perform them here so callers don't replicate the
    /// idiom.
    pub fn drain_queued(&mut self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            // The scratch buffer is borrowed by decapsulate; copy out before
            // the next iteration overwrites it.
            let produced = match self.tunn.decapsulate(None, &[], &mut self.scratch) {
                TunnResult::WriteToNetwork(bytes) => Some(bytes.to_vec()),
                _ => None,
            };
            match produced {
                Some(bytes) => out.push(bytes),
                None => break,
            }
        }
        out
    }

    /// Timer-driven output: rekeys, keepalives, retransmissions. Must be
    /// called periodically (meshnet used a 1 s tick, which is also fine here).
    pub fn update_timers(&mut self) -> SessionOutput {
        match self.tunn.update_timers(&mut self.scratch) {
            TunnResult::WriteToNetwork(bytes) => SessionOutput::Send(bytes.to_vec()),
            _ => SessionOutput::Idle,
        }
    }

    /// Force a fresh handshake initiation, e.g. to probe a direct candidate.
    /// `force_resend` mirrors boringtun: even if a handshake is in progress.
    pub fn initiate_handshake(&mut self, force: bool) -> SessionOutput {
        match self
            .tunn
            .format_handshake_initiation(&mut self.scratch, force)
        {
            TunnResult::WriteToNetwork(bytes) => SessionOutput::Send(bytes.to_vec()),
            TunnResult::Done => SessionOutput::Idle,
            TunnResult::Err(_) => SessionOutput::Rejected,
            _ => SessionOutput::Idle,
        }
    }

    /// Counters and handshake timing as reported by boringtun.
    pub fn stats(&self) -> SessionStats {
        let (since_last_handshake, tx, rx, loss, rtt_ms) = self.tunn.stats();
        SessionStats {
            since_last_handshake,
            tx_bytes: tx,
            rx_bytes: rx,
            loss_estimate: loss,
            last_handshake_rtt_ms: rtt_ms,
        }
    }

    fn classify(result: TunnResult<'_>) -> SessionOutput {
        match result {
            TunnResult::Done => SessionOutput::Consumed,
            TunnResult::WriteToNetwork(bytes) => SessionOutput::Send(bytes.to_vec()),
            TunnResult::WriteToTunnelV4(bytes, _) | TunnResult::WriteToTunnelV6(bytes, _) => {
                SessionOutput::InnerPacket(bytes.to_vec())
            }
            TunnResult::Err(_) => SessionOutput::Rejected,
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SessionError {
    #[error("WireGuard peer public key has low order")]
    InvalidPublicKey,
    #[error("WireGuard peer index exceeds 24 bits")]
    InvalidIndex,
    #[error("keepalive must be between 1 and 60 seconds")]
    InvalidKeepalive,
}

#[derive(Debug, Clone, Copy)]
pub struct SessionStats {
    pub since_last_handshake: Option<std::time::Duration>,
    pub tx_bytes: usize,
    pub rx_bytes: usize,
    /// boringtun's internal loss estimate.
    pub loss_estimate: f32,
    pub last_handshake_rtt_ms: Option<u32>,
}

/// Extract the demultiplexing key of an inbound *bare* WireGuard datagram:
/// the high 24 bits of its receiver index for response/data/cookie packets.
///
/// Handshake *initiations* return `None` — the initiator cannot know the
/// responder's index. The node finds their peer by the key they name.
pub fn hi24_of_datagram(datagram: &[u8]) -> Option<u32> {
    let packet = Tunn::parse_incoming_packet(datagram).ok()?;
    let idx = match packet {
        Packet::HandshakeInit(_) => return None,
        Packet::HandshakeResponse(p) => p.receiver_idx,
        Packet::PacketCookieReply(p) => p.receiver_idx,
        Packet::PacketData(p) => p.receiver_idx,
    };
    Some(idx >> 8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> ([u8; 32], [u8; 32], [u8; 32], [u8; 32]) {
        let a_secret = [11u8; 32];
        let b_secret = [22u8; 32];
        let a_pub = PublicKey::from(&StaticSecret::from(a_secret)).to_bytes();
        let b_pub = PublicKey::from(&StaticSecret::from(b_secret)).to_bytes();
        (a_secret, a_pub, b_secret, b_pub)
    }

    fn build() -> (PeerSession, PeerSession) {
        let (a_secret, a_pub, b_secret, b_pub) = pair();
        let a = PeerSession::new(&a_secret, &b_pub, 1, 25).unwrap();
        let b = PeerSession::new(&b_secret, &a_pub, 2, 25).unwrap();
        (a, b)
    }

    /// Drive a handshake between two sessions by shuttling datagrams.
    fn shake(a: &mut PeerSession, b: &mut PeerSession) {
        let src_a: IpAddr = "192.0.2.1".parse().unwrap();
        let src_b: IpAddr = "192.0.2.2".parse().unwrap();
        let init = match a.initiate_handshake(true) {
            SessionOutput::Send(d) => d,
            other => panic!("expected initiation, got {other:?}"),
        };
        // initiation carries no usable receiver index
        assert_eq!(hi24_of_datagram(&init), None);
        let resp = match b.decrypt_datagram(src_a, &init) {
            SessionOutput::Send(d) => d,
            other => panic!("expected response, got {other:?}"),
        };
        // the response's receiver index demultiplexes back to A's prefix
        assert_eq!(hi24_of_datagram(&resp), Some(1));
        match a.decrypt_datagram(src_b, &resp) {
            SessionOutput::Consumed | SessionOutput::InnerPacket(_) | SessionOutput::Send(_) => {}
            other => panic!("initiator rejected response: {other:?}"),
        }
    }

    #[test]
    fn rejects_invalid_parameters_and_oversized_input() {
        let (_, a_pub, _, b_pub) = pair();
        assert!(matches!(
            PeerSession::new(&[7; 32], &[0; 32], 1, 25),
            Err(SessionError::InvalidPublicKey)
        ));
        assert!(matches!(
            PeerSession::new(&[7; 32], &a_pub, 1 << 24, 25),
            Err(SessionError::InvalidIndex)
        ));
        assert!(matches!(
            PeerSession::new(&[7; 32], &a_pub, 1, 61),
            Err(SessionError::InvalidKeepalive)
        ));
        let mut peer = PeerSession::new(&[7; 32], &b_pub, 1, 25).unwrap();
        assert!(matches!(
            peer.encrypt_inner(&[0; 2048]),
            SessionOutput::Rejected
        ));
        assert!(matches!(
            peer.decrypt_datagram("192.0.2.1".parse().unwrap(), &[0; 2049]),
            SessionOutput::Rejected
        ));
    }

    #[test]
    fn handshake_then_data_roundtrip() {
        let (mut a, mut b) = build();
        shake(&mut a, &mut b);

        let ip_packet: &[u8] = &[
            0x45, 0, 0, 40, 0, 0, 0, 0, 64, 17, 0, 0, 100, 64, 0, 1, 100, 64, 0, 2, 0, 0, 0, 0, 0,
            0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12,
        ];
        let datagram = match a.encrypt_inner(ip_packet) {
            SessionOutput::Send(d) => d,
            other => panic!("expected data datagram, got {other:?}"),
        };
        // data demultiplexes to B's prefix as seen on the wire toward B
        assert_eq!(hi24_of_datagram(&datagram), Some(2));
        match b.decrypt_datagram("192.0.2.1".parse().unwrap(), &datagram) {
            SessionOutput::InnerPacket(p) => assert_eq!(p, ip_packet),
            other => panic!("expected inner packet, got {other:?}"),
        }
    }

    #[test]
    fn wrong_key_rejects() {
        let (mut a, _b) = build();
        let wrong_secret = [33u8; 32];
        let (_, a_pub, _, _) = pair();
        let mut intruder = PeerSession::new(&wrong_secret, &a_pub, 9, 25).unwrap();
        let init = match a.initiate_handshake(true) {
            SessionOutput::Send(d) => d,
            other => panic!("expected initiation, got {other:?}"),
        };
        // A valid initiation for B must not authenticate against a session
        // keyed for a different peer.
        match intruder.decrypt_datagram("192.0.2.1".parse().unwrap(), &init) {
            SessionOutput::Rejected => {}
            other => panic!("intruder session accepted initiation: {other:?}"),
        }
    }

    #[test]
    fn corrupted_datagram_rejected() {
        let (mut a, mut b) = build();
        shake(&mut a, &mut b);
        let mut datagram = match a.encrypt_inner(&[
            0x45, 0, 0, 20, 0, 0, 0, 0, 64, 17, 0, 0, 100, 64, 0, 1, 100, 64, 0, 2,
        ]) {
            SessionOutput::Send(d) => d,
            other => panic!("expected datagram, got {other:?}"),
        };
        let n = datagram.len();
        datagram[n - 1] ^= 0xff;
        match b.decrypt_datagram("192.0.2.1".parse().unwrap(), &datagram) {
            SessionOutput::Rejected => {}
            other => panic!("corrupted datagram accepted: {other:?}"),
        }
    }

    #[test]
    fn replayed_datagram_rejected() {
        let (mut a, mut b) = build();
        shake(&mut a, &mut b);
        let inner = &[
            0x45u8, 0, 0, 20, 0, 0, 0, 0, 64, 17, 0, 0, 100, 64, 0, 1, 100, 64, 0, 2,
        ];
        let d1 = match a.encrypt_inner(inner) {
            SessionOutput::Send(d) => d,
            other => panic!("expected datagram, got {other:?}"),
        };
        let src: IpAddr = "192.0.2.1".parse().unwrap();
        assert!(matches!(
            b.decrypt_datagram(src, &d1),
            SessionOutput::InnerPacket(_)
        ));
        // Exact replay: WireGuard counter rejection. This is the primitive
        // the mesh relies on — duplicated UDP packets must never deliver
        // duplicate inner packets.
        match b.decrypt_datagram(src, &d1) {
            SessionOutput::Rejected => {}
            other => panic!("replayed datagram accepted: {other:?}"),
        }
    }

    #[test]
    fn out_of_order_datagrams_are_accepted_within_window() {
        let (mut a, mut b) = build();
        shake(&mut a, &mut b);
        let src: IpAddr = "192.0.2.1".parse().unwrap();
        let inner = |tag: u8| {
            let mut p = vec![
                0x45u8, 0, 0, 21, 0, 0, 0, 0, 64, 17, 0, 0, 100, 64, 0, 1, 100, 64, 0, 2,
            ];
            p.push(tag);
            p
        };
        let d1 = match a.encrypt_inner(&inner(1)) {
            SessionOutput::Send(d) => d,
            o => panic!("{o:?}"),
        };
        let d2 = match a.encrypt_inner(&inner(2)) {
            SessionOutput::Send(d) => d,
            o => panic!("{o:?}"),
        };
        // Deliver 2 before 1: both must decrypt (reorder within the replay
        // window), and neither yields a duplicate.
        let r2 = b.decrypt_datagram(src, &d2);
        assert!(
            matches!(r2, SessionOutput::InnerPacket(_)),
            "first (of-order) delivery failed: {r2:?}"
        );
        let r1 = b.decrypt_datagram(src, &d1);
        assert!(
            matches!(r1, SessionOutput::InnerPacket(_)),
            "reordered delivery failed: {r1:?}"
        );
    }
}
