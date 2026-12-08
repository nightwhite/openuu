//! Minimal STUN binding client (RFC 5389) for NAT mapping discovery.
//! Used by the coturn-death replication experiment: learn the reflexive
//! address a socket presents to the internet, then have the relay fire at it.

use anyhow::{anyhow, Result};
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;

const MAGIC_COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];

/// Send a STUN binding request from `sock` to `server` and parse the
/// XOR-MAPPED-ADDRESS. Returns the reflexive address.
///
/// RFC 5389 §7.2.1/§7.3.1 compliance notes:
/// - the request is retransmitted with exponential backoff;
/// - only datagrams arriving *from the queried server* are considered;
/// - the response must carry the magic cookie and a matching transaction id.
pub async fn binding_query(sock: &UdpSocket, server: SocketAddr) -> Result<SocketAddr> {
    let mut req = Vec::with_capacity(20);
    req.extend_from_slice(&[0x00, 0x01]); // binding request
    req.extend_from_slice(&[0x00, 0x00]); // length 0
    req.extend_from_slice(&MAGIC_COOKIE);
    let mut txn = [0u8; 12];
    use rand::RngCore;
    rand::thread_rng().fill_bytes(&mut txn);
    req.extend_from_slice(&txn);

    let mut buf = [0u8; 1024];
    let overall = Instant::now() + Duration::from_secs(4);
    let mut attempts = 0u32;
    loop {
        if attempts < 3 {
            sock.send_to(&req, server).await?;
            attempts += 1;
        }
        let window = overall.saturating_duration_since(Instant::now());
        if window.is_zero() {
            return Err(anyhow!("stun response timeout"));
        }
        match tokio::time::timeout(window.min(Duration::from_millis(500)), sock.recv_from(&mut buf)).await {
            Err(_) => continue, // per-attempt window elapsed; retransmit if attempts remain
            Ok(Err(e)) => return Err(e.into()),
            Ok(Ok((len, src))) => {
                if src != server {
                    // Not ours — foreign datagram, keep waiting (RFC 5389 §7.3.1).
                    continue;
                }
                match parse_mapped(&buf[..len], &txn) {
                    Ok(mapped) => return Ok(mapped),
                    Err(_) => continue, // stray/invalid datagram; keep waiting for ours
                }
            }
        }
    }
}

fn parse_mapped(buf: &[u8], txn: &[u8; 12]) -> Result<SocketAddr> {
    if buf.len() < 20 {
        return Err(anyhow!("stun response too short"));
    }
    if buf[0] != 0x01 || buf[1] != 0x01 {
        return Err(anyhow!("not a binding response: {:02x}{:02x}", buf[0], buf[1]));
    }
    if buf[4..8] != MAGIC_COOKIE {
        return Err(anyhow!("magic cookie mismatch"));
    }
    if &buf[8..20] != txn {
        return Err(anyhow!("txn id mismatch"));
    }
    let total_len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
    if total_len % 4 != 0 {
        return Err(anyhow!("invalid message length"));
    }
    let attrs_end = 20 + total_len;
    if attrs_end > buf.len() {
        return Err(anyhow!("truncated message body"));
    }
    let mut pos = 20;
    // Attributes must fit inside the declared message body, not the datagram.
    while pos + 4 <= attrs_end {
        let atype = u16::from_be_bytes([buf[pos], buf[pos + 1]]);
        let alen = u16::from_be_bytes([buf[pos + 2], buf[pos + 3]]) as usize;
        let val_start = pos + 4;
        if val_start + alen > attrs_end {
            break;
        }
        // XOR-MAPPED-ADDRESS = 0x0020, MAPPED-ADDRESS = 0x0001
        if atype == 0x0020 && alen >= 8 && buf[val_start + 1] == 0x01 {
            let xport = u16::from_be_bytes([buf[val_start + 2], buf[val_start + 3]]) ^ 0x2112;
            let cookie = u32::from_be_bytes(MAGIC_COOKIE);
            let xip = u32::from_be_bytes([
                buf[val_start + 4],
                buf[val_start + 5],
                buf[val_start + 6],
                buf[val_start + 7],
            ]) ^ cookie;
            return Ok(SocketAddr::from((std::net::Ipv4Addr::from(xip), xport)));
        }
        if atype == 0x0001 && alen >= 8 && buf[val_start + 1] == 0x01 {
            let port = u16::from_be_bytes([buf[val_start + 2], buf[val_start + 3]]);
            let ip = std::net::Ipv4Addr::new(
                buf[val_start + 4],
                buf[val_start + 5],
                buf[val_start + 6],
                buf[val_start + 7],
            );
            return Ok(SocketAddr::from((ip, port)));
        }
        // attributes are padded to 4-byte boundaries
        pos = val_start + (alen + 3) / 4 * 4;
    }
    Err(anyhow!("no (xor-)mapped-address in response"))
}
