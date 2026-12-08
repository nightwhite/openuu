//! wgprobe client: WireGuard peer + raw UDP probe client. Scenario-driven.
//!
//! Scenarios:
//!   genkey                                   print "<privhex> <pubhex>"
//!   echo    --relay ADDR [--n N]             raw UDP echo RTT / loss
//!   rawctl  --relay ADDR --cmd "rawprobe 1 6 500"   fire relay command, print replies
//!   probe   --relay ADDR [--dur S]           rawplane listen: count WP1P arrivals
//!   handshake --id N --priv HEX --relaypub HEX --relay ADDR [--n N]
//!   ping    ... [--target relay|PEERID] [--n N] [--size S]
//!   ka      ... [--interval S] [--dur S]     WG session + app heartbeat markers
//!   listen  ... [--dur S]                    WG session, silent; count arrivals
//!   duo     --relay ADDR --relaypub HEX --priv1 H1 --priv2 H2 <subscenario>
//!           subscenarios: pingmatrix, gaps, flood --mbps M --dur S
//!
//! All events printed as JSON lines, parseable by the experiment runner.

use anyhow::{Context, Result};
use boringtun::noise::{Tunn, TunnResult};
use boringtun::x25519::PublicKey;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use wgprobe::*;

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

// ---------- tiny arg parser ----------

struct Args {
    positional: Vec<String>,
    opts: std::collections::HashMap<String, String>,
    flags: std::collections::HashSet<String>,
}

fn parse_args() -> Args {
    let mut positional = Vec::new();
    let mut opts = std::collections::HashMap::new();
    let mut flags = std::collections::HashSet::new();
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < argv.len() {
        let a = &argv[i];
        if let Some(name) = a.strip_prefix("--") {
            if i + 1 < argv.len() && !argv[i + 1].starts_with("--") {
                opts.insert(name.to_string(), argv[i + 1].clone());
                i += 2;
            } else {
                flags.insert(name.to_string());
                i += 1;
            }
        } else {
            positional.push(a.clone());
            i += 1;
        }
    }
    Args { positional, opts, flags }
}

impl Args {
    fn get(&self, k: &str) -> Option<&str> {
        self.opts.get(k).map(|s| s.as_str())
    }
    fn get_or(&self, k: &str, default: &str) -> String {
        self.get(k).unwrap_or(default).to_string()
    }
    fn u64(&self, k: &str, default: u64) -> u64 {
        self.get(k).and_then(|s| s.parse().ok()).unwrap_or(default)
    }
    fn need(&self, k: &str) -> Result<&str> {
        self.get(k).with_context(|| format!("missing --{k}"))
    }
}

async fn resolve_relay(addr: &str) -> Result<SocketAddr> {
    // IP literals parse directly — passing them to lookup_host treats the IP
    // as a hostname and fails. (This bit hard in the serial runner.)
    if let Ok(sa) = addr.parse::<SocketAddr>() {
        return Ok(sa);
    }
    // pin a single IP: tokio's send_to with a hostname re-resolves per call,
    // which would spray across the NLB IP pool and corrupt measurements.
    use tokio::net::lookup_host;
    let mut it = lookup_host(addr).await?;
    let first = it.next().with_context(|| format!("resolve {addr}"))?;
    Ok(first)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = parse_args();
    let scenario = args.positional.first().map(|s| s.as_str()).unwrap_or("");
    match scenario {
        "genkey" => {
            let s = gen_secret();
            println!("{} {}", hex::encode(s.to_bytes()), pubkey_hex(&s));
        }
        "echo" => run_echo(&args).await?,
        "rawctl" => run_rawctl(&args).await?,
        "probe" => run_probe_listen(&args).await?,
        "handshake" => run_handshake(&args).await?,
        "ping" => run_ping(&args).await?,
        "ka" => run_ka(&args).await?,
        "listen" => run_listen(&args).await?,
        "duo" => run_duo(&args).await?,
        "natprobe" => run_natprobe(&args).await?,
        other => {
            eprintln!("unknown scenario {other:?}; see header");
            std::process::exit(2);
        }
    }
    Ok(())
}

// ---------- raw plane scenarios ----------

async fn run_echo(args: &Args) -> Result<()> {
    let relay = resolve_relay(args.need("relay")?).await?;
    let n = args.u64("n", 8);
    let sock = UdpSocket::bind(("0.0.0.0", 0)).await?;
    let mut buf = [0u8; 2048];
    let mut sent = 0u64;
    let mut recv = 0u64;
    for seq in 0..n {
        let mut dgram = Vec::new();
        dgram.extend_from_slice(ECHO_MAGIC);
        dgram.extend_from_slice(&(seq as u32).to_be_bytes());
        dgram.extend_from_slice(&now_unix_ns().to_be_bytes());
        let t0 = Instant::now();
        sock.send_to(&dgram, relay).await?;
        sent += 1;
        // Wait for THIS seq's echo within the window; a stray datagram (late or
        // foreign) is logged but never counted as this round's success.
        let deadline = t0 + Duration::from_secs(2);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                log(jevent("echo_timeout", &[("seq", (seq as u64).into())]));
                break;
            }
            match tokio::time::timeout(left, sock.recv_from(&mut buf)).await {
                Ok(Ok((len, src))) => {
                    let data = &buf[..len];
                    let echo_ok = len == dgram.len()
                        && data.len() >= 12
                        && &data[..4] == ECHO_MAGIC
                        && u32::from_be_bytes(data[4..8].try_into().unwrap()) == seq as u32
                        && src == relay;
                    if echo_ok {
                        recv += 1;
                        log(jevent("echo_rx", &[
                            ("seq", (seq as u64).into()),
                            ("rtt_ms", (t0.elapsed().as_secs_f64() * 1000.0).into()),
                            ("src", src.to_string().into()),
                            ("len", len.into()),
                        ]));
                        break;
                    }
                    log(jevent("echo_stray", &[
                        ("seq", (seq as u64).into()),
                        ("src", src.to_string().into()),
                        ("len", len.into()),
                    ]));
                }
                _ => {
                    log(jevent("echo_timeout", &[("seq", (seq as u64).into())]));
                    break;
                }
            }
        }
    }
    log(jevent("echo_summary", &[("sent", sent.into()), ("recv", recv.into()), ("relay", relay.to_string().into())]));
    Ok(())
}

