//! wgprobe relay: WireGuard endpoint + app-level forwarding + raw UDP echo/probe plane.
//!
//! Run: wgprobe-relay --port 51820 --priv <hex> --peer 1=<pubhex> --peer 2=<pubhex> ...
//!
//! Logs one JSON object per event line to stdout.

use anyhow::{Context, Result};
use boringtun::noise::{Tunn, TunnResult};
use boringtun::x25519::PublicKey;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use wgprobe::*;

struct Peer {
    id: u8,
    tunn: Tunn,
    endpoint: Option<SocketAddr>,
}

/// Probe payloads are copied into buffers and sent as single datagrams; sizes
/// beyond the IPv4 UDP payload maximum can never be sent, and absurd sizes
/// would panic or exhaust memory at allocation time.
const MAX_PROBE_SIZE: usize = 65507;

/// A scheduled burst of probe shots (raw or wg-encapsulated) toward a peer.
struct ProbeJob {
    peer_slot: usize,
    wg: bool,
    count: u32,
    seq: u32,
    interval: Duration,
    size: usize,
    next_fire: Instant,
}

fn log(ev: serde_json::Value) {
    println!("{ev}");
}

fn jevent(kind: &str, fields: &[(&str, serde_json::Value)]) -> serde_json::Value {
    let mut m = serde_json::Map::new();
    m.insert("ev".into(), kind.into());
    m.insert("t".into(), now_unix_ns().into());
    for (k, v) in fields {
        m.insert((*k).into(), v.clone());
    }
    serde_json::Value::Object(m)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let mut port: u16 = 51820;
    let mut priv_hex: Option<String> = None;
    let mut peer_keys: Vec<(u8, String)> = Vec::new();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--port" => {
                port = args[i + 1].parse()?;
                i += 2;
            }
            "--priv" => {
                priv_hex = Some(args[i + 1].clone());
                i += 2;
            }
            "--peer" => {
                let spec = &args[i + 1];
                let (id, key) = spec.split_once('=').context("--peer id=pubhex")?;
                peer_keys.push((id.parse()?, key.to_string()));
                i += 2;
            }
            other => anyhow::bail!("unknown arg {other}"),
        }
    }
    let secret = match priv_hex {
        Some(h) => secret_from_hex(&h)?,
        None => {
            let s = gen_secret();
            println!("generated relay pubkey: {}", pubkey_hex(&s));
            s
        }
    };

    let socket = std::sync::Arc::new(UdpSocket::bind(("0.0.0.0", port)).await?);
    log(jevent("start", &[("port", port.into())]));

    let mut peers: Vec<Peer> = Vec::new();
    let mut by_index: HashMap<u32, usize> = HashMap::new();
    for (id, pubhex) in &peer_keys {
        // client_vip(254) collides with RELAY_VIP — such a peer would be
        // unreachable and impersonated by the relay itself. Duplicate ids
        // alias the wireguard index namespace onto the first peer.
        if *id == RELAY_VIP[3] {
            anyhow::bail!("peer id {id} collides with the relay vip — reserved");
        }
        if by_index.contains_key(&u32::from(*id)) {
            anyhow::bail!("duplicate peer id {id}");
        }
        let pub_bytes: [u8; 32] = hex::decode(pubhex.trim())
            .context("peer pubkey hex")?
            .try_into()
            .map_err(|_| anyhow::anyhow!("peer pubkey must be 32 bytes"))?;
        let tunn = Tunn::new(
            secret.clone(),
            PublicKey::from(pub_bytes),
            None,
            None, // relay: no persistent keepalive — clients drive the session
            u32::from(*id),
            None,
        )
        .map_err(|e| anyhow::anyhow!("tunn peer {id}: {e}"))?;
        by_index.insert(u32::from(*id), peers.len());
        peers.push(Peer {
            id: *id,
            tunn,
            endpoint: None,
        });
    }

    let mut jobs: Vec<ProbeJob> = Vec::new();
    let mut udp_buf = vec![0u8; 65535];
    let mut enc_buf = vec![0u8; 65535 + 32];
    let mut dec_buf = vec![0u8; 65535];
    // 10ms tick: probe scheduling quantizes to it, so keep quantization well
    // below the smallest meaningful probe interval.
    let mut tick = tokio::time::interval(Duration::from_millis(10));

    loop {
        tokio::select! {
            r = socket.recv_from(&mut udp_buf) => {
                let Ok((len, src)) = r else { continue };
                handle_udp(&socket, &mut peers, &mut jobs, &udp_buf[..len], src, &mut dec_buf, &mut enc_buf).await;
            }
            _ = tick.tick() => {
                // fire due probe shots
                let now = Instant::now();
                let mut keep = Vec::with_capacity(jobs.len());
                let mut due: Vec<usize> = Vec::new();
                for (idx, job) in jobs.iter().enumerate() {
                    if job.next_fire <= now && job.seq < job.count {
                        due.push(idx);
                    }
                }
                for idx in due {
                    fire_probe_shot(&socket, &mut peers, &mut jobs[idx], &mut enc_buf).await;
                }
                for job in jobs.drain(..) {
                    if job.seq < job.count {
                        keep.push(job);
                    }
                }
                jobs = keep;
                // wg timers: retransmit / respond-keepalive — every autonomous
                // outbound datagram is logged so relay-side gaps stay auditable.
                for slot in 0..peers.len() {
                    if let Some(ep) = peers[slot].endpoint {
                        if let TunnResult::WriteToNetwork(pkt) = peers[slot].tunn.update_timers(&mut enc_buf) {
                            log(jevent("timer_tx", &[
                                ("peer", peers[slot].id.into()),
                                ("len", pkt.len().into()),
                                ("wgt", pkt.first().copied().unwrap_or(0).into()),
                                ("ep", ep.to_string().into()),
                            ]));
                            let _ = socket.send_to(pkt, ep).await;
                        }
                    }
                }
            }
        }
    }
}

