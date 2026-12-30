//! Handshake time and recovery on a virtual clock.
//!
//! A datagram takes ONE_WAY, half of the 29 ms direct round trip measured on the user's Macs, and the
//! clock is paused, so the numbers do not depend on the machine. `Released` is the crates.io dtls 0.13.0
//! this crate was copied from; `Changed` is this crate.

use std::any::Any;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::{mpsc, Mutex};
use tokio::time::{self, Instant};
use util::Conn;

/// tokio timers have 1 ms resolution, so the 29 ms direct round trip is modelled as 2 x 15 ms.
const ONE_WAY: Duration = Duration::from_millis(15);
const MS: Duration = Duration::from_millis(1);
const LATE: Duration = Duration::from_millis(150);

fn peer_addr() -> SocketAddr {
    "127.0.0.1:4433".parse().unwrap()
}

#[derive(Default)]
struct Wire {
    sent: AtomicUsize,
    /// 1-based index, over both directions, of the one datagram that is lost; 0 for none.
    drop_nth: usize,
    /// 1-based index of the one datagram that the network delivers twice; 0 for none.
    dup_nth: usize,
    /// 1-based index of the one datagram that arrives 150 ms late, after the sender has resent its flight; 0 for none.
    delay_nth: usize,
    /// (client to server, bytes) for every datagram handed to the link, in order.
    log: StdMutex<Vec<(bool, usize)>>,
}

struct Link {
    to_peer: mpsc::UnboundedSender<(Instant, Vec<u8>)>,
    inbox: Mutex<mpsc::UnboundedReceiver<Vec<u8>>>,
    wire: Arc<Wire>,
    client_side: bool,
}

/// Delivers in order, each datagram `ONE_WAY` after it was sent. A datagram that arrives at the
/// server before `gate` is dropped: webrtc's mux drops packets for which no DTLS endpoint exists yet.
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

fn link(wire: &Arc<Wire>, server_gate: Option<Instant>) -> (Link, Link) {
    let (c2s_tx, c2s_rx) = mpsc::unbounded_channel();
    let (s2c_tx, s2c_rx) = mpsc::unbounded_channel();
    let (to_client_tx, to_client_rx) = mpsc::unbounded_channel();
    let (to_server_tx, to_server_rx) = mpsc::unbounded_channel();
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
    (client, server)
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
        let nth = self.wire.sent.fetch_add(1, Ordering::SeqCst) + 1;
        self.wire
            .log
            .lock()
            .unwrap()
            .push((self.client_side, buf.len()));
        let late = if nth == self.wire.delay_nth { LATE } else { Duration::ZERO };
        if nth != self.wire.drop_nth {
            let _ = self.to_peer.send((Instant::now() + ONE_WAY + late, buf.to_vec()));
        }
        if nth == self.wire.dup_nth {
            let _ = self.to_peer.send((Instant::now() + ONE_WAY, buf.to_vec()));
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

#[derive(Debug)]
struct Outcome {
    /// Virtual time from the start until the client's handshake returned.
    client: Option<Duration>,
    /// Virtual time from the start until the server's handshake returned.
    server: Option<Duration>,
    /// Both handshakes returned within the 30 s limit and application data crossed both ways.
    completed: bool,
    datagrams: Vec<(bool, usize)>,
    /// Datagrams sent in the 10 s after both sides were done and the application data had crossed.
    idle_datagrams: usize,
}

impl Outcome {
    fn handshake_time(&self) -> Option<Duration> {
        Some(self.client?.max(self.server?))
    }

    fn bytes(&self) -> usize {
        self.datagrams.iter().map(|(_, n)| n).sum()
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
    let wire = Arc::new(Wire {
        drop_nth,
        dup_nth,
        delay_nth,
        ..Default::default()
    });
    let t0 = Instant::now();
    let (client_link, server_link) = link(&wire, server_gate.map(|gate| t0 + gate));
    // The sessions live in these slots, not in the joined futures: when the limit below cuts the
    // wait short, a session still has to answer the peer's retransmissions, as it would in an app.
    let mut client_slot = None;
    let mut server_slot = None;
    let client = async {
        client_slot = Some((C::start(Arc::new(client_link), true).await, Instant::now().duration_since(t0)));
    };
    let server = async {
        server_slot = Some((S::start(Arc::new(server_link), false).await, Instant::now().duration_since(t0)));
    };
    let _ = time::timeout(Duration::from_secs(30), async { tokio::join!(client, server) }).await;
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
        C::send(&client_session, b"ping").await?;
        if S::recv(&server_session).await? != b"ping" {
            return Err("server read the wrong bytes".to_owned());
        }
        S::send(&server_session, b"pong").await?;
        if C::recv(&client_session).await? != b"pong" {
            return Err("client read the wrong bytes".to_owned());
        }
        Ok(())
    };
    let completed = data.await.is_ok();
    // Both sides are done: with nothing sent by the application, the link must go quiet.
    time::sleep(Duration::from_secs(2)).await;
    let settled = wire.sent.load(Ordering::SeqCst);
    time::sleep(Duration::from_secs(10)).await;
    Outcome {
        client: Some(client_at),
        server: Some(server_at),
        completed,
        datagrams,
        idle_datagrams: wire.sent.load(Ordering::SeqCst) - settled,
    }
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
            let (dir, bytes) = out.datagrams.get(nth - 1).copied().unwrap_or((false, 0));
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