async fn run_rawctl(args: &Args) -> Result<()> {
    let relay = resolve_relay(args.need("relay")?).await?;
    let cmd = args.need("cmd")?;
    let wait_ms = args.u64("wait_ms", 1500);
    let sock = UdpSocket::bind(("0.0.0.0", 0)).await?;
    let mut dgram = Vec::new();
    dgram.extend_from_slice(CMD_MAGIC);
    dgram.extend_from_slice(format!(" {cmd}").as_bytes());
    sock.send_to(&dgram, relay).await?;
    log(jevent("rawctl_tx", &[("cmd", cmd.into())]));
    let mut buf = [0u8; 2048];
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match tokio::time::timeout(left, sock.recv_from(&mut buf)).await {
            Ok(Ok((len, src))) => {
                let data = &buf[..len];
                if data.len() >= 4 && &data[..4] == RPL_MAGIC {
                    log(jevent("rawctl_rx", &[("text", String::from_utf8_lossy(&data[4..]).into_owned().into()), ("src", src.to_string().into())]));
                }
            }
            _ => break,
        }
    }
    Ok(())
}

/// Passive rawplane listener: counts WP1P probe datagrams. Used with an external
/// orchestrator firing rawctl/wgprobe at chosen delays after the last send.
async fn run_probe_listen(args: &Args) -> Result<()> {
    let relay = resolve_relay(args.need("relay")?).await?;
    let dur = Duration::from_secs(args.u64("dur", 300));
    // pin client port optionally for controlled tests
    let local_port: u16 = args.u64("port", 0) as u16;
    let sock = UdpSocket::bind(("0.0.0.0", local_port)).await?;
    log(jevent("probe_listen_start", &[("dur_s", (dur.as_secs()).into()), ("local_port", sock.local_addr()?.port().into())]));

    // Optional: initial registration sends so the relay learns our endpoint
    // through the WG-independent path? No — the relay learns endpoints only via WG.
    // For pure rawplane testing we still need the relay to know where to shoot.
    // The 'src' command reply tells us how the relay sees us; but rawprobe targets
    // are only WG peers. So this listener relies on a WG session having happened
    // (handshake scenario run first) OR on the duo test. See runner.
    let mut buf = [0u8; 2048];
    let deadline = Instant::now() + dur;
    let mut arrivals: Vec<(u32, f64)> = Vec::new();
    while Instant::now() < deadline {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left.min(Duration::from_secs(1)), sock.recv_from(&mut buf)).await {
            Ok(Ok((len, src))) => {
                let data = &buf[..len];
                if data.len() >= 16 && &data[..4] == PROBE_MAGIC {
                    let seq = u32::from_be_bytes(data[4..8].try_into().unwrap());
                    let txns = u64::from_be_bytes(data[8..16].try_into().unwrap());
                    let lat_ms = (now_unix_ns().saturating_sub(txns)) as f64 / 1e6;
                    arrivals.push((seq, lat_ms));
                    log(jevent("probe_rx", &[
                        ("seq", (seq as u64).into()),
                        ("owd_ms", lat_ms.into()),
                        ("src", src.to_string().into()),
                        ("len", len.into()),
                    ]));
                } else if data.len() >= 4 && &data[..4] == ECHO_MAGIC {
                    // echo datagrams we sent earlier returning is impossible (we didn't send);
                    // ignore foreign echoes
                } else {
                    log(jevent("probe_rx_other", &[("src", src.to_string().into()), ("len", len.into())]));
                }
            }
            _ => {}
        }
    }
    log(jevent("probe_listen_end", &[("arrivals", (arrivals.len() as u64).into())]));
    let _ = relay;
    Ok(())
}

// ---------- wireguard helpers ----------

struct WgEnd {
    tunn: Tunn,
    id: u8,
    vip: [u8; 4],
    relay: SocketAddr,
    handshake_done: bool,
    no_pong: bool,
}

impl WgEnd {
    fn new(id: u8, priv_hex: &str, relaypub_hex: &str, relay: SocketAddr, keepalive_secs: Option<u16>) -> Result<Self> {
        let secret = secret_from_hex(priv_hex)?;
        let pubb: [u8; 32] = hex::decode(relaypub_hex.trim())?.try_into().map_err(|_| anyhow::anyhow!("relaypub 32 bytes"))?;
        let tunn = Tunn::new(secret, PublicKey::from(pubb), None, keepalive_secs, u32::from(id), None)
            .map_err(|e| anyhow::anyhow!("tunn: {e}"))?;
        Ok(WgEnd {
            tunn,
            id,
            vip: client_vip(id),
            relay,
            handshake_done: false,
            no_pong: false,
        })
    }

    async fn kick_handshake(&mut self, sock: &UdpSocket, enc: &mut [u8]) {
        if let TunnResult::WriteToNetwork(pkt) = self.tunn.format_handshake_initiation(enc, true) {
            let _ = sock.send_to(pkt, self.relay).await;
        }
    }

