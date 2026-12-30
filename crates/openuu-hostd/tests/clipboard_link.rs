//! The clipboard sync between two real peer connections whose packets go through a simulated way:
//! delayed, queued behind a bottleneck, lost or stalled. Reports how fast copied files arrive and
//! how long input and the picture wait meanwhile.
//!
//! Not one of the tests that run by themselves:
//! `cargo test --release -p openuu-hostd --test clipboard_link -- --ignored --nocapture`
//!
//! The way is set by `LINK_RTT_MS`, `LINK_UP_MBIT` (controller to host), `LINK_DOWN_MBIT`,
//! `LINK_BUFFER_MS` (what the bottleneck holds, in time at its rate), `LINK_LOSS_PCT`,
//! `LINK_VIDEO_MBIT` and `LINK_MB` (the size of each file). `LINK_RUN` picks from `idle`,
//! `upload`, `download` and `stall`. `LINK_RTT_MS=0` connects the two without a way in between.

use anyhow::{Context, Result, ensure};
use openuu_core::clipboard::{self, Clip, Config, Count, Event, Pasteboard, Role, Running};
use rand::{Rng, SeedableRng, rngs::StdRng};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use webrtc::api::APIBuilder;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
use webrtc::ice::mdns::MulticastDnsMode;
use webrtc::ice::network_type::NetworkType;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;

/// How often the controller sends a key or a click, and the pointer moves.
const KEY_EVERY: Duration = Duration::from_millis(20);
const MOVE_EVERY: Duration = Duration::from_millis(8);
const KEY_BYTES: usize = 100;
const MOVE_BYTES: usize = 48;

fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

fn env(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .map(|v| v.parse().unwrap_or_else(|_| panic!("{name}={v}")))
        .unwrap_or(default)
}

/// One direction of the way.
#[derive(Clone, Copy)]
struct Way {
    /// Bytes a second through the bottleneck.
    rate: f64,
    /// One way, after the bottleneck.
    delay: Duration,
    /// Bytes that may wait for the bottleneck; more are dropped.
    buffer: usize,
    loss: f64,
}

struct Hop {
    way: Way,
    /// When the bottleneck is free again, and the dice.
    free: Mutex<(Instant, StdRng)>,
    stalled: Arc<AtomicBool>,
}

impl Hop {
    /// When a packet of `len` bytes gets to the other end and how long it waited for the
    /// bottleneck, unless the way loses it.
    fn admit(&self, len: usize) -> Option<(Instant, Duration)> {
        let mut free = self.free.lock().unwrap();
        if self.stalled.load(Ordering::Relaxed) || free.1.gen_bool(self.way.loss) {
            return None;
        }
        let now = Instant::now();
        let waiting = free.0.saturating_duration_since(now);
        if waiting.as_secs_f64() * self.way.rate + len as f64 > self.way.buffer as f64 {
            return None;
        }
        free.0 = free.0.max(now) + Duration::from_secs_f64(len as f64 / self.way.rate);
        Some((free.0 + self.way.delay, waiting))
    }
}

/// Carries what arrives at `from` through `hop` and sends it from `out` to `to`. On threads of
/// their own, so that what the two ends are busy with does not delay the way between them.
fn forward(from: Arc<UdpSocket>, hop: Arc<Hop>, out: Arc<UdpSocket>, to: SocketAddr) {
    let (tx, rx) = std::sync::mpsc::channel::<(Instant, Vec<u8>)>();
    std::thread::spawn(move || {
        let mut buf = vec![0; 65536];
        while let Ok((n, _)) = from.recv_from(&mut buf) {
            if let Some((at, _)) = hop.admit(n)
                && tx.send((at, buf[..n].to_vec())).is_err()
            {
                return;
            }
        }
    });
    std::thread::spawn(move || {
        while let Ok((at, packet)) = rx.recv() {
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            let _ = out.send_to(&packet, to);
        }
    });
}

/// How long each simulated video packet waited, or that it was dropped, by when it was sent.
type Video = Arc<Mutex<Vec<(Instant, Option<Duration>)>>>;

/// Pictures through the same bottleneck as what comes down, 30 a second.
fn picture(hop: Arc<Hop>, rate: f64, seen: Video) {
    std::thread::spawn(move || {
        let mut next = Instant::now();
        loop {
            next += Duration::from_millis(33);
            std::thread::sleep(next.saturating_duration_since(Instant::now()));
            let mut left = (rate * 0.033) as usize;
            while left > 0 {
                let len = left.min(1200);
                left -= len;
                let waited = hop.admit(len).map(|(_, waited)| waited);
                seen.lock().unwrap().push((Instant::now(), waited));
            }
        }
    });
}