async fn fire_probe_shot(
    socket: &std::sync::Arc<UdpSocket>,
    peers: &mut Vec<Peer>,
    job: &mut ProbeJob,
    enc_buf: &mut [u8],
) {
    let slot = job.peer_slot;
    let peer_id = peers[slot].id;
    let Some(ep) = peers[slot].endpoint else {
        log(jevent("probe_tx_skip_no_ep", &[("peer", peer_id.into())]));
        job.seq += 1;
        job.next_fire += job.interval;
        return;
    };
    let seq = job.seq;
    if job.wg {
        let mut payload = Vec::with_capacity(job.size.max(16));
        payload.extend_from_slice(&ping(seq, now_unix_ns()));
        while payload.len() < job.size {
            payload.push(0xAA);
        }
        let pkt = ipv4_wrap(RELAY_VIP, client_vip(peer_id), &payload);
        // Every shot must leave exactly one audit record. probe_tx means the
        // encapsulated TRANSPORT packet was sent; anything else is not a probe.
        match peers[slot].tunn.encapsulate(&pkt, enc_buf) {
            TunnResult::WriteToNetwork(enc) => {
                let is_transport = enc.first().copied() == Some(4);
                let _ = socket.send_to(enc, ep).await;
                if is_transport {
                    log(jevent("probe_tx", &[("peer", peer_id.into()), ("seq", seq.into()), ("wg", true.into()), ("ep", ep.to_string().into())]));
                } else {
                    // boringtun queued the payload and emitted a handshake init:
                    // the probe itself was NOT sent.
                    log(jevent("probe_queued", &[("peer", peer_id.into()), ("seq", seq.into()), ("wgt", enc.first().copied().unwrap_or(0).into()), ("ep", ep.to_string().into())]));
                }
            }
            TunnResult::Err(e) => {
                log(jevent("probe_err", &[("peer", peer_id.into()), ("seq", seq.into()), ("err", format!("{e:?}").into())]));
            }
            TunnResult::Done => {
                log(jevent("probe_miss", &[("peer", peer_id.into()), ("seq", seq.into()), ("result", "done".into())]));
            }
            TunnResult::WriteToTunnelV4(_, _) | TunnResult::WriteToTunnelV6(_, _) => {
                log(jevent("probe_miss", &[("peer", peer_id.into()), ("seq", seq.into()), ("result", "tunnel".into())]));
            }
        }
    } else {
        let mut payload = Vec::with_capacity(job.size.max(16));
        payload.extend_from_slice(PROBE_MAGIC);
        payload.extend_from_slice(&seq.to_be_bytes());
        payload.extend_from_slice(&now_unix_ns().to_be_bytes());
        while payload.len() < job.size.max(16) {
            payload.push(0xAA);
        }
        let _ = socket.send_to(&payload, ep).await;
        log(jevent("probe_tx", &[("peer", peer_id.into()), ("seq", seq.into()), ("wg", false.into()), ("ep", ep.to_string().into())]));
    }
    job.seq += 1;
    // Anchor to the previous deadline, not the send time: intervals must not
    // accumulate tick-quantization drift. A heavily delayed job caps its
    // catch-up instead of bursting.
    job.next_fire += job.interval;
    let now = Instant::now();
    if job.next_fire + Duration::from_millis(500) < now {
        job.next_fire = now;
    }
}

