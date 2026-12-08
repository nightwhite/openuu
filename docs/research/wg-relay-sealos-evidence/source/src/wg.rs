//! Shared boringtun plumbing for relay and client, following the meshnet
//! wiring pattern (server/src/tunnel.rs): per-peer Tunn state machines keyed
//! by wireguard index, endpoints learned from last authenticated receive.

use anyhow::{anyhow, Context, Result};
use boringtun::noise::{Packet, Tunn, TunnResult};
use boringtun::x25519::{PublicKey, StaticSecret};
use std::net::SocketAddr;
use tokio::net::UdpSocket;

pub fn secret_from_hex(hex_key: &str) -> Result<StaticSecret> {
    let bytes = hex::decode(hex_key.trim()).context("decode secret hex")?;
    let arr: [u8; 32] = bytes.try_into().map_err(|_| anyhow!("secret must be 32 bytes"))?;
    Ok(StaticSecret::from(arr))
}

pub fn pubkey_of(secret: &StaticSecret) -> [u8; 32] {
    PublicKey::from(secret).to_bytes()
}

pub fn pubkey_hex(secret: &StaticSecret) -> String {
    hex::encode(pubkey_of(secret))
}

pub fn gen_secret() -> StaticSecret {
    let mut b = [0u8; 32];
    use rand::RngCore;
    rand::thread_rng().fill_bytes(&mut b);
    StaticSecret::from(b)
}

/// Extract the wireguard sender/receiver index from a datagram, for dispatch.
pub fn wg_index_of(datagram: &[u8], packet: &Packet) -> Option<u32> {
    match packet {
        Packet::HandshakeInit(_) => {
            if datagram.len() >= 8 {
                Some(u32::from_le_bytes(datagram[4..8].try_into().ok()?))
            } else {
                None
            }
        }
        Packet::HandshakeResponse(p) => Some(p.receiver_idx),
        Packet::PacketCookieReply(p) => Some(p.receiver_idx),
        Packet::PacketData(p) => Some(p.receiver_idx),
    }
}

/// Drain any queued network-bound output (post-handshake flush pattern).
/// boringtun queues encapsulate() input while no session exists and releases
/// it once the handshake completes; without logging here, those datagrams
/// would be the relay's only unaccounted autonomous outbound traffic.
pub async fn flush_queued(tunn: &mut Tunn, socket: &UdpSocket, src: SocketAddr, buf: &mut [u8], peer: u8) {
    while let TunnResult::WriteToNetwork(pkt) = tunn.decapsulate(None, &[], buf) {
        println!(
            "{}",
            serde_json::json!({
                "ep": src.to_string(),
                "ev": "queued_tx",
                "len": pkt.len(),
                "peer": peer,
                "t": crate::now_unix_ns(),
                "wgt": pkt.first().copied().unwrap_or(0),
            })
        );
        let _ = socket.send_to(pkt, src).await;
    }
}