#[derive(Default)]
struct Board {
    count: AtomicI64,
    file: Mutex<Option<PathBuf>>,
    /// When something was last put on it, and the file it was.
    written: watch::Sender<Option<(Instant, PathBuf)>>,
}

impl Board {
    fn copy(&self, file: &Path) {
        *self.file.lock().unwrap() = Some(file.to_owned());
        self.count.fetch_add(1, Ordering::SeqCst);
    }
}

impl Pasteboard for Board {
    fn change_count(&self) -> Count {
        Count::Open(self.count.load(Ordering::SeqCst))
    }

    fn asks(&self) -> bool {
        false
    }

    fn read(&self, _: &Path) -> Result<Option<Clip>, String> {
        Ok(self.file.lock().unwrap().clone().map(|file| Clip {
            files: vec![file],
            ..Clip::default()
        }))
    }

    fn write(&self, clip: &Clip, count: i64) -> Result<Option<i64>, String> {
        if self.count.load(Ordering::SeqCst) != count {
            return Ok(None);
        }
        let next = self.count.fetch_add(1, Ordering::SeqCst) + 1;
        let file = clip.files.first().ok_or("no file")?.clone();
        self.written.send_replace(Some((Instant::now(), file)));
        Ok(Some(next))
    }
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| (i * 31 % 251) as u8 ^ seed).collect()
}

/// How long each input message took, by when it was made.
type Latencies = Arc<Mutex<Vec<(Instant, Duration)>>>;

fn received(channel: &Arc<RTCDataChannel>, into: Latencies) {
    channel.on_message(Box::new(move |message| {
        if let Some(sent) = message.data.first_chunk::<8>() {
            let made = epoch() + Duration::from_micros(u64::from_le_bytes(*sent));
            into.lock().unwrap().push((made, made.elapsed()));
        }
        Box::pin(async {})
    }));
}

/// Sends a message of `size` bytes `every` so often, one after the other as the app does; a send
/// that has to wait counts against the messages behind it.
fn type_along(channel: Arc<RTCDataChannel>, every: Duration, size: usize, made: Arc<Mutex<u64>>) {
    let (tx, mut rx) = mpsc::unbounded_channel::<Instant>();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        loop {
            let at = tick.tick().await.into_std();
            if tx.send(at).is_err() {
                return;
            }
        }
    });
    tokio::spawn(async move {
        while let Some(at) = rx.recv().await {
            if channel.ready_state() != RTCDataChannelState::Open {
                continue;
            }
            let mut message = vec![0; size];
            let micros = at.saturating_duration_since(epoch()).as_micros() as u64;
            message[..8].copy_from_slice(&micros.to_le_bytes());
            if channel.send(&message.into()).await.is_err() {
                return;
            }
            *made.lock().unwrap() += 1;
        }
    });
}

fn sync_over(
    channel: &Arc<RTCDataChannel>,
    role: Role,
    board: Arc<Board>,
    dir: PathBuf,
    events: impl FnMut(Event) + Send + 'static,
) -> Running {
    let (frames_tx, frames) = mpsc::channel::<Vec<u8>>(256);
    channel.on_message(Box::new(move |message| {
        let tx = frames_tx.clone();
        Box::pin(async move {
            let _ = tx.send(message.data.to_vec()).await;
        })
    }));
    let sending = Arc::clone(channel);
    let window = clipboard::window(channel.protocol());
    let send = move |frame: Vec<u8>| {
        let channel = Arc::clone(&sending);
        async move {
            let open = || channel.ready_state() == RTCDataChannelState::Open;
            let queued = || {
                let channel = Arc::clone(&channel);
                async move { channel.buffered_amount().await }
            };
            clipboard::room(open, queued, window).await && channel.send(&frame.into()).await.is_ok()
        }
    };
    let config = Config {
        role,
        dir,
        poll: Duration::from_millis(10),
        window,
    };
    let (switch, enabled) = watch::channel(true);
    // The switch outlasts the sync.
    std::mem::forget(switch);
    clipboard::spawn(config, board, frames, enabled, send, events)
}