async fn handle_udp(
    socket: &std::sync::Arc<UdpSocket>,
    peers: &mut Vec<Peer>,
    jobs: &mut Vec<ProbeJob>,
    datagram: &[u8],
    src: SocketAddr,
    dec_buf: &mut [u8],
    enc_buf: &mut [u8],
) {
    // --- raw plane ---
    if datagram.len() >= 4 && &datagram[..4] == ECHO_MAGIC {
        log(jevent("raw_echo_req", &[("src", src.to_string().into()), ("len", datagram.len().into())]));
        let _ = socket.send_to(datagram, src).await;
        return;
    }
    if datagram.len() >= 5 && &datagram[..4] == CMD_MAGIC {
        let cmd = String::from_utf8_lossy(&datagram[4..]).trim().to_string();
        handle_cmd(socket, peers, jobs, &cmd, src).await;
        return;
    }

    // --- wireguard plane ---
    let Ok(packet) = Tunn::parse_incoming_packet(datagram) else {
        return;
    };
    let is_init = matches!(packet, boringtun::noise::Packet::HandshakeInit(_));
    log(jevent(
        "rx_outer",
        &[
            ("src", src.to_string().into()),
            ("len", datagram.len().into()),
            ("wgt", (datagram[0] as u64).into()),
        ],
    ));
    let Some(wgi) = wg_index_of(datagram, &packet) else { return };
    // boringtun derives wireguard indices from (tunn_index << 8): peer id N
    // produces indices in [N<<8, (N+1)<<8).
    let slot = peers.iter().position(|p| u32::from(p.id) == (wgi >> 8));

    if let Some(slot) = slot {
        let result = peers[slot].tunn.decapsulate(Some(src.ip()), datagram, dec_buf);
        if authenticated_result(&result) {
            // Endpoint updates happen only after the datagram authenticates —
            // a forged datagram with a matching index must not redirect the peer.
            // A cookie reply (wireguard type 3) is NOT authentication: boringtun
            // emits it pre-authentication when the rate limiter is loaded.
            note_endpoint(peers, slot, src);
        }
        match result {
            TunnResult::WriteToNetwork(pkt) => {
                if is_init {
                    log(jevent("handshake_init_reply", &[("peer", peers[slot].id.into()), ("src", src.to_string().into())]));
                } else {
                    log(jevent("proto_tx", &[
                        ("peer", peers[slot].id.into()),
                        ("len", pkt.len().into()),
                        ("wgt", pkt.first().copied().unwrap_or(0).into()),
                        ("src", src.to_string().into()),
                    ]));
                }
                let _ = socket.send_to(pkt, src).await;
            }
            TunnResult::WriteToTunnelV4(pkt, _) | TunnResult::WriteToTunnelV6(pkt, _) => {
                handle_inner(socket, peers, slot, pkt, enc_buf).await;
            }
            TunnResult::Err(e) => {
                log(jevent("wg_err", &[("peer", peers[slot].id.into()), ("err", format!("{e:?}").into())]));
            }
            _ => {}
        }
        let peer_id = peers[slot].id;
        flush_queued(&mut peers[slot].tunn, socket, src, dec_buf, peer_id).await;
        return;
    }

    // Unknown index: try handshake init against every peer.
    if !is_init {
        return;
    }
    for candidate in 0..peers.len() {
        let result = peers[candidate]
            .tunn
            .decapsulate(Some(src.ip()), datagram, dec_buf);
        if matches!(result, TunnResult::Err(_)) {
            continue;
        }
        // Same cookie-reply exclusion as the slot-matched path: a rate-limit
        // cookie challenge must not authenticate the sender's address — but the
        // reply itself is still sent, since cookies exist to be answered.
        if authenticated_result(&result) {
            note_endpoint(peers, candidate, src);
        }
        if let TunnResult::WriteToNetwork(pkt) = result {
            let kind = if pkt.first().copied() == Some(3) {
                "handshake_cookie_reply"
            } else {
                "handshake_init_reply"
            };
            log(jevent(
                kind,
                &[("peer", peers[candidate].id.into()), ("src", src.to_string().into())],
            ));
            let _ = socket.send_to(pkt, src).await;
        }
        let peer_id = peers[candidate].id;
        flush_queued(&mut peers[candidate].tunn, socket, src, dec_buf, peer_id).await;
        return;
    }
    log(jevent("handshake_init_nomatch", &[("src", src.to_string().into())]));
}