    async fn send_inner(&mut self, sock: &UdpSocket, dst_vip: [u8; 4], payload: &[u8], enc: &mut [u8]) {
        let pkt = ipv4_wrap(self.vip, dst_vip, payload);
        if let TunnResult::WriteToNetwork(e) = self.tunn.encapsulate(&pkt, enc) {
            let _ = sock.send_to(e, self.relay).await;
        }
    }

    async fn pump_timers(&mut self, sock: &UdpSocket, enc: &mut [u8]) {
        if let TunnResult::WriteToNetwork(pkt) = self.tunn.update_timers(enc) {
            let _ = sock.send_to(pkt, self.relay).await;
        }
    }
}

/// Handle one inbound datagram for a wg endpoint. Returns Some((kind,id,ns)) for ping/pong payloads.
async fn wg_rx(
    end: &mut WgEnd,
    sock: &UdpSocket,
    datagram: &[u8],
    src: SocketAddr,
    dec: &mut [u8],
    enc: &mut [u8],
) -> Option<(String, u32, u64, [u8; 4])> {
    if src != end.relay {
        return None;
    }
    let Ok(packet) = Tunn::parse_incoming_packet(datagram) else { return None };
    let mut out = None;
    match end.tunn.decapsulate(Some(src.ip()), datagram, dec) {
        TunnResult::WriteToNetwork(pkt) => {
            let _ = sock.send_to(pkt, src).await;
        }
        TunnResult::WriteToTunnelV4(pkt, _) | TunnResult::WriteToTunnelV6(pkt, _) => {
            if let Some((src_vip, _dst, payload)) = ipv4_unwrap(pkt) {
                if let Some((kind, id, ns)) = parse_pingpong(payload) {
                    out = Some((kind.to_string(), id, ns, src_vip));
                    if kind == "PING" && !end.no_pong {
                        let reply = ipv4_wrap(end.vip, src_vip, &pong(id, ns));
                        if let TunnResult::WriteToNetwork(e) = end.tunn.encapsulate(&reply, enc) {
                            let _ = sock.send_to(e, end.relay).await;
                        }
                    }
                } else if let Some(seq) = parse_mka(payload) {
                    out = Some(("MKA".to_string(), seq, 0, src_vip));
                } else {
                    log(jevent("inner_rx_other", &[("end", end.id.into()), ("len", payload.len().into())]));
                }
            }
        }
        TunnResult::Err(e) => {
            log(jevent("wg_err", &[("end", end.id.into()), ("err", format!("{e:?}").into())]));
        }
        _ => {}
    }
    flush_queued(&mut end.tunn, sock, src, dec, end.id).await;
    let _ = packet;
    out
}

// ---------- wireguard scenarios ----------

fn wg_common(args: &Args) -> Result<(u8, String, String, Option<u16>)> {
    let id: u8 = args.get_or("id", "1").parse()?;
    // client_vip(254) collides with RELAY_VIP: relay-local dispatch would
    // swallow traffic for such a client and the relay would impersonate it.
    if id == RELAY_VIP[3] {
        anyhow::bail!("peer id {id} collides with the relay vip — reserved");
    }
    let priv_hex = args.need("priv")?.to_string();
    let relaypub = args.need("relaypub")?.to_string();
    let ka = if args.flags.contains("noka") { None } else { Some(args.u64("ka", 25) as u16) };
    Ok((id, priv_hex, relaypub, ka))
}

async fn run_handshake(args: &Args) -> Result<()> {
    let (id, priv_hex, relaypub, ka) = wg_common(args)?;
    let relay = resolve_relay(args.need("relay")?).await?;
    let n = args.u64("n", 3);
    let sock = UdpSocket::bind(("0.0.0.0", 0)).await?;
    let mut enc = vec![0u8; 4096];
    let mut dec = vec![0u8; 4096];
    for attempt in 0..n {
        let mut end = WgEnd::new(id, &priv_hex, &relaypub, relay, ka)?;
        let t0 = Instant::now();
        end.kick_handshake(&sock, &mut enc).await;
        let mut buf = [0u8; 2048];
        let got = tokio::time::timeout(Duration::from_secs(3), sock.recv_from(&mut buf)).await;
        match got {
            Ok(Ok((len, src))) => {
                let dgram = buf[..len].to_vec();
                // Only count a response if boringtun authenticated it and installed a session.
                let is_resp = len > 0 && dgram[0] == 2 && src == relay;
                wg_rx(&mut end, &sock, &dgram, src, &mut dec, &mut enc).await;
                let authenticated = is_resp && end.tunn.time_since_last_handshake().is_some();
                log(jevent("handshake_result", &[
                    ("attempt", (attempt as u64).into()),
                    ("ok", authenticated.into()),
                    ("rtt_ms", (t0.elapsed().as_secs_f64() * 1000.0).into()),
                    ("src", src.to_string().into()),
                    ("relay", relay.to_string().into()),
                    ("type", (dgram.first().copied().unwrap_or(0) as u64).into()),
                    ("len", len.into()),
                ]));
            }
            _ => {
                log(jevent("handshake_result", &[
                    ("attempt", (attempt as u64).into()),
                    ("ok", false.into()),
                    ("timeout", true.into()),
                    ("relay", relay.to_string().into()),
                ]));
            }
        }
    }
    Ok(())
}

