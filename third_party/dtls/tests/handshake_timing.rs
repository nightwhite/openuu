//! Handshake time and recovery on a virtual clock.
//!
//! A datagram takes ONE_WAY, half of the 29 ms direct round trip measured on the user's Macs, and the
//! clock is paused, so the numbers do not depend on the machine. `Released` is the crates.io dtls 0.13.0
//! this crate was copied from; `Changed` is this crate.

use std::any::Any;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::{mpsc, Mutex};
use tokio::time::{self, Instant};
use util::Conn;

/// tokio timers have 1 ms resolution, so the 29 ms direct round trip is modelled as 2 x 15 ms.
const ONE_WAY: Duration = Duration::from_millis(15);
const ONE_WAY_300_MS: Duration = Duration::from_millis(150);
const MS: Duration = Duration::from_millis(1);
const LATE: Duration = Duration::from_millis(150);
/// The application data that crosses once both sides are done, as long as the smallest packets of SCTP are.
const PING: [u8; 28] = [1; 28];
const PONG: [u8; 28] = [2; 28];

/// Datagrams a side may send in a handshake at 300 ms round trip. Each of its flights goes out when it is
/// first sent and again 100 ms and 300 ms later, before any answer can arrive: three datagrams. A client
/// has three flights when the server asks for a cookie, nine in all; the tenth allows for the order of
/// events at the same instant.
const DATAGRAMS_PER_SIDE_AT_300_MS: usize = 10;

fn peer_addr() -> SocketAddr {
    "127.0.0.1:4433".parse().unwrap()
}

/// What the link does to the datagrams of one run.
#[derive(Clone, Copy)]
struct Faults {
    /// Time a datagram takes to cross the link.
    one_way: Duration,
    /// 1-based index, over both directions, of the one datagram that is lost; 0 for none.
    drop_nth: usize,
    /// 1-based index of the one datagram that the network delivers twice; 0 for none.
    dup_nth: usize,
    /// 1-based index of the one datagram that arrives 150 ms late, after the sender has resent its flight; 0 for none.
    delay_nth: usize,
    /// Every datagram that one side sends after its first `keep` is lost: `(client side, keep)`.
    lose_after: Option<(bool, usize)>,
    /// The server's DTLS endpoint appears at this time: datagrams that arrive before it are dropped.
    server_gate: Option<Duration>,
}

impl Default for Faults {
    fn default() -> Self {
        Faults {
            one_way: ONE_WAY,
            drop_nth: 0,
            dup_nth: 0,
            delay_nth: 0,
            lose_after: None,
            server_gate: None,
        }
    }
}

/// The client's first flight goes out at 0 ms and the server's first flight at 15 ms; the client's second
/// datagram is lost, so the server waits in its handshake with that flight out.
fn server_waits() -> Faults {
    Faults {
        lose_after: Some((true, 1)),
        ..Faults::default()
    }
}

/// The server's first flight goes out at 15 ms and is delivered; everything the server sends after it is
/// lost, so the client waits in its handshake with its flight out.
fn client_waits() -> Faults {
    Faults {
        lose_after: Some((false, 1)),
        ..Faults::default()
    }
}

/// One datagram handed to the link.
#[derive(Clone, Copy, Debug)]
struct Sent {
    client_side: bool,
    /// Virtual time since the start of the run.
    at: Duration,
    bytes: usize,
}

struct Wire {
    faults: Faults,
    t0: Instant,
    /// Every datagram handed to the link, in order.
    log: StdMutex<Vec<Sent>>,
}

struct Link {
    to_peer: mpsc::UnboundedSender<(Instant, Vec<u8>)>,
    inbox: Mutex<mpsc::UnboundedReceiver<Vec<u8>>>,
    wire: Arc<Wire>,
    client_side: bool,
}

/// Delivers in order, each datagram `ONE_WAY` after it was sent. A datagram that arrives at the server before
/// `gate` is dropped: webrtc's mux drops packets for which no DTLS endpoint exists yet.
async fn pump(
    mut rx: mpsc::UnboundedReceiver<(Instant, Vec<u8>)>,
    tx: mpsc::UnboundedSender<Vec<u8>>,
    gate: Option<Instant>,
) {
    while let Some((arrives, data)) = rx.recv().await {
        time::sleep_until(arrives).await;
        if gate.is_none_or(|open| Instant::now() >= open) {
            let _ = tx.send(data);
        }
    }
}