/// How the controller opens the clipboard channel.
fn clipboard_init() -> Option<RTCDataChannelInit> {
    Some(RTCDataChannelInit {
        protocol: Some(clipboard::PROTOCOL.to_owned()),
        ..Default::default()
    })
}

async fn peer() -> Result<Arc<RTCPeerConnection>> {
    let mut settings = SettingEngine::default();
    settings.set_ice_multicast_dns_mode(MulticastDnsMode::Disabled);
    settings.set_include_loopback_candidate(true);
    settings.set_ip_filter(Box::new(|ip| ip == IpAddr::V4(Ipv4Addr::LOCALHOST)));
    settings.set_network_types(vec![NetworkType::Udp4]);
    let api = APIBuilder::new().with_setting_engine(settings).build();
    Ok(Arc::new(
        api.new_peer_connection(RTCConfiguration::default()).await?,
    ))
}

/// This side's description once all its candidates are in it.
async fn gathered(pc: &RTCPeerConnection, description: RTCSessionDescription) -> Result<String> {
    let mut done = pc.gathering_complete_promise().await;
    pc.set_local_description(description).await?;
    let _ = done.recv().await;
    Ok(pc.local_description().await.context("no description")?.sdp)
}

/// The port of the one candidate in `sdp`, and `sdp` with `port` in its place.
fn redirect(sdp: &str, port: u16) -> Result<(u16, String)> {
    let mut real = None;
    let lines: Vec<String> = sdp
        .lines()
        .filter_map(|line| {
            if !line.starts_with("a=candidate:") {
                return Some(line.to_owned());
            }
            let mut words: Vec<&str> = line.split(' ').collect();
            let found: u16 = words[5].parse().ok()?;
            // Components and repeats share the socket; one line stands for them.
            if real.is_some() {
                return None;
            }
            real = Some(found);
            let port = port.to_string();
            words[5] = &port;
            Some(words.join(" "))
        })
        .collect();
    Ok((real.context("no candidate")?, lines.join("\r\n") + "\r\n"))
}

struct Session {
    controller: Arc<RTCPeerConnection>,
    host: Arc<RTCPeerConnection>,
    boards: [Arc<Board>; 2],
    keys: Latencies,
    moves: Latencies,
    keys_made: Arc<Mutex<u64>>,
    moves_made: Arc<Mutex<u64>>,
    progress: Arc<Mutex<Vec<(Instant, u64)>>>,
    stalled: Arc<AtomicBool>,
    video: Video,
    _syncs: Arc<Mutex<Vec<Running>>>,
}

#[derive(Clone, Copy)]
struct Settings {
    rtt: Duration,
    up: f64,
    down: f64,
    buffer: Duration,
    loss: f64,
    video: f64,
    bytes: usize,
}

impl Settings {
    fn read() -> Self {
        Self {
            rtt: Duration::from_secs_f64(env("LINK_RTT_MS", 100.0) / 1000.0),
            up: env("LINK_UP_MBIT", 100.0) * 125_000.0,
            down: env("LINK_DOWN_MBIT", 100.0) * 125_000.0,
            buffer: Duration::from_secs_f64(env("LINK_BUFFER_MS", 100.0) / 1000.0),
            loss: env("LINK_LOSS_PCT", 0.0) / 100.0,
            video: env("LINK_VIDEO_MBIT", 8.0) * 125_000.0,
            bytes: (env("LINK_MB", 16.0) * 1_000_000.0) as usize,
        }
    }

    fn way(&self, rate: f64) -> Way {
        Way {
            rate,
            delay: self.rtt / 2,
            buffer: (rate * self.buffer.as_secs_f64()) as usize,
            loss: self.loss,
        }
    }
}