/// Ping the relay (or another client through the relay) inside the WG tunnel.
async fn run_ping(args: &Args) -> Result<()> {
    let (id, priv_hex, relaypub, ka) = wg_common(args)?;
    let relay = resolve_relay(args.need("relay")?).await?;
    let n = args.u64("n", 10) as u32;
    let interval = Duration::from_millis(args.u64("interval_ms", 500));
    let target = args.get_or("target", "relay");
    let dst_vip = if target == "relay" {
        RELAY_VIP
    } else {
        client_vip(target.parse()?)
    };
    let sock = UdpSocket::bind(("0.0.0.0", 0)).await?;
    let mut end = WgEnd::new(id, &priv_hex, &relaypub, relay, ka)?;
    let mut enc = vec![0u8; 8192];
    let mut dec = vec![0u8; 8192];
    end.kick_handshake(&sock, &mut enc).await;
    log(jevent("ping_start", &[("target", target.into()), ("n", (n as u64).into())]));

    let mut buf = [0u8; 4096];
    let mut next_send = Instant::now() + Duration::from_millis(1200); // let handshake land
    let mut seq = 0u32;
    let mut sent_ids: std::collections::HashMap<u32, Instant> = Default::default();
    let mut got = 0u32;
    let deadline = Instant::now() + interval * n + Duration::from_secs(6);
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    tick.tick().await;
    while Instant::now() < deadline {
        tokio::select! {
            r = sock.recv_from(&mut buf) => {
                if let Ok((len, src)) = r {
                    let dgram = buf[..len].to_vec();
                    if let Some((kind, pid, ns, src_vip)) = wg_rx(&mut end, &sock, &dgram, src, &mut dec, &mut enc).await {
                        if kind == "PONG" {
                            if let Some(t0) = sent_ids.remove(&pid) {
                                got += 1;
                                log(jevent("pong_rx", &[
                                    ("id", (pid as u64).into()),
                                    ("rtt_ms", (t0.elapsed().as_secs_f64() * 1000.0).into()),
                                    ("src_vip", format!("{}.{}.{}.{}", src_vip[0], src_vip[1], src_vip[2], src_vip[3]).into()),
                                    ("owd_ms_back", ((now_unix_ns().saturating_sub(ns)) as f64 / 1e6).into()),
                                ]));
                            }
                        }
                    }
                }
            }
            _ = tick.tick() => {
                end.pump_timers(&sock, &mut enc).await;
                if seq < n && Instant::now() >= next_send {
                    end.send_inner(&sock, dst_vip, &ping(seq, now_unix_ns()), &mut enc).await;
                    sent_ids.insert(seq, Instant::now());
                    seq += 1;
                    next_send = Instant::now() + interval;
                }
            }
        }
    }
    log(jevent("ping_summary", &[("sent", (seq as u64).into()), ("got", (got as u64).into())]));
    Ok(())
}

/// WG session with persistent keepalive + app heartbeat markers; long running.
async fn run_ka(args: &Args) -> Result<()> {
    let (id, priv_hex, relaypub, ka) = wg_common(args)?;
    let relay = resolve_relay(args.need("relay")?).await?;
    let dur = Duration::from_secs(args.u64("dur", 300));
    let interval = Duration::from_secs(args.u64("interval", 25));
    let sock = UdpSocket::bind(("0.0.0.0", 0)).await?;
    let mut end = WgEnd::new(id, &priv_hex, &relaypub, relay, ka)?;
    let mut enc = vec![0u8; 8192];
    let mut dec = vec![0u8; 8192];
    end.kick_handshake(&sock, &mut enc).await;
    log(jevent("ka_start", &[
        ("id", (id as u64).into()),
        ("dur_s", (dur.as_secs()).into()),
        ("ka_secs", ka.unwrap_or(0).into()),
        ("local_port", sock.local_addr()?.port().into()),
    ]));
    let mut buf = [0u8; 4096];
    let deadline = Instant::now() + dur;
    let mut next_mka = Instant::now() + Duration::from_secs(2);
    let mut mka_seq = 0u32;
    let mut rx_data = 0u64;
    let mut pongs = 0u64;
    let mut ping_sent = 0u64;
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    tick.tick().await;
    while Instant::now() < deadline {
        tokio::select! {
            r = sock.recv_from(&mut buf) => {
                if let Ok((len, src)) = r {
                    rx_data += 1;
                    let dgram = buf[..len].to_vec();
                    if let Some((kind, pid, _ns, src_vip)) = wg_rx(&mut end, &sock, &dgram, src, &mut dec, &mut enc).await {
                        if kind == "PONG" {
                            pongs += 1;
                        }
                        log(jevent("ka_rx_inner", &[
                            ("kind", kind.into()),
                            ("id", (pid as u64).into()),
                            ("src_vip", format!("{}.{}.{}.{}", src_vip[0],src_vip[1],src_vip[2],src_vip[3]).into()),
                        ]));
                    }
                }
            }
            _ = tick.tick() => {
                end.pump_timers(&sock, &mut enc).await;
                if Instant::now() >= next_mka {
                    // bidirectional proof: ping the relay (pong must come back) + MKA marker
                    end.send_inner(&sock, RELAY_VIP, &ping(mka_seq, now_unix_ns()), &mut enc).await;
                    ping_sent += 1;
                    end.send_inner(&sock, RELAY_VIP, &mka(mka_seq), &mut enc).await;
                    mka_seq += 1;
                    next_mka = Instant::now() + interval;
                }
            }
        }
    }
    log(jevent("ka_end", &[
        ("mka_sent", (mka_seq as u64).into()),
        ("ping_sent", ping_sent.into()),
        ("pong_recv", pongs.into()),
        ("rx_datagrams", rx_data.into()),
    ]));
    Ok(())
}

