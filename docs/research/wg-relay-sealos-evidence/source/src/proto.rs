//! Wire format for the wgprobe experiment.
//!
//! Two planes share one UDP socket:
//!
//! 1. Raw plane (plaintext UDP datagrams, magic prefix `WP1x`):
//!    - `WP1E...`   echo request — relay replies verbatim
//!    - `WP1C ...`  control command (ASCII, space separated)
//!    - `WP1R ...`  control reply
//!    - `WP1P`      raw probe datagram fired by relay: [u32 seq][u64 send_unix_ns]
//!
//! 2. WireGuard plane: real boringtun/WG crypto. Decrypted payloads are minimal
//!    IPv4 packets (boringtun validates IP framing). Inside the IP payload sits
//!    a probe message:
//!    - `PING` [u32 id][u64 send_unix_ns]
//!    - `PONG` [u32 id][u64 send_unix_ns]   (echo of PING, original timestamp)
//!    - `MKA`  [u32 seq]                    application heartbeat marker
//!
//! Virtual IPs: relay = 10.99.0.254, client id N = 10.99.0.N.
//! The relay forwards any decrypted IP packet whose dst is a known peer vip.

pub const RELAY_VIP: [u8; 4] = [10, 99, 0, 254];

pub fn client_vip(id: u8) -> [u8; 4] {
    [10, 99, 0, id]
}

pub const ECHO_MAGIC: &[u8; 4] = b"WP1E";
pub const CMD_MAGIC: &[u8; 4] = b"WP1C";
pub const RPL_MAGIC: &[u8; 4] = b"WP1R";
pub const PROBE_MAGIC: &[u8; 4] = b"WP1P";

/// Wrap a probe payload in a minimal IPv4 packet (checksum left zero; boringtun
/// only reads version/len/src/dst).
pub fn ipv4_wrap(src_vip: [u8; 4], dst_vip: [u8; 4], payload: &[u8]) -> Vec<u8> {
    let total = 20 + payload.len();
    let mut pkt = Vec::with_capacity(total);
    pkt.push(0x45); // version 4, ihl 5
    pkt.push(0); // dscp
    pkt.extend_from_slice(&(total as u16).to_be_bytes());
    pkt.extend_from_slice(&[0, 0]); // id
    pkt.extend_from_slice(&[0, 0]); // flags/frag
    pkt.push(64); // ttl
    pkt.push(253); // proto experimental
    pkt.extend_from_slice(&[0, 0]); // checksum (unused)
    pkt.extend_from_slice(&src_vip);
    pkt.extend_from_slice(&dst_vip);
    pkt.extend_from_slice(payload);
    pkt
}

/// Strip the 20-byte IPv4 header, returning (src_vip, dst_vip, payload).
pub fn ipv4_unwrap(pkt: &[u8]) -> Option<([u8; 4], [u8; 4], &[u8])> {
    if pkt.len() < 20 || pkt[0] >> 4 != 4 {
        return None;
    }
    let src: [u8; 4] = pkt[12..16].try_into().ok()?;
    let dst: [u8; 4] = pkt[16..20].try_into().ok()?;
    Some((src, dst, &pkt[20..]))
}

pub fn ping(id: u32, unix_ns: u64) -> Vec<u8> {
    let mut v = Vec::with_capacity(16);
    v.extend_from_slice(b"PING");
    v.extend_from_slice(&id.to_be_bytes());
    v.extend_from_slice(&unix_ns.to_be_bytes());
    v
}

pub fn pong(id: u32, unix_ns: u64) -> Vec<u8> {
    let mut v = Vec::with_capacity(16);
    v.extend_from_slice(b"PONG");
    v.extend_from_slice(&id.to_be_bytes());
    v.extend_from_slice(&unix_ns.to_be_bytes());
    v
}

pub fn mka(seq: u32) -> Vec<u8> {
    let mut v = Vec::with_capacity(8);
    v.extend_from_slice(b"MKA\0");
    v.extend_from_slice(&seq.to_be_bytes());
    v
}

pub fn parse_pingpong(payload: &[u8]) -> Option<(&'static str, u32, u64)> {
    if payload.len() < 16 {
        return None;
    }
    let kind = match &payload[..4] {
        b"PING" => "PING",
        b"PONG" => "PONG",
        _ => return None,
    };
    let id = u32::from_be_bytes(payload[4..8].try_into().ok()?);
    let ns = u64::from_be_bytes(payload[8..16].try_into().ok()?);
    Some((kind, id, ns))
}

pub fn parse_mka(payload: &[u8]) -> Option<u32> {
    if payload.len() < 8 || &payload[..3] != b"MKA" {
        return None;
    }
    Some(u32::from_be_bytes(payload[4..8].try_into().ok()?))
}

pub fn now_unix_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}
