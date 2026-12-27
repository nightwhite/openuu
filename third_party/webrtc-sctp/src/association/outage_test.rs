//! What OpenUU changed in this crate (OPENUU.md): an outage neither ends the association nor
//! leaves data waiting on a backed-off timer once the link is back.

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use async_trait::async_trait;
use tokio::time::{sleep, timeout};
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

struct Link {
    conn: Arc<dyn Conn + Send + Sync>,
    state: Arc<AtomicU8>,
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
        match self.state.load(Ordering::SeqCst) {
            UP => self.conn.send(buf).await,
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
}

async fn establish() -> Ends {
    let (a, b) = pipe();
    let link = Arc::new(AtomicU8::new(UP));
    let config = |conn: Arc<dyn Conn + Send + Sync>| Config {
        net_conn: Arc::new(Link {
            conn,
            state: Arc::clone(&link),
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
    // As the pointer does: unordered and never sent again.
    let moves = ends
        .client
        .open_stream(2, PayloadProtocolIdentifier::Binary)
        .await
        .unwrap();
    moves.set_reliability_params(true, ReliabilityType::Rexmit, 0);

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