/// WG session up, then go silent (no app traffic). Counts anything that arrives.
/// With --noka there is no persistent keepalive, so after the handshake the
/// client is truly silent — the gap-test subject.
async fn run_listen(args: &Args) -> Result<()> {
    let (id, priv_hex, relaypub, ka) = wg_common(args)?;
    let relay = resolve_relay(args.need("relay")?).await?;
    let dur = Duration::from_secs(args.u64("dur", 600));
    let sock = UdpSocket::bind(("0.0.0.0", 0)).await?;
    let mut end = WgEnd::new(id, &priv_hex, &relaypub, relay, ka)?;
    let mut enc = vec![0u8; 8192];
    let mut dec = vec![0u8; 8192];
    end.kick_handshake(&sock, &mut enc).await;
    log(jevent("listen_start", &[
        ("id", (id as u64).into()),
        ("dur_s", dur.as_secs().into()),
        ("noka", ka.is_none().into()),
        ("local_port", sock.local_addr()?.port().into()),
    ]));
    // No registration traffic: the relay learned our endpoint from the
    // handshake init itself. With --noka a pure-handshake session has zero
    // protocol triggers to transmit again (no data sent => no rekey-on-send,
    // no data received => no response-keepalive), so it is truly silent.
    tokio::time::sleep(Duration::from_millis(800)).await;
    log(jevent("listen_silent_now", &[]));
    let silence_start = Instant::now();

    let mut buf = [0u8; 4096];
    let deadline = Instant::now() + dur;
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.tick().await;
    while Instant::now() < deadline {
        tokio::select! {
            r = sock.recv_from(&mut buf) => {
                if let Ok((len, src)) = r {
                    let dgram = buf[..len].to_vec();
                    let since_silence = silence_start.elapsed().as_secs_f64();
                    // raw-plane probe datagrams (relay spontaneous shots)
                    if len >= 16 && &dgram[..4] == PROBE_MAGIC {
                        let seq = u32::from_be_bytes(dgram[4..8].try_into().unwrap());
                        let txns = u64::from_be_bytes(dgram[8..16].try_into().unwrap());
                        log(jevent("rawprobe_rx", &[
                            ("seq", (seq as u64).into()),
                            ("after_silence_s", since_silence.into()),
                            ("owd_ms", ((now_unix_ns().saturating_sub(txns)) as f64 / 1e6).into()),
                            ("src", src.to_string().into()),
                        ]));
                        continue;
                    }
                    let outer_type = if len >= 4 { dgram[0] } else { 0 };
                    if let Some((kind, pid, ns, src_vip)) = wg_rx(&mut end, &sock, &dgram, src, &mut dec, &mut enc).await {
                        log(jevent("listen_rx", &[
                            ("kind", kind.into()),
                            ("id", (pid as u64).into()),
                            ("after_silence_s", since_silence.into()),
                            ("owd_ms", ((now_unix_ns().saturating_sub(ns)) as f64 / 1e6).into()),
                            ("src_vip", format!("{}.{}.{}.{}", src_vip[0],src_vip[1],src_vip[2],src_vip[3]).into()),
                            ("outer_type", (outer_type as u64).into()),
                            // NOTE: auto-pong replies break the silence. The gap analysis
                            // uses after_silence_s of arrivals regardless.
                        ]));
                    } else {
                        log(jevent("listen_rx_undec", &[
                            ("after_silence_s", since_silence.into()),
                            ("outer_type", (outer_type as u64).into()),
                            ("len", len.into()),
                        ]));
                    }
                }
            }
            _ = tick.tick() => {
                // IMPORTANT: pumping timers can produce keepalives/rekeys, breaking
                // silence. We still pump (WG requires it), but for pure-silence
                // measurement the relay probes are rawplane (no client reply needed).
                end.pump_timers(&sock, &mut enc).await;
            }
        }
    }
    log(jevent("listen_end", &[]));
    Ok(())
}

// ---------- duo: two client identities in one process ----------

async fn run_duo(args: &Args) -> Result<()> {
    let relay = resolve_relay(args.need("relay")?).await?;
    let relaypub = args.need("relaypub")?.to_string();
    let priv1 = args.need("priv1")?.to_string();
    let priv2 = args.need("priv2")?.to_string();
    let sub = args.positional.get(1).map(|s| s.as_str()).unwrap_or("pingmatrix");
    let ka = if args.flags.contains("noka") { None } else { Some(args.u64("ka", 25) as u16) };

    // separate sockets: distinct NAT mappings like two devices behind one router
    let sock1 = UdpSocket::bind(("0.0.0.0", 0)).await?;
    let sock2 = UdpSocket::bind(("0.0.0.0", 0)).await?;
    let mut a = WgEnd::new(1, &priv1, &relaypub, relay, ka)?;
    let mut b = WgEnd::new(2, &priv2, &relaypub, relay, ka)?;
    let mut enc = vec![0u8; 8192];
    let mut dec = vec![0u8; 8192];
    a.kick_handshake(&sock1, &mut enc).await;
    b.kick_handshake(&sock2, &mut enc).await;
    log(jevent("duo_start", &[
        ("sub", sub.into()),
        ("port_a", sock1.local_addr()?.port().into()),
        ("port_b", sock2.local_addr()?.port().into()),
    ]));
    tokio::time::sleep(Duration::from_millis(1500)).await;

    match sub {
        "pingmatrix" => duo_pingmatrix(&mut a, &sock1, &mut b, &sock2, args, enc, dec).await,
        "gaps" => duo_gaps(&mut a, &sock1, &mut b, &sock2, args, enc, dec).await,
        "flood" => duo_flood(&mut a, &sock1, &mut b, &sock2, args, enc, dec).await,
        other => anyhow::bail!("unknown duo subscenario {other}"),
    }
}