/// True only when a decapsulate result proves the sender authenticated:
/// decrypted tunnel data always does; a handshake response (wireguard type 2)
/// proves the initiation was encrypted to the configured peer static key.
/// A cookie reply (type 3) is emitted by boringtun's rate limiter BEFORE
/// authentication and must never count.
fn authenticated_result(result: &TunnResult) -> bool {
    match result {
        TunnResult::WriteToTunnelV4(_, _) | TunnResult::WriteToTunnelV6(_, _) => true,
        TunnResult::WriteToNetwork(pkt) => pkt.first().copied() != Some(3),
        _ => false,
    }
}

fn note_endpoint(peers: &mut [Peer], slot: usize, src: SocketAddr) {
    if peers[slot].endpoint != Some(src) {
        log(jevent(
            "endpoint_change",
            &[
                ("peer", peers[slot].id.into()),
                ("from", peers[slot].endpoint.map(|e| e.to_string()).unwrap_or_else(|| "none".into()).into()),
                ("to", src.to_string().into()),
            ],
        ));
        peers[slot].endpoint = Some(src);
    }
}

async fn handle_inner(
    socket: &std::sync::Arc<UdpSocket>,
    peers: &mut Vec<Peer>,
    src_slot: usize,
    pkt: &[u8],
    enc_buf: &mut [u8],
) {
    let Some((src_vip, dst_vip, payload)) = ipv4_unwrap(pkt) else {
        log(jevent("inner_bad", &[("peer", peers[src_slot].id.into())]));
        return;
    };
    // The inner source vip must belong to the peer the datagram authenticated
    // under — otherwise a peer could spoof another client's identity.
    if src_vip != client_vip(peers[src_slot].id) {
        log(jevent(
            "inner_drop_bad_src",
            &[("peer", peers[src_slot].id.into()), ("src_vip", format!("{src_vip:?}").into())],
        ));
        return;
    }

    if dst_vip == RELAY_VIP {
        if let Some((kind, id, ns)) = parse_pingpong(payload) {
            if kind == "PING" {
                send_inner(socket, peers, src_slot, RELAY_VIP, &pong(id, ns), enc_buf).await;
            }
            log(jevent("ping_rx", &[("peer", peers[src_slot].id.into()), ("id", id.into())]));
            return;
        }
        if let Some(seq) = parse_mka(payload) {
            log(jevent("mka_rx", &[("peer", peers[src_slot].id.into()), ("seq", seq.into())]));
            return;
        }
        log(jevent("inner_rx", &[("peer", peers[src_slot].id.into()), ("len", payload.len().into())]));
        return;
    }

    // forward to the peer owning dst_vip
    let Some(dst_slot) = peers.iter().position(|p| client_vip(p.id) == dst_vip) else {
        log(jevent("fwd_drop_unknown_dst", &[("dst", format!("{dst_vip:?}").into())]));
        return;
    };
    if peers[dst_slot].endpoint.is_none() {
        log(jevent("fwd_drop_no_endpoint", &[("dst_peer", peers[dst_slot].id.into())]));
        return;
    }
    send_inner(socket, peers, dst_slot, src_vip, payload, enc_buf).await;
    log(jevent(
        "fwd",
        &[
            ("src_peer", peers[src_slot].id.into()),
            ("dst_peer", peers[dst_slot].id.into()),
            ("len", payload.len().into()),
        ],
    ));
}

