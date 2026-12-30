//! What OpenUU changed in this crate (OPENUU.md): an outage neither ends the association nor
//! leaves data waiting on a backed-off timer once the link is back.

use std::io;
use std::net::SocketAddr;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio::time::{sleep, sleep_until, timeout, Instant};
use util::conn::conn_pipe::pipe;

use super::*;

/// What `Link::send` does with a packet.
const UP: u8 = 0;
/// The network is down and the socket says so.
const FAILING: u8 = 1;
/// The network eats it.
const SILENT: u8 = 2;
/// The DTLS connection has been closed.
const DTLS_CLOSED: u8 = 3;
/// The ICE agent under DTLS has been closed.
const ICE_CLOSED: u8 = 4;
/// The network loses the next packet, and only that one.
const DROP_ONE: u8 = 5;

struct Link {
    conn: Arc<dyn Conn + Send + Sync>,
    state: Arc<AtomicU8>,
    /// Set when packets take a while to arrive, which they do in order.
    late: Option<mpsc::UnboundedSender<(Instant, Vec<u8>)>>,
    /// FORWARD-TSN chunks sent.
    skips: Arc<AtomicUsize>,
}

/// How many FORWARD-TSN chunks `packet` carries.
fn forward_tsns(packet: &[u8]) -> usize {
    let (mut at, mut count) = (12, 0);
    while let Some(&[kind, _, high, low]) = packet.get(at..at + 4) {
        count += usize::from(kind == 192);
        at += usize::from(u16::from_be_bytes([high, low]))
            .next_multiple_of(4)
            .max(4);
    }
    count
}

#[async_trait]
impl Conn for Link {
    async fn connect(&self, addr: SocketAddr) -> std::result::Result<(), util::Error> {
        self.conn.connect(addr).await
    }

    async fn recv(&self, buf: &mut [u8]) -> std::result::Result<usize, util::Error> {
        self.conn.recv(buf).await
    }

    async fn recv_from(
        &self,
        buf: &mut [u8],
    ) -> std::result::Result<(usize, SocketAddr), util::Error> {
        self.conn.recv_from(buf).await
    }