async fn duo_pingmatrix(
    a: &mut WgEnd, sock1: &UdpSocket,
    b: &mut WgEnd, sock2: &UdpSocket,
    _args: &Args, mut enc: Vec<u8>, mut dec: Vec<u8>,
) -> Result<()> {
    // A pings B through the relay; B auto-pongs. Measure full path RTT.
    let mut buf1 = [0u8; 4096];
    let mut buf2 = [0u8; 4096];
    let mut sent: std::collections::HashMap<u32, Instant> = Default::default();
    let mut seq = 0u32;
    let n = 10u32;
    let mut got = 0u32;
    let mut next_send = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut tick = tokio::time::interval(Duration::from_millis(150));
    tick.tick().await;
    while Instant::now() < deadline {
        tokio::select! {
            r = sock1.recv_from(&mut buf1) => {
                if let Ok((len, src)) = r {
                    let dgram = buf1[..len].to_vec();
                    if let Some((kind, pid, _ns, _sv)) = wg_rx(a, sock1, &dgram, src, &mut dec, &mut enc).await {
                        if kind == "PONG" {
                            if let Some(t0) = sent.remove(&pid) {
                                got += 1;
                                log(jevent("duo_pong", &[("id", (pid as u64).into()), ("rtt_ms", (t0.elapsed().as_secs_f64()*1000.0).into())]));
                            }
                        }
                    }
                }
            }
            r = sock2.recv_from(&mut buf2) => {
                if let Ok((len, src)) = r {
                    let dgram = buf2[..len].to_vec();
                    let _ = wg_rx(b, sock2, &dgram, src, &mut dec, &mut enc).await;
                }
            }
            _ = tick.tick() => {
                a.pump_timers(sock1, &mut enc).await;
                b.pump_timers(sock2, &mut enc).await;
                if seq < n && Instant::now() >= next_send {
                    a.send_inner(sock1, client_vip(2), &ping(seq, now_unix_ns()), &mut enc).await;
                    sent.insert(seq, Instant::now());
                    seq += 1;
                    next_send = Instant::now() + Duration::from_millis(500);
                }
            }
        }
    }
    log(jevent("duo_pingmatrix_summary", &[("sent", (seq as u64).into()), ("got", (got as u64).into())]));
    Ok(())
}

/// Gap scan: B silent (noka recommended), A fires ping pairs at increasing gaps
/// after B's last transmission. Each pair: probe whether delivery through the
/// relay still works when B has been silent for `gap` seconds.
async fn duo_gaps(
    a: &mut WgEnd, sock1: &UdpSocket,
    b: &mut WgEnd, sock2: &UdpSocket,
    args: &Args, mut enc: Vec<u8>, mut dec: Vec<u8>,
) -> Result<()> {
    let gaps: Vec<u64> = args.get("gaps")
        .map(|s| s.split(',').filter_map(|x| x.trim().parse().ok()).collect())
        .unwrap_or_else(|| vec![5, 30, 60, 120]);
    let mut buf1 = [0u8; 4096];
    let mut buf2 = [0u8; 4096];
    log(jevent("gaps_plan", &[("gaps", format!("{gaps:?}").into())]));

    // Warmup: A ping B once to confirm the path is live and record baseline.
    // Then B goes silent for gap_i; at the end of the gap A fires 2 pings.
    // Delivery of those pings (as PONGs back to A) is the binary verdict.
    // NOTE: B's own pong for the probe ping refreshes B's mappings — that's why
    // only the FIRST ping of each pair is meaningful; the second is a control.
    let mut ping_id = 100u32;
    let mut b_last_tx = Instant::now();
    // helper macro-ish: drain both sockets, servicing auto-pongs and timer pumps,
    // tracking whether B transmitted. Inline because async borrows.
    macro_rules! service {
        ($dur:expr) => {{
            let end_t = Instant::now() + $dur;
            let mut tick = tokio::time::interval(Duration::from_millis(100));
            tick.tick().await;
            while Instant::now() < end_t {
                tokio::select! {
                    r = sock1.recv_from(&mut buf1) => {
                        if let Ok((len, src)) = r {
                            let dgram = buf1[..len].to_vec();
                            let _ = wg_rx(a, sock1, &dgram, src, &mut dec, &mut enc).await;
                        }
                    }
                    r = sock2.recv_from(&mut buf2) => {
                        if let Ok((len, src)) = r {
                            let dgram = buf2[..len].to_vec();
                            // if B auto-pongs, that is a B transmit: b_last_tx moves
                            if let Some((kind, _pid, _ns, _sv)) = wg_rx(b, sock2, &dgram, src, &mut dec, &mut enc).await {
                                if kind == "PING" {
                                    b_last_tx = Instant::now(); // approx: pong just went out
                                }
                            }
                        }
                    }
                    _ = tick.tick() => {
                        a.pump_timers(sock1, &mut enc).await;
                        b.pump_timers(sock2, &mut enc).await;
                    }
                }
            }
        }};
    }

    // warmup exchange
    a.send_inner(sock1, client_vip(2), &ping(ping_id, now_unix_ns()), &mut enc).await;
    ping_id += 1;
    service!(Duration::from_millis(1500));
    b_last_tx = Instant::now();

    for gap in gaps {
        // wait out the gap, servicing background traffic (B must stay silent:
        // with --noka there are no persistent keepalives; WG-level rekeys are
        // inactive because B never sends data)
        log(jevent("gap_wait", &[("gap_s", (gap as u64).into())]));
        service!(Duration::from_secs(gap));
        // probe: fire 2 pings 400ms apart, collect pongs for 3s
        let probe1 = ping_id;
        let mut pongs: Vec<u32> = Vec::new();
        a.send_inner(sock1, client_vip(2), &ping(ping_id, now_unix_ns()), &mut enc).await;
        ping_id += 1;
        let collect_until = Instant::now() + Duration::from_secs(3);
        let mut sent_second = false;
        let mut tick = tokio::time::interval(Duration::from_millis(80));
        tick.tick().await;
        while Instant::now() < collect_until {
            tokio::select! {
                r = sock1.recv_from(&mut buf1) => {
                    if let Ok((len, src)) = r {
                        let dgram = buf1[..len].to_vec();
                        if let Some((kind, pid, _ns, _sv)) = wg_rx(a, sock1, &dgram, src, &mut dec, &mut enc).await {
                            if kind == "PONG" && pid >= probe1 {
                                pongs.push(pid);
                            }
                        }
                    }
                }
                r = sock2.recv_from(&mut buf2) => {
                    if let Ok((len, src)) = r {
                        let dgram = buf2[..len].to_vec();
                        let _ = wg_rx(b, sock2, &dgram, src, &mut dec, &mut enc).await;
                    }
                }
                _ = tick.tick() => {
                    a.pump_timers(sock1, &mut enc).await;
                    b.pump_timers(sock2, &mut enc).await;
                    if !sent_second && collect_until - Instant::now() < Duration::from_millis(2600) {
                        a.send_inner(sock1, client_vip(2), &ping(ping_id, now_unix_ns()), &mut enc).await;
                        ping_id += 1;
                        sent_second = true;
                    }
                }
            }
        }
        log(jevent("gap_result", &[
            ("gap_s", (gap as u64).into()),
            ("first_ping_id", (probe1 as u64).into()),
            ("pongs", format!("{pongs:?}").into()),
            ("first_arrived", pongs.contains(&probe1).into()),
        ]));
        let _ = b_last_tx;
    }
    log(jevent("gaps_done", &[]));
    Ok(())
}