/// Returns both ends of the link, and a sender into each end's inbox for forged datagrams.
fn link(
    wire: &Arc<Wire>,
    server_gate: Option<Instant>,
) -> (
    Link,
    Link,
    mpsc::UnboundedSender<Vec<u8>>,
    mpsc::UnboundedSender<Vec<u8>>,
) {
    let (c2s_tx, c2s_rx) = mpsc::unbounded_channel();
    let (s2c_tx, s2c_rx) = mpsc::unbounded_channel();
    let (to_client_tx, to_client_rx) = mpsc::unbounded_channel();
    let (to_server_tx, to_server_rx) = mpsc::unbounded_channel();
    let forge_to_client = to_client_tx.clone();
    let forge_to_server = to_server_tx.clone();
    tokio::spawn(pump(c2s_rx, to_server_tx, server_gate));
    tokio::spawn(pump(s2c_rx, to_client_tx, None));
    let client = Link {
        to_peer: c2s_tx,
        inbox: Mutex::new(to_client_rx),
        wire: wire.clone(),
        client_side: true,
    };
    let server = Link {
        to_peer: s2c_tx,
        inbox: Mutex::new(to_server_rx),
        wire: wire.clone(),
        client_side: false,
    };
    (client, server, forge_to_client, forge_to_server)
}

#[async_trait]
impl Conn for Link {
    async fn connect(&self, _addr: SocketAddr) -> util::Result<()> {
        Ok(())
    }

    async fn recv(&self, buf: &mut [u8]) -> util::Result<usize> {
        let data = self
            .inbox
            .lock()
            .await
            .recv()
            .await
            .ok_or(util::Error::ErrAlreadyClosed)?;
        let n = data.len().min(buf.len());
        buf[..n].copy_from_slice(&data[..n]);
        Ok(n)
    }

    async fn recv_from(&self, buf: &mut [u8]) -> util::Result<(usize, SocketAddr)> {
        Ok((self.recv(buf).await?, peer_addr()))
    }

    async fn send(&self, buf: &[u8]) -> util::Result<usize> {
        let faults = self.wire.faults;
        let (nth, lost) = {
            let mut log = self.wire.log.lock().unwrap();
            let nth = log.len() + 1;
            let sent_before = log.iter().filter(|s| s.client_side == self.client_side).count();
            let lost = matches!(faults.lose_after, Some((side, keep)) if side == self.client_side && sent_before >= keep);
            log.push(Sent {
                client_side: self.client_side,
                at: Instant::now().duration_since(self.wire.t0),
                bytes: buf.len(),
            });
            (nth, lost)
        };
        let late = if nth == faults.delay_nth { LATE } else { Duration::ZERO };
        if nth != faults.drop_nth && !lost {
            let _ = self
                .to_peer
                .send((Instant::now() + faults.one_way + late, buf.to_vec()));
        }
        if nth == faults.dup_nth && !lost {
            let _ = self
                .to_peer
                .send((Instant::now() + faults.one_way, buf.to_vec()));
        }
        Ok(buf.len())
    }

    async fn send_to(&self, buf: &[u8], _target: SocketAddr) -> util::Result<usize> {
        self.send(buf).await
    }

    fn local_addr(&self) -> util::Result<SocketAddr> {
        Ok("127.0.0.1:4434".parse().unwrap())
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        Some(peer_addr())
    }

    async fn close(&self) -> util::Result<()> {
        Ok(())
    }

    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }
}

/// One DTLS stack under test. The two implementations differ only in the crate they name.
trait Stack {
    type Session;

    fn start(
        conn: Arc<dyn Conn + Send + Sync>,
        is_client: bool,
    ) -> impl Future<Output = Result<Self::Session, String>>;
    fn send(session: &Self::Session, msg: &[u8]) -> impl Future<Output = Result<(), String>>;
    fn recv(session: &Self::Session) -> impl Future<Output = Result<Vec<u8>, String>>;
}

struct Released;
struct Changed;