async fn connect(settings: Settings, scratch: &Path) -> Result<Session> {
    let controller = peer().await?;
    let host = peer().await?;
    let boards = [Arc::new(Board::default()), Arc::new(Board::default())];
    let keys: Latencies = Arc::default();
    let moves: Latencies = Arc::default();
    let syncs: Arc<Mutex<Vec<Running>>> = Arc::default();
    let progress: Arc<Mutex<Vec<(Instant, u64)>>> = Arc::default();

    let control = controller.create_data_channel("control", None).await?;
    let pointer = controller
        .create_data_channel(
            "pointer",
            Some(RTCDataChannelInit {
                ordered: Some(false),
                max_retransmits: Some(0),
                ..Default::default()
            }),
        )
        .await?;
    let clipboard = controller
        .create_data_channel(clipboard::CHANNEL, clipboard_init())
        .await?;
    let noted = Arc::clone(&progress);
    let sync = sync_over(
        &clipboard,
        Role::Controller,
        Arc::clone(&boards[0]),
        scratch.join("controller"),
        move |event| {
            if let Event::Sending { done, .. } | Event::Receiving { done, .. } = event {
                noted.lock().unwrap().push((Instant::now(), done));
            }
        },
    );
    syncs.lock().unwrap().push(sync);

    let (host_syncs, board) = (Arc::clone(&syncs), Arc::clone(&boards[1]));
    let (host_keys, host_moves) = (Arc::clone(&keys), Arc::clone(&moves));
    let dir = scratch.join("host");
    let (opened_tx, mut opened) = mpsc::unbounded_channel::<()>();
    host.on_data_channel(Box::new(move |channel| {
        match channel.label() {
            "control" => received(&channel, Arc::clone(&host_keys)),
            "pointer" => received(&channel, Arc::clone(&host_moves)),
            _ => {
                let (syncs, board, dir) =
                    (Arc::clone(&host_syncs), Arc::clone(&board), dir.clone());
                let opened = opened_tx.clone();
                let channel = Arc::clone(&channel);
                let runtime = tokio::runtime::Handle::current();
                channel.clone().on_open(Box::new(move || {
                    let _guard = runtime.enter();
                    let sync = sync_over(&channel, Role::Host, board, dir, |_| {});
                    syncs.lock().unwrap().push(sync);
                    let _ = opened.send(());
                    Box::pin(async {})
                }));
            }
        }
        Box::pin(async {})
    }));

    // The way between them: each side is told the proxy's address for the other.
    let stalled = Arc::new(AtomicBool::new(false));
    let video: Video = Arc::default();
    let through = !settings.rtt.is_zero();
    let proxy = [
        Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?),
        Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?),
    ];
    let offer = controller.create_offer(None).await?;
    let offer = gathered(&controller, offer).await?;
    // proxy[0] stands for the controller, proxy[1] for the host.
    let (controller_port, redirected) = redirect(&offer, proxy[0].local_addr()?.port())?;
    host.set_remote_description(RTCSessionDescription::offer(if through {
        redirected
    } else {
        offer
    })?)
    .await?;
    let answer = host.create_answer(None).await?;
    let answer = gathered(&host, answer).await?;
    let (host_port, redirected) = redirect(&answer, proxy[1].local_addr()?.port())?;
    if through {
        let hop = |rate, seed| {
            Arc::new(Hop {
                way: settings.way(rate),
                free: Mutex::new((Instant::now(), StdRng::seed_from_u64(seed))),
                stalled: Arc::clone(&stalled),
            })
        };
        let (up, down) = (hop(settings.up, 1), hop(settings.down, 2));
        let local = |port| SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        forward(
            Arc::clone(&proxy[1]),
            up,
            Arc::clone(&proxy[0]),
            local(host_port),
        );
        forward(
            Arc::clone(&proxy[0]),
            Arc::clone(&down),
            Arc::clone(&proxy[1]),
            local(controller_port),
        );
        if settings.video > 0.0 {
            picture(down, settings.video, Arc::clone(&video));
        }
    }
    controller
        .set_remote_description(RTCSessionDescription::answer(if through {
            redirected
        } else {
            answer
        })?)
        .await?;
    tokio::time::timeout(Duration::from_secs(30), opened.recv())
        .await
        .context("the clipboard channel did not open")?;

    let keys_made = Arc::default();
    let moves_made = Arc::default();
    type_along(control, KEY_EVERY, KEY_BYTES, Arc::clone(&keys_made));
    type_along(pointer, MOVE_EVERY, MOVE_BYTES, Arc::clone(&moves_made));
    // The sync says hello, and the first measurements start from a settled connection.
    tokio::time::sleep(Duration::from_secs(1)).await;
    Ok(Session {
        controller,
        host,
        boards,
        keys,
        moves,
        keys_made,
        moves_made,
        progress,
        stalled,
        video,
        _syncs: syncs,
    })
}

fn percentile(sorted: &[Duration], p: f64) -> Duration {
    let last = sorted.len().saturating_sub(1);
    sorted
        .get((last as f64 * p).round() as usize)
        .copied()
        .unwrap_or_default()
}

fn ms(d: Duration) -> String {
    format!("{:.0}", d.as_secs_f64() * 1000.0)
}