    async fn send(&self, buf: &[u8]) -> std::result::Result<usize, util::Error> {
        self.skips.fetch_add(forward_tsns(buf), Ordering::SeqCst);
        let lost = self
            .state
            .compare_exchange(DROP_ONE, UP, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();
        if lost {
            return Ok(buf.len());
        }
        match self.state.load(Ordering::SeqCst) {
            UP => match &self.late {
                Some(late) => {
                    let delay = Instant::now() + ONE_WAY;
                    let _ = late.send((delay, buf.to_vec()));
                    Ok(buf.len())
                }
                None => self.conn.send(buf).await,
            },
            SILENT => Ok(buf.len()),
            FAILING => Err(io::Error::from(io::ErrorKind::NetworkUnreachable).into()),
            // Both wrapped as DTLSConn::send wraps them.
            DTLS_CLOSED => Err(util::Error::from_std(dtls::Error::ErrConnClosed)),
            _ => Err(util::Error::from_std(dtls::Error::Util(
                io::Error::other("Conn is closed").into(),
            ))),
        }
    }

    async fn send_to(
        &self,
        buf: &[u8],
        target: SocketAddr,
    ) -> std::result::Result<usize, util::Error> {
        self.conn.send_to(buf, target).await
    }

    fn local_addr(&self) -> std::result::Result<SocketAddr, util::Error> {
        self.conn.local_addr()
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        self.conn.remote_addr()
    }

    async fn close(&self) -> std::result::Result<(), util::Error> {
        self.conn.close().await
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

struct Ends {
    client: Association,
    _server: Association,
    /// The client's reliable ordered stream and the server's side of it.
    up: Arc<Stream>,
    down: Arc<Stream>,
    link: Arc<AtomicU8>,
    skips: Arc<AtomicUsize>,
}

/// How long a packet takes when the link is a long one.
const ONE_WAY: Duration = Duration::from_millis(50);

async fn establish() -> Ends {
    establish_over(false).await
}

async fn establish_over(long: bool) -> Ends {
    let (a, b) = pipe();
    let link = Arc::new(AtomicU8::new(UP));
    let skips = Arc::new(AtomicUsize::new(0));
    let late = |conn: &Arc<dyn Conn + Send + Sync>| {
        long.then(|| {
            let (queue, mut queued) = mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
            let conn = Arc::clone(conn);
            tokio::spawn(async move {
                while let Some((at, packet)) = queued.recv().await {
                    sleep_until(at).await;
                    let _ = conn.send(&packet).await;
                }
            });
            queue
        })
    };
    let config = |conn: Arc<dyn Conn + Send + Sync>| Config {
        net_conn: Arc::new(Link {
            late: late(&conn),
            conn,
            state: Arc::clone(&link),
            skips: Arc::clone(&skips),
        }),
        max_receive_buffer_size: 0,
        max_message_size: 0,
        name: String::new(),
        remote_port: 5000,
        local_port: 5000,
    };
    let (client, server) = tokio::join!(
        Association::client(config(Arc::new(a))),
        Association::server(config(Arc::new(b))),
    );
    let (client, server) = (client.unwrap(), server.unwrap());
    let up = client
        .open_stream(1, PayloadProtocolIdentifier::Binary)
        .await
        .unwrap();
    write(&up, b"hello").await;
    let down = server.accept_stream().await.unwrap();
    assert_eq!(read(&down).await, b"hello");
    // Let the acknowledgement set the retransmission timeout from a measured round trip.
    sleep(Duration::from_millis(500)).await;
    Ends {
        client,
        _server: server,
        up,
        down,
        link,
        skips,
    }
}

async fn write(stream: &Stream, message: &[u8]) {
    stream
        .write_sctp(
            &Bytes::copy_from_slice(message),
            PayloadProtocolIdentifier::Binary,
        )
        .await
        .unwrap();
}

async fn read(stream: &Stream) -> Vec<u8> {
    let mut buf = [0; 128];
    let (n, _) = stream.read_sctp(&mut buf).await.unwrap();
    buf[..n].to_vec()
}

#[tokio::test]
async fn failing_sends_lose_packets_and_not_the_association() {
    let ends = establish().await;

    ends.link.store(FAILING, Ordering::SeqCst);
    write(&ends.up, b"during").await;
    sleep(Duration::from_millis(1500)).await;
    ends.link.store(UP, Ordering::SeqCst);

    let delivered = timeout(Duration::from_secs(5), read(&ends.down)).await;
    assert_eq!(delivered.expect("sent again"), b"during");
    write(&ends.up, b"after").await;
    let delivered = timeout(Duration::from_secs(5), read(&ends.down)).await;
    assert_eq!(delivered.expect("still open"), b"after");
    assert_eq!(ends.client.get_state(), AssociationState::Established);
}

#[tokio::test]
async fn data_flows_again_within_three_seconds_of_a_long_blackout() {
    let ends = establish().await;
    let moves = pointer_stream(&ends).await;

    ends.link.store(SILENT, Ordering::SeqCst);
    // More than the one packet the window shrinks to, so what follows has to wait for the peer
    // to acknowledge. Nothing reliable is in flight, as when only the pointer was moving.
    for _ in 0..40 {
        write(&moves, &[0; 60]).await;
    }
    // Doubling from 1 s the timer would fire at 1, 3, 7 and 15 s.
    sleep(Duration::from_secs(8)).await;
    ends.link.store(UP, Ordering::SeqCst);
    write(&ends.up, b"after").await;

    let delivered = timeout(Duration::from_millis(3500), read(&ends.down)).await;
    assert_eq!(delivered.expect("within about 3 s"), b"after");
}

#[tokio::test]
async fn every_lone_message_is_acknowledged_without_being_sent_again() {
    let ends = establish().await;
    for message in [b"one", b"two"] {
        write(&ends.up, message).await;
        assert_eq!(read(&ends.down).await, message);
        // Past the 200 ms an acknowledgement may be delayed, short of the 1 s retransmission.
        sleep(Duration::from_millis(500)).await;
        let unacknowledged = ends.client.inflight_queue_length.load(Ordering::SeqCst);
        assert_eq!(unacknowledged, 0, "{message:?}");
    }
}

/// As the pointer does: unordered and never sent again.
async fn pointer_stream(ends: &Ends) -> Arc<Stream> {
    let moves = ends
        .client
        .open_stream(2, PayloadProtocolIdentifier::Binary)
        .await
        .unwrap();
    moves.set_reliability_params(true, ReliabilityType::Rexmit, 0);
    moves
}

#[tokio::test]
async fn unreliable_messages_that_arrive_are_not_skipped() {
    let ends = establish_over(true).await;
    let moves = pointer_stream(&ends).await;
    for _ in 0..30 {
        write(&moves, &[0; 60]).await;
        sleep(Duration::from_millis(10)).await;
    }
    sleep(Duration::from_millis(600)).await;
    assert_eq!(ends.client.inflight_queue_length.load(Ordering::SeqCst), 0);
    assert_eq!(ends.skips.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_lost_unreliable_message_is_skipped_once_the_gap_shows() {
    let ends = establish().await;
    let moves = pointer_stream(&ends).await;
    ends.link.store(DROP_ONE, Ordering::SeqCst);
    for _ in 0..3 {
        write(&moves, &[0; 60]).await;
        sleep(Duration::from_millis(20)).await;
    }
    // Well before the retransmission timer, which is at least a second.
    sleep(Duration::from_millis(400)).await;
    assert_eq!(ends.client.inflight_queue_length.load(Ordering::SeqCst), 0);
    assert!(ends.skips.load(Ordering::SeqCst) > 0);
}

#[tokio::test]
async fn what_only_timeouts_resent_is_fast_retransmitted() {
    let ends = establish().await;
    ends.link.store(SILENT, Ordering::SeqCst);
    write(&ends.up, b"queued").await;
    // The timer fires after about 1 and 3 s, and next after 6 s.
    sleep(Duration::from_millis(3500)).await;
    ends.link.store(UP, Ordering::SeqCst);
    // Three later messages, each acknowledged with the gap before it.
    for later in [b"a", b"b", b"c"] {
        write(&ends.up, later).await;
        sleep(Duration::from_millis(50)).await;
    }
    let delivered = timeout(Duration::from_secs(1), read(&ends.down)).await;
    assert_eq!(delivered.expect("without waiting for the timer"), b"queued");
}

#[tokio::test]
async fn a_closed_connection_still_ends_the_association() {
    for closed in [DTLS_CLOSED, ICE_CLOSED] {
        let ends = establish().await;
        ends.link.store(closed, Ordering::SeqCst);
        write(&ends.up, b"after").await;
        // The write loop leaves when next woken, here by the retransmission timer.
        timeout(Duration::from_secs(5), async {
            while ends.client.get_state() != AssociationState::Closed {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("still open after error {closed}"));
    }
}

#[tokio::test]
async fn a_write_waiting_for_room_fails_once_the_association_is_closed() {
    let ends = establish().await;
    // Nothing is acknowledged, and the bulk lane is full: the next write waits for room.
    ends.link.store(SILENT, Ordering::SeqCst);
    ends.up.bulk.store(true, Ordering::SeqCst);
    let chunk = Bytes::from(vec![0u8; 64 * 1024]);
    for _ in 0..16 {
        ends.up
            .write_sctp(&chunk, PayloadProtocolIdentifier::Binary)
            .await
            .unwrap();
    }
    let (up, again) = (Arc::clone(&ends.up), chunk.clone());
    let waiting = tokio::spawn(async move {
        up.write_sctp(&again, PayloadProtocolIdentifier::Binary)
            .await
    });
    sleep(Duration::from_millis(100)).await;
    assert!(!waiting.is_finished(), "the write did not wait for room");

    ends.client.close().await.unwrap();
    let result = timeout(Duration::from_secs(2), waiting)
        .await
        .expect("the write still waits after the association closed")
        .unwrap();
    assert!(result.is_err(), "a write that waited was reported as sent");
    assert!(
        ends.up
            .write_sctp(&chunk, PayloadProtocolIdentifier::Binary)
            .await
            .is_err(),
        "a write after the close was accepted"
    );
}

#[test]
fn only_timers_that_never_give_up_stop_backing_off() {
    // Data, stream resets and shutdown.
    assert_eq!(next_wait(1000, 0, NO_MAX_RETRANS), 1000);
    assert_eq!(next_wait(1000, 1, NO_MAX_RETRANS), 2000);
    assert_eq!(next_wait(1000, 2, NO_MAX_RETRANS), 3000);
    assert_eq!(next_wait(1000, 40, NO_MAX_RETRANS), 3000);
    // The handshake timers keep theirs.
    assert_eq!(next_wait(3000, 1, MAX_INIT_RETRANS), 6000);
    assert_eq!(next_wait(3000, 8, MAX_INIT_RETRANS), 60000);
}