macro_rules! stack_impl {
    ($ty:ident, $krate:ident) => {
        impl Stack for $ty {
            type Session = $krate::conn::DTLSConn;

            async fn start(
                conn: Arc<dyn Conn + Send + Sync>,
                is_client: bool,
            ) -> Result<Self::Session, String> {
                let cert = $krate::crypto::Certificate::generate_self_signed(vec![
                    "openuu.test".to_owned(),
                ])
                .map_err(|e| e.to_string())?;
                let config = $krate::config::Config {
                    certificates: vec![cert],
                    insecure_skip_verify: true,
                    client_auth: $krate::config::ClientAuthType::RequireAnyClientCert,
                    ..Default::default()
                };
                $krate::conn::DTLSConn::new(conn, config, is_client, None)
                    .await
                    .map_err(|e| e.to_string())
            }

            async fn send(session: &Self::Session, msg: &[u8]) -> Result<(), String> {
                session
                    .write(msg, Some(Duration::from_secs(5)))
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }

            async fn recv(session: &Self::Session) -> Result<Vec<u8>, String> {
                let mut buf = vec![0u8; 2048];
                let n = session
                    .read(&mut buf, Some(Duration::from_secs(5)))
                    .await
                    .map_err(|e| e.to_string())?;
                buf.truncate(n);
                Ok(buf)
            }
        }
    };
}

stack_impl!(Released, released);
stack_impl!(Changed, dtls);

/// What someone puts on the wire in the name of the peer. None of it is encrypted.
#[derive(Clone, Copy)]
enum Forged {
    /// A handshake message by its type: ClientHello (1) for the server, ServerHello (2) for the client.
    Repeat(u8),
    /// A handshake message that has not come yet, with a body of this length.
    Later(usize),
    CloseNotify,
    FatalAlert,
    Data,
}

/// Forged records, delivered to one side on the virtual clock.
#[derive(Clone, Copy)]
struct Flood {
    /// The side that receives the forgeries.
    to_client: bool,
    what: Forged,
    /// Time since the start of the run at which the first datagram is delivered.
    start: Duration,
    /// Datagrams, `every` apart.
    datagrams: usize,
    every: Duration,
    /// Forged records in each datagram.
    records: usize,
    /// Time since the start of the run at which observation ends.
    until: Duration,
}