/// Bandwidth probe: A floods B through the relay at a target rate; count arrivals.
async fn duo_flood(
    a: &mut WgEnd, sock1: &UdpSocket,
    b: &mut WgEnd, sock2: &UdpSocket,
    args: &Args, mut enc: Vec<u8>, mut dec: Vec<u8>,
) -> Result<()> {
    let mbps = args.u64("mbps", 10) as f64;
    let dur = Duration::from_secs(args.u64("dur", 8));
    let size = args.u64("size", 1000) as usize;
    // datagrams per second: payload size + wg overhead ~60B + ip/udp 28B
    let per_dgram_bytes = size as f64 + 88.0;
    let dps = (mbps * 1e6 / 8.0) / per_dgram_bytes;
    let interval = Duration::from_secs_f64(1.0 / dps.max(1.0));
    log(jevent("flood_plan", &[("mbps", mbps.into()), ("dps", dps.into()), ("size", (size as u64).into())]));

    let mut buf1 = [0u8; 4096];
    let mut buf2 = [0u8; 4096];
    let mut b_rx_bytes = 0u64;
    let mut b_rx_count = 0u64;
    let mut tx_count = 0u64;
    let mut seq = 0u32;

    // MKA payloads: forwarded but never ponged, so the flood is one-directional
    // and loss attribution is clean.
    let payload = {
        let mut p = mka(0);
        p.resize(size.max(16), 0xAB);
        p
    };
    let deadline = Instant::now() + dur;
    let drain_deadline = deadline + Duration::from_secs(2);
    let mut next_send = Instant::now();
    let mut last_report = Instant::now();
    // Housekeeping tick for wg timers/progress only — packet pacing is driven
    // by a per-packet sleep so sends are NOT released in tick-sized bursts.
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.tick().await;
    while Instant::now() < drain_deadline {
        let sending = Instant::now() < deadline && tx_count < 2_000_000;
        tokio::select! {
            r = sock1.recv_from(&mut buf1) => {
                if let Ok((len, src)) = r {
                    let dgram = buf1[..len].to_vec();
                    let _ = wg_rx(a, sock1, &dgram, src, &mut dec, &mut enc).await;
                }
            }
            r = sock2.recv_from(&mut buf2) => {
                if let Ok((len, src)) = r {
                    let dgram = buf2[..len].to_vec();
                    if let Some((kind, _pid, _ns, _sv)) = wg_rx(b, sock2, &dgram, src, &mut dec, &mut enc).await {
                        if kind == "MKA" {
                            b_rx_count += 1;
                            b_rx_bytes += (size + 88) as u64;
                        }
                    }
                }
            }
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(next_send)), if sending => {
                // stamp seq into the id field — one packet per scheduled slot
                let mut pl = payload.clone();
                pl[4..8].copy_from_slice(&seq.to_be_bytes());
                a.send_inner(sock1, client_vip(2), &pl, &mut enc).await;
                seq = seq.wrapping_add(1);
                tx_count += 1;
                next_send += interval;
                if next_send + Duration::from_millis(500) < Instant::now() {
                    // far behind (e.g. blocked on a synchronous batch of
                    // receives): rebase rather than burst-catch-up
                    next_send = Instant::now();
                }
            }
            _ = tick.tick() => {
                a.pump_timers(sock1, &mut enc).await;
                b.pump_timers(sock2, &mut enc).await;
                if last_report.elapsed() > Duration::from_secs(2) {
                    last_report = Instant::now();
                    log(jevent("flood_progress", &[("tx", tx_count.into()), ("rx", b_rx_count.into())]));
                }
            }
        }
    }
    let goodput = if dur.as_secs() > 0 { b_rx_bytes as f64 * 8.0 / dur.as_secs() as f64 / 1e6 } else { 0.0 };
    log(jevent("flood_summary", &[
        ("tx", tx_count.into()),
        ("rx", b_rx_count.into()),
        ("loss_pct", if tx_count > 0 { (100.0 * (1.0 - b_rx_count as f64 / tx_count as f64)) } else { 0.0 }.into()),
        ("goodput_mbps", goodput.into()),
    ]));
    Ok(())
}