impl Session {
    /// What input made between `from` and `to` waited.
    fn input(&self, from: Instant, to: Instant) -> String {
        let one = |seen: &Latencies| {
            let mut waited: Vec<Duration> = seen
                .lock()
                .unwrap()
                .iter()
                .filter(|(made, _)| (from..to).contains(made))
                .map(|(_, waited)| *waited)
                .collect();
            waited.sort();
            format!(
                "n={} p50={} p99={} max={}",
                waited.len(),
                ms(percentile(&waited, 0.5)),
                ms(percentile(&waited, 0.99)),
                ms(waited.last().copied().unwrap_or_default())
            )
        };
        format!("keys [{}] moves [{}]", one(&self.keys), one(&self.moves))
    }

    /// What the simulated video waited between `from` and `to`, and how much of it was dropped.
    fn picture(&self, from: Instant, to: Instant) -> String {
        let seen = self.video.lock().unwrap();
        let within: Vec<Option<Duration>> = seen
            .iter()
            .filter(|(sent, _)| (from..to).contains(sent))
            .map(|(_, waited)| *waited)
            .collect();
        if within.is_empty() {
            return "video none".into();
        }
        let mut waited: Vec<Duration> = within.iter().flatten().copied().collect();
        waited.sort();
        format!(
            "video wait p50={} p95={} max={} dropped={:.2}%",
            ms(percentile(&waited, 0.5)),
            ms(percentile(&waited, 0.95)),
            ms(waited.last().copied().unwrap_or_default()),
            100.0 * (within.len() - waited.len()) as f64 / within.len() as f64
        )
    }

    /// Copies a file of `bytes` on side `from` (0 the controller) and waits for it on the other.
    /// Returns when it was copied and when it arrived.
    async fn transfer(
        &self,
        from: usize,
        scratch: &Path,
        bytes: usize,
        seed: u8,
        during: impl Future<Output = ()>,
    ) -> Result<(Instant, Instant)> {
        let file = scratch.join(format!("file-{seed}"));
        let content = pattern(bytes, seed);
        std::fs::write(&file, &content)?;
        let mut written = self.boards[1 - from].written.subscribe();
        written.mark_unchanged();
        let start = Instant::now();
        self.boards[from].copy(&file);
        let arrived = async {
            written.changed().await?;
            let (at, path) = written.borrow().clone().context("nothing written")?;
            ensure!(std::fs::read(path)? == content, "it arrived changed");
            Ok::<_, anyhow::Error>(at)
        };
        let (at, ()) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(600), arrived),
            during
        );
        Ok((start, at.context("the file did not arrive")??))
    }

    /// Bytes a second over all of a transfer of `bytes`, and between a quarter and nine tenths.
    fn rates(&self, start: Instant, end: Instant, bytes: usize) -> String {
        let progress = self.progress.lock().unwrap();
        let at = |share: f64| {
            progress
                .iter()
                .find(|(when, done)| *when >= start && *done as f64 >= share * bytes as f64)
                .copied()
        };
        let steady = match (at(0.25), at(0.9)) {
            (Some((t0, d0)), Some((t1, d1))) if t1 > t0 => {
                format!("{:.2}", (d1 - d0) as f64 / (t1 - t0).as_secs_f64() / 1e6)
            }
            _ => "?".into(),
        };
        format!(
            "{:.2} MB/s ({:.1} s), steady {steady} MB/s",
            bytes as f64 / (end - start).as_secs_f64() / 1e6,
            (end - start).as_secs_f64()
        )
    }
}