/// A record of epoch 0. A handshake message is a header without a body, and its message sequence is 0, so a receiver
/// that has taken that message reads it as a repeat. The record sequence number is the caller's to keep fresh.
fn forged_record(what: Forged, record_seq: u64) -> Vec<u8> {
    let (content_type, body) = match what {
        Forged::Repeat(msg_type) => (22, vec![msg_type, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
        Forged::Later(len) => {
            let length = &(len as u32).to_be_bytes()[1..];
            let header = [&[11][..], length, &[3, 232], &[0, 0, 0], length].concat();
            (22, [header, vec![7; len]].concat())
        }
        Forged::CloseNotify => (21, vec![1, 0]),
        Forged::FatalAlert => (21, vec![2, 40]),
        Forged::Data => (23, vec![7; 4]),
    };
    let mut record: Vec<u8> = vec![content_type, 0xfe, 0xfd, 0, 0];
    record.extend_from_slice(&record_seq.to_be_bytes()[2..]);
    record.extend_from_slice(&(body.len() as u16).to_be_bytes());
    record.extend(body);
    record
}

async fn inject(inbox: &mpsc::UnboundedSender<Vec<u8>>, t0: Instant, flood: Flood) {
    time::sleep_until(t0 + flood.start).await;
    let mut record_seq: u64 = 1000;
    for _ in 0..flood.datagrams {
        let mut datagram = vec![];
        for _ in 0..flood.records {
            datagram.extend(forged_record(flood.what, record_seq));
            record_seq += 1;
        }
        let _ = inbox.send(datagram);
        time::sleep(flood.every).await;
    }
    time::sleep_until(t0 + flood.until).await;
}

#[derive(Debug)]
struct Outcome {
    /// Virtual time from the start until the client's handshake returned.
    client: Option<Duration>,
    /// Virtual time from the start until the server's handshake returned.
    server: Option<Duration>,
    /// Both handshakes returned within the 30 s limit and application data crossed both ways.
    completed: bool,
    /// Every datagram handed to the link before the application data, in order.
    datagrams: Vec<Sent>,
    /// Datagrams sent in the 10 s after both sides were done and the application data had crossed.
    idle_datagrams: usize,
}

impl Outcome {
    fn handshake_time(&self) -> Option<Duration> {
        Some(self.client?.max(self.server?))
    }

    fn bytes(&self) -> usize {
        self.datagrams.iter().map(|s| s.bytes).sum()
    }

    /// Datagrams one side (the client when `client_side`) sent in `from..to`.
    fn sent_between(&self, client_side: bool, from: Duration, to: Duration) -> usize {
        self.datagrams
            .iter()
            .filter(|s| s.client_side == client_side && from <= s.at && s.at < to)
            .count()
    }

    /// Datagrams one side (the client when `client_side`) sent before the application data.
    fn sent_by(&self, client_side: bool) -> usize {
        self.datagrams
            .iter()
            .filter(|s| s.client_side == client_side)
            .count()
    }
}

/// Runs both sides over a link with `faults`, and delivers `flood` if given. The run waits for both
/// handshakes, or the 30 s limit, and for the flood's window to end; then application data is exchanged.
async fn run<C: Stack, S: Stack>(faults: Faults, flood: Option<Flood>) -> Outcome {
    let wire = Arc::new(Wire {
        faults,
        t0: Instant::now(),
        log: StdMutex::new(vec![]),
    });
    let t0 = wire.t0;
    let (client_link, server_link, forge_to_client, forge_to_server) =
        link(&wire, faults.server_gate.map(|gate| t0 + gate));
    // The sessions live in these slots, not in the joined futures: when the limit below cuts the
    // wait short, a session still has to answer the peer's retransmissions, as it would in an app.
    let mut client_slot = None;
    let mut server_slot = None;
    let client = async {
        client_slot = Some((
            C::start(Arc::new(client_link), true).await,
            Instant::now().duration_since(t0),
        ));
    };
    let server = async {
        server_slot = Some((
            S::start(Arc::new(server_link), false).await,
            Instant::now().duration_since(t0),
        ));
    };
    let forge = async {
        if let Some(flood) = flood {
            let inbox = if flood.to_client {
                &forge_to_client
            } else {
                &forge_to_server
            };
            inject(inbox, t0, flood).await;
        }
    };
    let _ = time::timeout(Duration::from_secs(30), async {
        tokio::join!(client, server, forge)
    })
    .await;
    // The peers' repeats and our answers to them can come after the handshakes have returned: let them end.
    time::sleep(Duration::from_secs(2)).await;
    let datagrams = wire.log.lock().unwrap().clone();
    let (Some((Ok(client_session), client_at)), Some((Ok(server_session), server_at))) =
        (client_slot, server_slot)
    else {
        return Outcome {
            client: None,
            server: None,
            completed: false,
            datagrams,
            idle_datagrams: 0,
        };
    };
    let data = async {
        C::send(&client_session, &PING).await?;
        if S::recv(&server_session).await? != PING {
            return Err("server read the wrong bytes".to_owned());
        }
        S::send(&server_session, &PONG).await?;
        if C::recv(&client_session).await? != PONG {
            return Err("client read the wrong bytes".to_owned());
        }
        Ok(())
    };
    let completed = data.await.is_ok();
    // Both sides are done: with nothing sent by the application, the link must go quiet.
    time::sleep(Duration::from_secs(2)).await;
    let settled = wire.log.lock().unwrap().len();
    time::sleep(Duration::from_secs(10)).await;
    let idle_datagrams = wire.log.lock().unwrap().len() - settled;
    Outcome {
        client: Some(client_at),
        server: Some(server_at),
        completed,
        datagrams,
        idle_datagrams,
    }
}

async fn handshake<C: Stack, S: Stack>(drop_nth: usize, server_gate: Option<Duration>) -> Outcome {
    handshake_faulty::<C, S>(drop_nth, 0, 0, server_gate).await
}

async fn handshake_faulty<C: Stack, S: Stack>(
    drop_nth: usize,
    dup_nth: usize,
    delay_nth: usize,
    server_gate: Option<Duration>,
) -> Outcome {
    let faults = Faults {
        drop_nth,
        dup_nth,
        delay_nth,
        server_gate,
        ..Faults::default()
    };
    run::<C, S>(faults, None).await
}

fn ms(d: Option<Duration>) -> String {
    match d {
        Some(d) => format!("{:.1}", d.as_secs_f64() * 1000.0),
        None => "stall".to_owned(),
    }
}

#[tokio::test(start_paused = true)]
async fn no_loss_handshake_takes_two_round_trips() {
    let out = handshake::<Changed, Changed>(0, None).await;
    assert!(out.completed, "{out:?}");
    // Client: ClientHello, ServerHello flight, client flight, server Finished: four datagrams.
    // Server: returns after the client's flight: three datagrams.
    assert!(out.client.unwrap() <= 4 * ONE_WAY + MS, "client {:?}", out.client);
    assert!(out.server.unwrap() <= 3 * ONE_WAY + MS, "server {:?}", out.server);
}

#[tokio::test(start_paused = true)]
async fn handshake_recovers_from_each_lost_datagram_within_one_retransmit() {
    let base = handshake::<Changed, Changed>(0, None).await;
    let count = base.datagrams.len();
    // The first retransmission comes 100 ms after the lost flight; the resend then needs one
    // one-way trip, and the rest of the handshake is what it was without the loss.
    let bound = Duration::from_millis(100) + 2 * ONE_WAY + MS;
    for nth in 1..=count {
        let out = handshake::<Changed, Changed>(nth, None).await;
        assert!(out.completed, "datagram {nth} lost: {out:?}");
        let extra = out.handshake_time().unwrap() - base.handshake_time().unwrap();
        assert!(extra <= bound, "datagram {nth} lost: {extra:?} > {bound:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn first_client_hello_dropped_before_server_endpoint_costs_one_short_retransmit() {
    // The server's DTLS endpoint appears 50 ms in, so the ClientHello that arrives at 14.5 ms is dropped.
    let out = handshake::<Changed, Changed>(0, Some(Duration::from_millis(50))).await;
    assert!(out.completed, "{out:?}");
    assert!(out.client.unwrap() <= Duration::from_millis(160), "{out:?}");
}

#[tokio::test(start_paused = true)]
async fn released_and_changed_interoperate_in_both_roles() {
    for out in [
        handshake::<Released, Changed>(0, None).await,
        handshake::<Changed, Released>(0, None).await,
        handshake::<Released, Released>(0, None).await,
    ] {
        assert!(out.completed, "{out:?}");
    }
}

/// Prints the table behind the numbers in OPENUU.md:
/// `cargo test --test handshake_timing -- --ignored --nocapture print_loss_table`.
#[tokio::test(start_paused = true)]
#[ignore]
async fn print_loss_table() {
    let base_r = handshake::<Released, Released>(0, None).await;
    let base_c = handshake::<Changed, Changed>(0, None).await;
    println!(
        "no loss: released client {} ms, server {} ms, {} datagrams, {} bytes; changed client {} ms, server {} ms, {} datagrams, {} bytes",
        ms(base_r.client), ms(base_r.server), base_r.datagrams.len(), base_r.bytes(),
        ms(base_c.client), ms(base_c.server), base_c.datagrams.len(), base_c.bytes(),
    );
    println!("lost datagram   released: dir bytes  client / server ms   changed: dir bytes  client / server ms");
    for nth in 1..=base_r.datagrams.len().max(base_c.datagrams.len()) {
        let r = handshake::<Released, Released>(nth, None).await;
        let c = handshake::<Changed, Changed>(nth, None).await;
        let row = |out: &Outcome| {
            let (dir, bytes) = out
                .datagrams
                .get(nth - 1)
                .map(|s| (s.client_side, s.bytes))
                .unwrap_or((false, 0));
            format!(
                "{} {bytes:>4}  {:>8} / {:<8}",
                if dir { "C>S" } else { "S>C" },
                ms(out.client),
                ms(out.server),
            )
        };
        println!("{nth:>13}   {}        {}", row(&r), row(&c));
    }
}

/// Prints the table behind the 300 ms numbers in OPENUU.md:
/// `cargo test --test handshake_timing -- --ignored --nocapture print_300_ms_table`.
#[tokio::test(start_paused = true)]
#[ignore]
async fn print_300_ms_table() {
    for (name, out) in [
        ("changed / changed", run::<Changed, Changed>(rtt_300(), None).await),
        ("changed client / released server", run::<Changed, Released>(rtt_300(), None).await),
        ("released client / changed server", run::<Released, Changed>(rtt_300(), None).await),
        ("released / released", run::<Released, Released>(rtt_300(), None).await),
    ] {
        println!(
            "{name}: client {} ms, server {} ms, client sends {}, server sends {}, {} bytes",
            ms(out.client),
            ms(out.server),
            out.sent_by(true),
            out.sent_by(false),
            out.bytes(),
        );
    }
}

/// Prints what one lost datagram costs at 300 ms round trip, for the pairings with our stack. Each datagram of
/// the no-loss handshake is lost in turn, and the handshake time without loss is taken away from the time with it:
/// `cargo test --test handshake_timing -- --ignored --nocapture print_300_ms_loss_costs`.
#[tokio::test(start_paused = true)]
#[ignore]
async fn print_300_ms_loss_costs() {
    loss_costs::<Changed, Changed>("changed / changed").await;
    loss_costs::<Changed, Released>("changed client / released server").await;
    loss_costs::<Released, Changed>("released client / changed server").await;
}

async fn loss_costs<C: Stack, S: Stack>(name: &str) {
    let base = run::<C, S>(rtt_300(), None).await;
    let base_time = base.handshake_time().expect("the handshake completes without loss");
    println!("{name}: no loss {} ms, {} datagrams", ms(Some(base_time)), base.datagrams.len());
    let mut worst = (0, Duration::ZERO);
    for (index, sent) in base.datagrams.iter().enumerate() {
        let nth = index + 1;
        let out = run::<C, S>(Faults { drop_nth: nth, ..rtt_300() }, None).await;
        let dir = if sent.client_side { "C>S" } else { "S>C" };
        match out.handshake_time() {
            Some(time) => {
                let extra = time.saturating_sub(base_time);
                println!("lost {nth:>3} {dir} {:>5} B: {} ms, extra {} ms", sent.bytes, ms(Some(time)), ms(Some(extra)));
                if extra > worst.1 {
                    worst = (nth, extra);
                }
            }
            None => println!("lost {nth:>3} {dir} {:>5} B: no handshake", sent.bytes),
        }
    }
    println!("{name}: worst lost datagram {} adds {} ms", worst.0, ms(Some(worst.1)));
}

#[tokio::test(start_paused = true)]
async fn a_duplicated_datagram_does_not_keep_finished_peers_talking() {
    let base = handshake::<Changed, Changed>(0, None).await;
    for nth in 1..=base.datagrams.len() {
        let out = handshake_faulty::<Changed, Changed>(0, nth, 0, None).await;
        assert!(out.completed, "datagram {nth} duplicated: {out:?}");
        assert_eq!(out.idle_datagrams, 0, "datagram {nth} duplicated: {out:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_late_flight_does_not_keep_finished_peers_talking() {
    let base = handshake::<Changed, Changed>(0, None).await;
    for nth in 1..=base.datagrams.len() {
        let out = handshake_faulty::<Changed, Changed>(0, 0, nth, None).await;
        assert!(out.completed, "datagram {nth} late: {out:?}");
        assert_eq!(out.idle_datagrams, 0, "datagram {nth} late: {out:?}");
    }
}

/// One datagram carrying five repeats is one repeat: one flight, however many records repeat.
/// Here the last flight went out at 45 ms, so the 50 ms gap does not apply at 1000 ms.
#[tokio::test(start_paused = true)]
async fn repeats_in_one_datagram_draw_one_flight_after_the_handshake() {
    let flood = Flood {
        to_client: false,
        what: Forged::Repeat(1),
        start: Duration::from_millis(1000),
        datagrams: 1,
        every: MS,
        records: 5,
        until: Duration::from_millis(1100),
    };
    let out = run::<Changed, Changed>(Faults::default(), Some(flood)).await;
    assert!(out.completed, "{out:?}");
    let flights = out.sent_between(false, Duration::from_millis(1000), Duration::from_millis(1100));
    assert_eq!(flights, 1, "for one datagram of 5 repeats: {out:?}");
}

#[tokio::test(start_paused = true)]
async fn repeats_in_one_datagram_draw_one_flight_during_the_handshake() {
    // The server's first flight goes out at 15 ms; this datagram comes 51 ms later, outside the 50 ms gap.
    let flood = Flood {
        to_client: false,
        what: Forged::Repeat(1),
        start: Duration::from_millis(66),
        datagrams: 1,
        every: MS,
        records: 5,
        until: Duration::from_millis(100),
    };
    let out = run::<Changed, Changed>(server_waits(), Some(flood)).await;
    let flights = out.sent_between(false, Duration::from_millis(66), Duration::from_millis(100));
    assert_eq!(flights, 1, "for one datagram of 5 repeats: {out:?}");
}

/// A repeat that arrives within half a retransmit interval (50 ms) of our last flight is not answered.
#[tokio::test(start_paused = true)]
async fn repeat_within_half_a_retransmit_interval_draws_no_flight_during_the_handshake() {
    // The server's first flight goes out at 15 ms. Repeats come 10 ms and 51 ms after it.
    let flood = Flood {
        to_client: false,
        what: Forged::Repeat(1),
        start: Duration::from_millis(25),
        datagrams: 2,
        every: Duration::from_millis(41),
        records: 1,
        until: Duration::from_millis(100),
    };
    let out = run::<Changed, Changed>(server_waits(), Some(flood)).await;
    assert_eq!(out.sent_between(false, Duration::ZERO, Duration::from_millis(16)), 1, "{out:?}");
    assert_eq!(out.sent_between(false, Duration::from_millis(16), Duration::from_millis(66)), 0, "{out:?}");
    assert_eq!(out.sent_between(false, Duration::from_millis(66), Duration::from_millis(100)), 1, "{out:?}");
}

#[tokio::test(start_paused = true)]
async fn repeat_within_half_a_retransmit_interval_draws_no_flight_after_the_handshake() {
    // The server's last flight goes out at 45 ms, when it finishes. Repeats come 49 ms and 51 ms later.
    let flood = Flood {
        to_client: false,
        what: Forged::Repeat(1),
        start: Duration::from_millis(94),
        datagrams: 2,
        every: Duration::from_millis(2),
        records: 1,
        until: Duration::from_millis(200),
    };
    let out = run::<Changed, Changed>(Faults::default(), Some(flood)).await;
    assert!(out.completed, "{out:?}");
    assert_eq!(out.sent_between(false, Duration::from_millis(45), Duration::from_millis(46)), 1, "{out:?}");
    assert_eq!(out.sent_between(false, Duration::from_millis(46), Duration::from_millis(96)), 0, "{out:?}");
    assert_eq!(out.sent_between(false, Duration::from_millis(96), Duration::from_millis(200)), 1, "{out:?}");
}

/// Once a side has said that it encrypts from now on, nothing that is not encrypted is its own, but for repeats of its
/// handshake. Anyone who can put a datagram on the wire could end the session otherwise.
#[tokio::test(start_paused = true)]
async fn nothing_unencrypted_ends_a_session_that_is_up() {
    for to_client in [false, true] {
        for what in [Forged::CloseNotify, Forged::FatalAlert, Forged::Data] {
            let flood = Flood {
                to_client,
                what,
                start: Duration::from_millis(1000),
                datagrams: 1,
                every: MS,
                records: 1,
                until: Duration::from_millis(1100),
            };
            let out = run::<Changed, Changed>(Faults::default(), Some(flood)).await;
            assert!(out.completed, "to the client: {to_client}, {out:?}");
        }
    }
}

/// The server speaks right behind its last flight. When that flight is lost, what it said is there before the client can
/// read it, and counts as soon as the client can.
#[tokio::test(start_paused = true)]
async fn data_that_came_before_a_lost_last_flight_is_read_with_its_repeat() {
    let wire = Arc::new(Wire {
        // The client's two flights and the server's first come before it.
        faults: Faults { drop_nth: 4, ..Faults::default() },
        t0: Instant::now(),
        log: StdMutex::new(vec![]),
    });
    let (client_link, server_link, _to_client, _to_server) = link(&wire, None);
    let server = async {
        let session = Changed::start(Arc::new(server_link), false).await.unwrap();
        Changed::send(&session, &PONG).await.unwrap();
        session
    };
    let client = async {
        let session = Changed::start(Arc::new(client_link), true).await.unwrap();
        let up = Instant::now();
        (Changed::recv(&session).await, up.elapsed())
    };
    let (_server, (read, waited)) = tokio::join!(server, client);
    assert_eq!(read.as_deref(), Ok(&PONG[..]), "{waited:?} after the handshake");
    assert!(waited <= MS, "read {waited:?} after the handshake");
}

/// A session that is up has all of its handshake. What says it is one more message of it is kept nowhere: it would take
/// the room that everything else has to pass, and the session would hear nothing any more.
#[tokio::test(start_paused = true)]
async fn forged_handshake_messages_do_not_deafen_a_session_that_is_up() {
    for to_client in [false, true] {
        let flood = Flood {
            to_client,
            // 249 of them leave less than 40 bytes of the 2,000,000 that messages are kept in.
            what: Forged::Later(8032),
            start: Duration::from_millis(1000),
            datagrams: 260,
            every: MS,
            records: 1,
            until: Duration::from_millis(1300),
        };
        let out = run::<Changed, Changed>(Faults::default(), Some(flood)).await;
        assert!(out.completed, "to the client: {to_client}, {:?}", out.server);
    }
}

/// Flights the victim sent in the flood's window, less those it sends in the same window with no flood:
/// its own retransmissions, which the flood does not change.
async fn flights_drawn(faults: Faults, flood: Flood) -> usize {
    let with = run::<Changed, Changed>(faults, Some(flood)).await;
    let without = run::<Changed, Changed>(faults, None).await;
    let sent = |out: &Outcome| out.sent_between(flood.to_client, flood.start, flood.until);
    sent(&with).saturating_sub(sent(&without))
}

/// A datagram every 10 ms for a second, five forged repeats in each: 100 datagrams.
fn one_second_flood(to_client: bool, msg_type: u8, start: u64) -> Flood {
    Flood {
        to_client,
        what: Forged::Repeat(msg_type),
        start: Duration::from_millis(start),
        datagrams: 100,
        every: Duration::from_millis(10),
        records: 5,
        until: Duration::from_millis(start + 1000),
    }
}

#[tokio::test(start_paused = true)]
async fn forged_flood_during_the_handshake_draws_at_most_twenty_flights() {
    let drawn = flights_drawn(server_waits(), one_second_flood(false, 1, 200)).await;
    assert!((1..=20).contains(&drawn), "server drew {drawn} flights");
    let drawn = flights_drawn(client_waits(), one_second_flood(true, 2, 200)).await;
    assert!((1..=20).contains(&drawn), "client drew {drawn} flights");
}

#[tokio::test(start_paused = true)]
async fn forged_flood_after_the_handshake_draws_at_most_twenty_flights() {
    let drawn = flights_drawn(Faults::default(), one_second_flood(false, 1, 1000)).await;
    assert!((1..=20).contains(&drawn), "server drew {drawn} flights");
    // The client keeps no flight once its handshake is done, so there is nothing to draw.
    let drawn = flights_drawn(Faults::default(), one_second_flood(true, 2, 1000)).await;
    assert_eq!(drawn, 0, "client drew {drawn} flights");
}

fn rtt_300() -> Faults {
    Faults {
        one_way: ONE_WAY_300_MS,
        ..Faults::default()
    }
}

/// At 300 ms round trip the first retransmit (100 ms) fires before any answer can arrive. The handshake
/// must still take the round trips, and each side must send a few datagrams, not one per repeated record.
#[tokio::test(start_paused = true)]
async fn handshake_at_300_ms_round_trip_sends_few_datagrams() {
    let out = run::<Changed, Changed>(rtt_300(), None).await;
    assert!(out.completed, "{out:?}");
    // The client is done after four one-way trips, the server after three.
    assert!(out.client.unwrap() <= 4 * ONE_WAY_300_MS + MS, "{out:?}");
    assert!(out.server.unwrap() <= 3 * ONE_WAY_300_MS + MS, "{out:?}");
    let (client, server) = (out.sent_by(true), out.sent_by(false));
    assert!(client <= DATAGRAMS_PER_SIDE_AT_300_MS, "client sent {client} datagrams: {out:?}");
    assert!(server <= DATAGRAMS_PER_SIDE_AT_300_MS, "server sent {server} datagrams: {out:?}");

    // Ours as the client against the released server, and ours as the server against the released client.
    let out = run::<Changed, Released>(rtt_300(), None).await;
    assert!(out.completed, "{out:?}");
    let client = out.sent_by(true);
    assert!(client <= DATAGRAMS_PER_SIDE_AT_300_MS, "client sent {client} datagrams: {out:?}");
    let out = run::<Released, Changed>(rtt_300(), None).await;
    assert!(out.completed, "{out:?}");
    let server = out.sent_by(false);
    assert!(server <= DATAGRAMS_PER_SIDE_AT_300_MS, "server sent {server} datagrams: {out:?}");
}