/// Encrypt payload (IPv4-wrapped, preserving original src vip) toward a peer.
async fn send_inner(
    socket: &std::sync::Arc<UdpSocket>,
    peers: &mut Vec<Peer>,
    dst_slot: usize,
    src_vip: [u8; 4],
    payload: &[u8],
    enc_buf: &mut [u8],
) {
    let Some(ep) = peers[dst_slot].endpoint else { return };
    let pkt = ipv4_wrap(src_vip, client_vip(peers[dst_slot].id), payload);
    if let TunnResult::WriteToNetwork(enc) = peers[dst_slot].tunn.encapsulate(&pkt, enc_buf) {
        let _ = socket.send_to(enc, ep).await;
    }
}

async fn handle_cmd(
    socket: &std::sync::Arc<UdpSocket>,
    peers: &mut Vec<Peer>,
    jobs: &mut Vec<ProbeJob>,
    cmd: &str,
    src: SocketAddr,
) {
    let mut parts = cmd.split_whitespace();
    let reply = |text: String| {
        let mut v = Vec::with_capacity(4 + text.len());
        v.extend_from_slice(RPL_MAGIC);
        v.extend_from_slice(text.as_bytes());
        v
    };
    match parts.next().unwrap_or("") {
        "src" => {
            let v = reply(format!("src {src}"));
            let _ = socket.send_to(&v, src).await;
        }
        "peers" => {
            let mut out = String::from("peers");
            for p in peers.iter() {
                out.push_str(&format!(
                    " {}={}",
                    p.id,
                    p.endpoint.map(|e| e.to_string()).unwrap_or_else(|| "none".into())
                ));
            }
            let v = reply(out);
            let _ = socket.send_to(&v, src).await;
        }
        "rawfire" => {
            // rawfire <ip> <port> <count> <interval_ms> [<size>]
            // Fire raw probe datagrams at an ARBITRARY address — used for the
            // coturn-death replication (client discovered its NAT mapping via
            // STUN; nothing was ever sent to the relay from that tuple).
            // Malformed arguments are a hard error: a mistyped command must
            // never masquerade as a valid trial.
            fn strict<'a>(mut it: impl Iterator<Item = &'a str>) -> Result<(&'a str, u64, u64, u64, u64), String> {
                let ip = it.next().filter(|s| !s.is_empty()).ok_or("err missing ip")?;
                let mut num = |what: &str| -> Result<u64, String> {
                    it.next()
                        .ok_or_else(|| format!("err missing {what}"))
                        .and_then(|s| s.parse::<u64>().map_err(|_| format!("err bad {what}")))
                };
                let port = num("port")?;
                let count = num("count")?;
                let interval_ms = num("interval_ms")?;
                // Optional size is strict too: a present-but-invalid token is
                // an error, not a silent default.
                let size = match it.next() {
                    None => 32,
                    Some(s) => s.parse::<u64>().map_err(|_| "err bad size".to_string())?,
                };
                if it.next().is_some() {
                    return Err("err too many arguments".into());
                }
                Ok((ip, port, count, interval_ms, size))
            }
            let (ip, port_u, count_u, interval_ms_u, size_u) = match strict(parts.clone()) {
                Ok(v) => v,
                Err(e) => {
                    let v = reply(e);
                    let _ = socket.send_to(&v, src).await;
                    return;
                }
            };
            let Ok(port) = u16::try_from(port_u) else {
                let v = reply("err bad port".to_string());
                let _ = socket.send_to(&v, src).await;
                return;
            };
            let Ok(count) = u32::try_from(count_u) else {
                let v = reply("err bad count".to_string());
                let _ = socket.send_to(&v, src).await;
                return;
            };
            let Ok(size) = usize::try_from(size_u) else {
                let v = reply("err bad size".to_string());
                let _ = socket.send_to(&v, src).await;
                return;
            };
            if size > MAX_PROBE_SIZE {
                let v = reply(format!("err bad size (max {MAX_PROBE_SIZE})"));
                let _ = socket.send_to(&v, src).await;
                return;
            }
            let interval_ms = interval_ms_u;
            let target = format!("{ip}:{port}");
            let Ok(target_addr) = target.parse::<SocketAddr>() else {
                let v = reply(format!("err bad addr {target}"));
                let _ = socket.send_to(&v, src).await;
                return;
            };
            let v = reply(format!("ok rawfire {target} x{count}"));
            let _ = socket.send_to(&v, src).await;
            log(jevent("rawfire_start", &[("target", target.clone().into()), ("count", count.into())]));
            let sock = socket.clone();
            tokio::spawn(async move {
                for seq in 0..count {
                    if seq > 0 {
                        tokio::time::sleep(Duration::from_millis(interval_ms.max(50))).await;
                    }
                    let mut payload = Vec::with_capacity(size.max(16));
                    payload.extend_from_slice(PROBE_MAGIC);
                    payload.extend_from_slice(&seq.to_be_bytes());
                    payload.extend_from_slice(&now_unix_ns().to_be_bytes());
                    while payload.len() < size.max(16) {
                        payload.push(0xAA);
                    }
                    let _ = sock.send_to(&payload, target_addr).await;
                    log(jevent("rawfire_tx", &[("seq", seq.into()), ("target", target.clone().into())]));
                }
            });
        }
        "rawprobe" | "wgprobe" => {
            // Same strict parsing as rawfire: malformed arguments must error out.
            let parsed = (|| -> Result<(u8, u32, u64, usize), String> {
                let peer_id = parts
                    .next()
                    .ok_or("err missing peer")?
                    .parse::<u8>()
                    .map_err(|_| "err bad peer".to_string())?;
                let count = parts
                    .next()
                    .ok_or("err missing count")?
                    .parse::<u32>()
                    .map_err(|_| "err bad count".to_string())?;
                let interval_ms = parts
                    .next()
                    .ok_or("err missing interval_ms")?
                    .parse::<u64>()
                    .map_err(|_| "err bad interval_ms".to_string())?;
                let size = match parts.next() {
                    None => 32,
                    Some(s) => s.parse::<usize>().map_err(|_| "err bad size".to_string())?,
                };
                if parts.next().is_some() {
                    return Err("err too many arguments".into());
                }
                if size > MAX_PROBE_SIZE {
                    return Err(format!("err bad size (max {MAX_PROBE_SIZE})"));
                }
                Ok((peer_id, count, interval_ms, size))
            })();
            let (peer_id, count, interval_ms, size) = match parsed {
                Ok(v) => v,
                Err(e) => {
                    let v = reply(e);
                    let _ = socket.send_to(&v, src).await;
                    return;
                }
            };
            let Some(slot) = peers.iter().position(|p| p.id == peer_id) else {
                let v = reply(format!("err no peer {peer_id}"));
                let _ = socket.send_to(&v, src).await;
                return;
            };
            if peers[slot].endpoint.is_none() {
                let v = reply(format!("err peer {peer_id} no endpoint"));
                let _ = socket.send_to(&v, src).await;
                return;
            }
            let is_wg = cmd.starts_with("wgprobe");
            jobs.push(ProbeJob {
                peer_slot: slot,
                wg: is_wg,
                count,
                seq: 0,
                interval: Duration::from_millis(interval_ms.max(50)),
                size,
                next_fire: Instant::now(),
            });
            log(jevent(
                "probe_job",
                &[("peer", peer_id.into()), ("count", count.into()), ("wg", is_wg.into())],
            ));
            let v = reply(format!("ok probe {peer_id} x{count}"));
            let _ = socket.send_to(&v, src).await;
        }
        other => {
            let v = reply(format!("err unknown cmd {other}"));
            let _ = socket.send_to(&v, src).await;
        }
    }
}