// ---------- natprobe: coturn-death replication ----------
//
// The relay fires raw probe datagrams at the reflexive (NAT-mapped) address of
// a socket that NEVER sent anything to the relay. This is exactly what coturn's
// relay did: spontaneous cluster-egress to a client address learned through a
// side channel. Controls:
//  - multiple STUN servers reveal symmetric NAT (mapped port varies per
//    destination), which would independently explain drops;
//  - the reflexive address itself proves the home NAT mapping.
async fn run_natprobe(args: &Args) -> Result<()> {
    let relay = resolve_relay(args.need("relay")?).await?;
    let stun_servers = args.get_or("stun", "stun.miwifi.com:3478,stun.qq.com:3478,stun.l.google.com:19302");
    let count = args.u64("count", 6) as u32;
    let listen_dur = Duration::from_secs(args.u64("dur", 8));

    let sock = UdpSocket::bind(("0.0.0.0", 0)).await?;
    use tokio::net::lookup_host;
    let mut mappings: Vec<(String, SocketAddr)> = Vec::new();
    for server in stun_servers.split(',') {
        let server = server.trim();
        let Ok(Some(sa)) = lookup_host(server).await.map(|mut it| it.next()) else {
            log(jevent("stun_err", &[("server", server.into()), ("err", "resolve".into())]));
            continue;
        };
        match stun::binding_query(&sock, sa).await {
            Ok(mapped) => {
                log(jevent("stun_mapped", &[("server", server.into()), ("mapped", mapped.to_string().into())]));
                mappings.push((server.to_string(), mapped));
            }
            Err(e) => {
                log(jevent("stun_err", &[("server", server.into()), ("err", format!("{e:#}").into())]));
            }
        }
    }
    let symmetric = mappings.len() > 1 && mappings.iter().any(|(_, m)| *m != mappings[0].1);
    log(jevent("nat_type_probe", &[("symmetric_suspected", symmetric.into()), ("mappings", format!("{:?}", mappings.iter().map(|(_, m)| m.to_string()).collect::<Vec<_>>()).into())]));
    let Some((first_server, first_mapped)) = mappings.first().cloned() else {
        anyhow::bail!("no stun server answered — cannot discover mapping");
    };

    // The first mapping may have aged while later servers were queried:
    // refresh it through the server that minted it immediately before firing.
    let mut mapped = first_mapped;
    if let Some(sa) = lookup_host(&first_server).await.ok().and_then(|mut it| it.next()) {
        match stun::binding_query(&sock, sa).await {
            Ok(fresh) => {
                if fresh != first_mapped {
                    log(jevent("stun_refresh_changed", &[("from", first_mapped.to_string().into()), ("to", fresh.to_string().into())]));
                    mapped = fresh;
                } else {
                    log(jevent("stun_refresh_ok", &[("mapped", fresh.to_string().into())]));
                }
            }
            Err(e) => {
                log(jevent("stun_refresh_err", &[("err", format!("{e:#}").into())]));
            }
        }
    }

    // Now command the relay to fire at the mapped address.
    let ctrl = UdpSocket::bind(("0.0.0.0", 0)).await?;
    let mut dgram = Vec::new();
    dgram.extend_from_slice(CMD_MAGIC);
    dgram.extend_from_slice(format!(" rawfire {} {} {} 300", mapped.ip(), mapped.port(), count).as_bytes());
    ctrl.send_to(&dgram, relay).await?;
    log(jevent("rawfire_requested", &[("mapped", mapped.to_string().into())]));

    // The relay's reply decides whether the fire was accepted at all — a
    // rejected command must not masquerade as a genuine zero-arrival result.
    let mut cbuf = [0u8; 512];
    match tokio::time::timeout(Duration::from_millis(1500), ctrl.recv_from(&mut cbuf)).await {
        Ok(Ok((len, _))) => {
            let data = &cbuf[..len];
            let text = if data.len() >= 4 && &data[..4] == RPL_MAGIC {
                String::from_utf8_lossy(&data[4..]).into_owned()
            } else {
                String::from_utf8_lossy(data).into_owned()
            };
            log(jevent("rawfire_reply", &[("text", text.clone().into())]));
            if text.trim_start().starts_with("err") {
                log(jevent("natprobe_end", &[("arrivals", 0.into()), ("expected", (count as u64).into()), ("aborted", "rawfire rejected".into())]));
                anyhow::bail!("relay rejected rawfire: {text}");
            }
        }
        _ => {
            log(jevent("rawfire_reply", &[("text", "none".into())]));
        }
    }

    // listen for probe arrivals on the mapped socket
    let mut buf = [0u8; 2048];
    let deadline = Instant::now() + listen_dur;
    let mut arrivals = 0u64;
    let mut seen = std::collections::HashSet::new();
    while Instant::now() < deadline {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left.min(Duration::from_secs(1)), sock.recv_from(&mut buf)).await {
            Ok(Ok((len, src))) => {
                let data = &buf[..len];
                if len >= 16 && &data[..4] == PROBE_MAGIC {
                    let seq = u32::from_be_bytes(data[4..8].try_into().unwrap());
                    let txns = u64::from_be_bytes(data[8..16].try_into().unwrap());
                    // Count each in-range sequence once: duplicates and
                    // out-of-range seqs cannot inflate the arrival count.
                    if seq < count && seen.insert(seq) {
                        arrivals += 1;
                        log(jevent("natprobe_rx", &[
                            ("seq", (seq as u64).into()),
                            ("owd_ms", ((now_unix_ns().saturating_sub(txns)) as f64 / 1e6).into()),
                            ("src", src.to_string().into()),
                        ]));
                    } else {
                        log(jevent("natprobe_stray", &[
                            ("seq", (seq as u64).into()),
                            ("src", src.to_string().into()),
                        ]));
                    }
                }
            }
            _ => {}
        }
    }
    log(jevent("natprobe_end", &[("arrivals", arrivals.into()), ("expected", (count as u64).into()), ("symmetric_suspected", symmetric.into())]));
    Ok(())
}