async fn run(settings: Settings, scratch: &Path) -> Result<()> {
    let run = std::env::var("LINK_RUN").unwrap_or_else(|_| "idle,upload,download,stall".into());
    let session = connect(settings, scratch).await?;
    let mut seed = 0;
    let settle = || tokio::time::sleep(Duration::from_secs(2));
    for scenario in run.split(',') {
        seed += 1;
        match scenario {
            "idle" => {
                let start = Instant::now();
                tokio::time::sleep(Duration::from_secs(4)).await;
                // What was made last is still on its way.
                let end = Instant::now() - settings.rtt;
                println!("idle: {}", session.input(start, end));
                println!("idle: {}", session.picture(start, end));
            }
            "upload" | "download" => {
                let from = usize::from(scenario == "download");
                let (start, end) = session
                    .transfer(from, scratch, settings.bytes, seed, async {})
                    .await?;
                settle().await;
                println!("{scenario}: {}", session.rates(start, end, settings.bytes));
                println!("{scenario}: {}", session.input(start, end));
                println!("{scenario}: {}", session.picture(start, end));
            }
            "stall" => {
                let stalled = Arc::clone(&session.stalled);
                let times = Arc::new(Mutex::new(None));
                let noted = Arc::clone(&times);
                let (start, end) = session
                    .transfer(0, scratch, settings.bytes, seed, async move {
                        tokio::time::sleep(Duration::from_secs(3)).await;
                        let off = Instant::now();
                        stalled.store(true, Ordering::Relaxed);
                        tokio::time::sleep(Duration::from_millis(1500)).await;
                        stalled.store(false, Ordering::Relaxed);
                        *noted.lock().unwrap() = Some((off, Instant::now()));
                    })
                    .await?;
                // Long enough for anything sent during the stall to be resent.
                tokio::time::sleep(Duration::from_secs(8)).await;
                let (off, on) = times.lock().unwrap().context("never stalled")?;
                // How long after the way came back what was typed meanwhile was there.
                let late = |seen: &Latencies| {
                    seen.lock()
                        .unwrap()
                        .iter()
                        .filter(|(made, _)| (off..on).contains(made))
                        .map(|(made, waited)| (*made + *waited).saturating_duration_since(on))
                        .max()
                        .unwrap_or_default()
                };
                println!("stall: {}", session.rates(start, end, settings.bytes));
                println!(
                    "stall: keys typed during it arrived by {} ms after it, moves by {} ms",
                    ms(late(&session.keys)),
                    ms(late(&session.moves))
                );
                println!(
                    "stall: after it, {}",
                    session.input(on, on + Duration::from_secs(3))
                );
            }
            other => anyhow::bail!("no scenario {other}"),
        }
    }
    println!(
        "sent keys={} moves={}, got keys={} moves={}",
        session.keys_made.lock().unwrap(),
        session.moves_made.lock().unwrap(),
        session.keys.lock().unwrap().len(),
        session.moves.lock().unwrap().len()
    );
    session.controller.close().await?;
    session.host.close().await?;
    Ok(())
}

/// Processor time this process has used, on all its threads. `None` where there is no /proc.
fn cpu_time() -> Option<Duration> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // utime and stime, the 14th and 15th fields, in hundredths of a second. The second field is
    // the command in parentheses, which may hold spaces.
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(11);
    let ticks: u64 = fields.next()?.parse().ok()?;
    let system: u64 = fields.next()?.parse().ok()?;
    Some(Duration::from_millis((ticks + system) * 10))
}

/// One side of a session whose two ends may be different builds: each copies a file to the other
/// and checks it, while the controller types. `LINK_RUN=upload` or `download` copies only that
/// way, so that one end is only the sender.
async fn one_side(role: &str, dir: &Path, settings: Settings) -> Result<()> {
    let run = std::env::var("LINK_RUN").unwrap_or_else(|_| "upload,download".into());
    let (up, down) = (run.contains("upload"), run.contains("download"));
    let scratch = dir.join(role);
    std::fs::create_dir_all(&scratch)?;
    let pc = peer().await?;
    let board = Arc::new(Board::default());
    let mine = scratch.join("mine");
    let (seed, theirs) = if role == "host" { (2, 1) } else { (1, 2) };
    std::fs::write(&mine, pattern(settings.bytes, seed))?;
    let syncs: Arc<Mutex<Vec<Running>>> = Arc::default();
    let keys: Latencies = Arc::default();
    let pass = |name: &str, content: &str| -> Result<()> {
        std::fs::write(dir.join(format!("{name}.tmp")), content)?;
        std::fs::rename(dir.join(format!("{name}.tmp")), dir.join(name))?;
        Ok(())
    };
    let taken = async |name: &str| -> Result<String> {
        for _ in 0..6000 {
            if let Ok(found) = std::fs::read_to_string(dir.join(name)) {
                return Ok(found);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        anyhow::bail!("the other side did not write {name}")
    };
    let mut written = board.written.subscribe();
    let mut arrived = async || -> Result<()> {
        tokio::time::timeout(Duration::from_secs(600), written.changed())
            .await
            .context("nothing arrived")??;
        let (_, path) = written.borrow().clone().context("nothing written")?;
        ensure!(
            std::fs::read(path)? == pattern(settings.bytes, theirs),
            "it arrived changed"
        );
        Ok(())
    };
    if role == "host" {
        let (held, mine_board, into) = (Arc::clone(&syncs), Arc::clone(&board), Arc::clone(&keys));
        let dir = scratch.join("clip");
        pc.on_data_channel(Box::new(move |channel| {
            if channel.label() == clipboard::CHANNEL {
                let (syncs, board, dir) = (Arc::clone(&held), Arc::clone(&mine_board), dir.clone());
                let runtime = tokio::runtime::Handle::current();
                channel.clone().on_open(Box::new(move || {
                    let _guard = runtime.enter();
                    let sync = sync_over(&channel, Role::Host, board, dir, |_| {});
                    syncs.lock().unwrap().push(sync);
                    Box::pin(async {})
                }));
            } else {
                received(&channel, Arc::clone(&into));
            }
            Box::pin(async {})
        }));
        let offer = taken("offer").await?;
        pc.set_remote_description(RTCSessionDescription::offer(offer)?)
            .await?;
        let answer = pc.create_answer(None).await?;
        pass("answer", &gathered(&pc, answer).await?)?;
        taken("ready").await?;
        let before = cpu_time();
        if up {
            arrived().await?;
            pass("got", "got")?;
            println!("host: the controller's file arrived");
        }
        if down {
            board.copy(&mine);
        }
        taken("done").await?;
        if let Some((before, after)) = before.zip(cpu_time()) {
            println!("host: cpu {:.2} s", (after - before).as_secs_f64());
        }
        println!("host: {} keys arrived", keys.lock().unwrap().len());
    } else {
        let control = pc.create_data_channel("control", None).await?;
        let channel = pc
            .create_data_channel(clipboard::CHANNEL, clipboard_init())
            .await?;
        let (there_tx, mut there) = mpsc::unbounded_channel();
        syncs.lock().unwrap().push(sync_over(
            &channel,
            Role::Controller,
            Arc::clone(&board),
            scratch.join("clip"),
            move |event| {
                if event == Event::Available {
                    let _ = there_tx.send(());
                }
            },
        ));
        let offer = pc.create_offer(None).await?;
        pass("offer", &gathered(&pc, offer).await?)?;
        pc.set_remote_description(RTCSessionDescription::answer(taken("answer").await?)?)
            .await?;
        tokio::time::timeout(Duration::from_secs(30), there.recv())
            .await
            .context("the host did not say hello")?;
        type_along(control, KEY_EVERY, KEY_BYTES, Arc::default());
        pass("ready", "ready")?;
        let (start, before) = (Instant::now(), cpu_time());
        if up {
            board.copy(&mine);
        }
        if down {
            arrived().await?;
        } else {
            taken("got").await?;
        }
        println!("controller: {run} done in {:?}", start.elapsed());
        if let Some((before, after)) = before.zip(cpu_time()) {
            println!("controller: cpu {:.2} s", (after - before).as_secs_f64());
        }
        pass("done", "done")?;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    pc.close().await?;
    Ok(())
}

/// To try one build against another, run one as `LINK_PEER=host` and the other as
/// `LINK_PEER=controller`, both with the same empty `LINK_DIR`. Each prints the processor time it
/// used (on Linux); with `LINK_RUN=upload` or `download` on both, one of them only sends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement, run by hand"]
async fn clipboard_over_a_simulated_link() -> Result<()> {
    epoch();
    let settings = Settings::read();
    match std::env::var("LINK_PEER") {
        Ok(role) => {
            let dir = PathBuf::from(std::env::var("LINK_DIR").context("LINK_DIR")?);
            one_side(&role, &dir, settings).await
        }
        Err(_) => {
            let scratch =
                std::env::temp_dir().join(format!("openuu-link-{:016x}", rand::random::<u64>()));
            std::fs::create_dir_all(&scratch)?;
            println!(
                "rtt {:?}, up {:.0} Mbit/s, down {:.0} Mbit/s, buffer {:?}, loss {:.2}%, \
                 video {:.0} Mbit/s, files {:.0} MB",
                settings.rtt,
                settings.up / 125_000.0,
                settings.down / 125_000.0,
                settings.buffer,
                settings.loss * 100.0,
                settings.video / 125_000.0,
                settings.bytes as f64 / 1e6
            );
            let outcome = run(settings, &scratch).await;
            let _ = std::fs::remove_dir_all(scratch);
            outcome
        }
    }
}
