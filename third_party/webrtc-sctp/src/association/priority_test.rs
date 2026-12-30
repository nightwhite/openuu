//! What OpenUU changed in this crate (OPENUU.md): what a channel opened with the protocol "bulk"
//! carries queues apart and goes behind everything else, so a large transfer does not make what is
//! typed meanwhile wait.
//!
//! Time is paused: it moves only when nothing can run, so what arrives when does not depend on how
//! busy the machine is.

use std::net::SocketAddr;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio::time::{sleep, sleep_until, timeout, Instant};
use util::conn::conn_pipe::pipe;

use super::*;

const ONE_WAY: Duration = Duration::from_millis(100);
/// How long after it is typed a key may arrive: one way, and time to spare. Waiting for the
/// transfer in front of it, or for an acknowledgement, takes at least a round trip more.
const AT_ONCE: Duration = Duration::from_millis(180);
const CHUNK: usize = 16 * 1024;

/// What goes one way: counted, and lost as the test decides.
#[derive(Default)]
struct Tap {
    sent: AtomicUsize,
    lose: std::sync::Mutex<Option<Box<dyn FnMut(&[u8]) -> bool + Send>>>,
}

/// Delivers what is sent after `one_way`, or loses it while the way is down or its tap says so.
struct Way {
    conn: Arc<dyn Conn + Send + Sync>,
    up: Arc<AtomicBool>,
    tap: Arc<Tap>,
    one_way: Duration,
    late: mpsc::UnboundedSender<(Instant, Vec<u8>)>,
}

#[async_trait]
impl Conn for Way {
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
        self.tap.sent.fetch_add(buf.len(), Ordering::SeqCst);
        let lost = self
            .tap
            .lose
            .lock()
            .unwrap()
            .as_mut()
            .is_some_and(|lose| lose(buf));
        if !lost && self.up.load(Ordering::SeqCst) {
            let _ = self
                .late
                .send((Instant::now() + self.one_way, buf.to_vec()));
        }
        Ok(buf.len())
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

fn way(
    conn: impl Conn + Send + Sync + 'static,
    up: &Arc<AtomicBool>,
    tap: &Arc<Tap>,
    one_way: Duration,
) -> Arc<dyn Conn + Send + Sync> {
    let conn: Arc<dyn Conn + Send + Sync> = Arc::new(conn);
    let (late, mut queued) = mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
    let out = Arc::clone(&conn);
    let on = Arc::clone(up);
    tokio::spawn(async move {
        while let Some((at, packet)) = queued.recv().await {
            sleep_until(at).await;
            // What is on the way when it goes down is lost too.
            if on.load(Ordering::SeqCst) {
                let _ = out.send(&packet).await;
            }
        }
    });
    Arc::new(Way {
        conn,
        up: Arc::clone(up),
        tap: Arc::clone(tap),
        one_way,
        late,
    })
}

/// A DATA_CHANNEL_OPEN (RFC 8832 5.1) with `protocol`, as the peer that opens a channel sends.
fn open(label: &str, protocol: &str) -> Bytes {
    let mut message = vec![3, 0, 1, 0, 0, 0, 0, 0];
    message.extend((label.len() as u16).to_be_bytes());
    message.extend((protocol.len() as u16).to_be_bytes());
    message.extend(label.as_bytes());
    message.extend(protocol.as_bytes());
    message.into()
}

struct Ends {
    client: Association,
    _server: Association,
    up: Arc<AtomicBool>,
    /// From the client to the server, and from the server to the client.
    tap: Arc<Tap>,
    back: Arc<Tap>,
    keys: (Arc<Stream>, Arc<Stream>),
    bulk: (Arc<Stream>, Arc<Stream>),
}

async fn read(stream: &Stream) -> Vec<u8> {
    let mut buf = vec![0; 2 * CHUNK];
    let (n, _) = stream.read_sctp(&mut buf).await.unwrap();
    buf.truncate(n);
    buf
}

async fn write(stream: &Stream, message: impl Into<Bytes>) {
    stream
        .write_sctp(&message.into(), PayloadProtocolIdentifier::Binary)
        .await
        .unwrap();
}

async fn establish() -> Ends {
    establish_after(ONE_WAY).await
}

async fn establish_after(one_way: Duration) -> Ends {
    let (a, b) = pipe();
    let up = Arc::new(AtomicBool::new(true));
    let tap = Arc::new(Tap::default());
    let back = Arc::new(Tap::default());
    let config = |conn| Config {
        net_conn: conn,
        max_receive_buffer_size: 0,
        max_message_size: 0,
        name: String::new(),
        remote_port: 5000,
        local_port: 5000,
    };
    let (client, server) = tokio::join!(
        Association::client(config(way(a, &up, &tap, one_way))),
        Association::server(config(way(b, &up, &back, one_way))),
    );
    let (client, server) = (client.unwrap(), server.unwrap());
    let keys = client
        .open_stream(1, PayloadProtocolIdentifier::Binary)
        .await
        .unwrap();
    write(&keys, &b"hello"[..]).await;
    let keys_there = server.accept_stream().await.unwrap();
    assert_eq!(read(&keys_there).await, b"hello");
    let bulk = client
        .open_stream(2, PayloadProtocolIdentifier::Binary)
        .await
        .unwrap();
    bulk.write_sctp(&open("clipboard", "bulk"), PayloadProtocolIdentifier::Dcep)
        .await
        .unwrap();
    let bulk_there = server.accept_stream().await.unwrap();
    read(&bulk_there).await;
    // Let the acknowledgements set the retransmission timeout from a measured round trip.
    sleep(Duration::from_millis(600)).await;
    Ends {
        client,
        _server: server,
        up,
        tap,
        back,
        keys: (keys, keys_there),
        bulk: (bulk, bulk_there),
    }
}

/// Reads the transfer on its far side, checking that each message arrives whole and in turn, and
/// counts the bytes.
fn drain(stream: Arc<Stream>, count: Arc<AtomicUsize>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        for index in 0u32.. {
            let message = read(&stream).await;
            assert_eq!(message.len(), CHUNK, "message {index}");
            assert!(message.chunks(4).all(|word| word == index.to_le_bytes()));
            count.fetch_add(message.len(), Ordering::SeqCst);
        }
    })
}

/// Queues `messages` of transfer at once.
async fn transfer(stream: &Stream, messages: u32) {
    for index in 0..messages {
        let message: Vec<u8> = index.to_le_bytes().repeat(CHUNK / 4);
        write(stream, message).await;
    }
}

/// [`transfer`] as the app does it: no more than `window` bytes on the way at a time, which
/// leaves the receiving side room.
async fn paced(stream: &Stream, messages: u32, window: usize) {
    for index in 0..messages {
        while stream.buffered_amount() > window {
            sleep(Duration::from_millis(5)).await;
        }
        let message: Vec<u8> = index.to_le_bytes().repeat(CHUNK / 4);
        write(stream, message).await;
    }
}

async fn all_of(count: &AtomicUsize, messages: u32) {
    let total = messages as usize * CHUNK;
    timeout(Duration::from_secs(60), async {
        while count.load(Ordering::SeqCst) < total {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("got {} of {total}", count.load(Ordering::SeqCst)));
}

#[tokio::test(start_paused = true)]
async fn what_the_peer_opened_as_bulk_is_bulk_on_both_sides() {
    let ends = establish().await;
    assert!(ends.bulk.0.is_bulk() && ends.bulk.1.is_bulk());
    assert!(!ends.keys.0.is_bulk() && !ends.keys.1.is_bulk());
}

#[tokio::test(start_paused = true)]
async fn what_is_typed_during_a_transfer_arrives_at_once() {
    let ends = establish().await;
    let count = Arc::new(AtomicUsize::new(0));
    let reader = drain(Arc::clone(&ends.bulk.1), Arc::clone(&count));
    // Far more than the congestion window, which is full from here on.
    transfer(&ends.bulk.0, 64).await;
    for key in 0..20u8 {
        let typed = Instant::now();
        write(&ends.keys.0, vec![key]).await;
        assert_eq!(read(&ends.keys.1).await, [key]);
        assert!(
            typed.elapsed() < AT_ONCE,
            "key {key}: {:?}",
            typed.elapsed()
        );
        sleep(Duration::from_millis(10)).await;
    }
    all_of(&count, 64).await;
    reader.abort();
}

#[tokio::test(start_paused = true)]
async fn what_is_typed_during_an_outage_does_not_wait_for_the_transfer_to_be_resent() {
    let ends = establish().await;
    let count = Arc::new(AtomicUsize::new(0));
    let reader = drain(Arc::clone(&ends.bulk.1), Arc::clone(&count));
    let bulk = Arc::clone(&ends.bulk.0);
    // More than the queue holds: the rest is queued as there is room.
    let sending = tokio::spawn(async move { transfer(&bulk, 256).await });
    while count.load(Ordering::SeqCst) < 16 * CHUNK {
        sleep(Duration::from_millis(5)).await;
    }
    ends.up.store(false, Ordering::SeqCst);
    let before = count.load(Ordering::SeqCst);
    write(&ends.keys.0, &b"typed"[..]).await;
    sleep(Duration::from_millis(2500)).await;
    ends.up.store(true, Ordering::SeqCst);
    let back = Instant::now();
    assert_eq!(read(&ends.keys.1).await, b"typed");
    // The timers wait at most 3 s before they send again.
    assert!(
        back.elapsed() < Duration::from_millis(3500),
        "{:?}",
        back.elapsed()
    );
    // It did not wait for the transfer to be sent again: hardly any more of it has arrived.
    let resent = count.load(Ordering::SeqCst) - before;
    assert!(
        resent < 16 * CHUNK,
        "after {resent} more bytes of the transfer"
    );
    sending.await.unwrap();
    all_of(&count, 256).await;
    assert_eq!(ends.client.get_state(), AssociationState::Established);
    reader.abort();
}

#[tokio::test(start_paused = true)]
async fn a_transfer_gets_back_up_to_speed_after_an_outage() {
    let ends = establish().await;
    let count = Arc::new(AtomicUsize::new(0));
    let reader = drain(Arc::clone(&ends.bulk.1), Arc::clone(&count));
    let bulk = Arc::clone(&ends.bulk.0);
    let sending = tokio::spawn(async move { paced(&bulk, 512, 512 * 1024).await });
    // Typing goes on all along. What is typed goes out ahead of what the transfer has to send
    // again, which leaves holes in what arrives.
    let keys = Arc::clone(&ends.keys.0);
    let typing = tokio::spawn(async move {
        loop {
            write(&keys, &b"k"[..]).await;
            sleep(Duration::from_millis(20)).await;
        }
    });
    let there = Arc::clone(&ends.keys.1);
    let typed = tokio::spawn(async move {
        loop {
            read(&there).await;
        }
    });
    while count.load(Ordering::SeqCst) < 128 * CHUNK {
        sleep(Duration::from_millis(5)).await;
    }
    ends.up.store(false, Ordering::SeqCst);
    sleep(Duration::from_millis(1500)).await;
    let before = count.load(Ordering::SeqCst);
    ends.up.store(true, Ordering::SeqCst);
    // The timers may take up to 3 s to send again; after that, what was lost in the outage must
    // not be taken as a second sign of congestion, which would leave the window at a few packets.
    sleep(Duration::from_secs(5)).await;
    let since = count.load(Ordering::SeqCst) - before;
    assert!(since >= 64 * CHUNK, "only {since} bytes in 5 s");
    sending.await.unwrap();
    all_of(&count, 512).await;
    typing.abort();
    typed.abort();
    reader.abort();
}

#[tokio::test(start_paused = true)]
async fn a_window_kept_full_grows_though_nothing_waits_for_it() {
    let ends = establish().await;
    let there = Arc::clone(&ends.bulk.1);
    let reader = tokio::spawn(async move {
        loop {
            read(&there).await;
        }
    });
    let window = || async { ends.client.association_internal.lock().await.cwnd as usize };
    let initial = window().await;
    // Only what fits the window is handed over, as a paced transfer may do: nothing is waiting for
    // it when an acknowledgement comes, which upstream took for a window not used.
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until {
        while ends.bulk.0.buffered_amount() + 1024 <= window().await {
            write(&ends.bulk.0, vec![0; 1024]).await;
        }
        sleep(Duration::from_millis(5)).await;
    }
    let grown = window().await;
    assert!(grown >= 4 * initial, "from {initial} to {grown} bytes");
    reader.abort();
}

#[tokio::test(start_paused = true)]
async fn a_key_lost_with_a_piece_of_the_transfer_does_not_keep_the_piece_from_coming_again() {
    let ends = establish().await;
    // Lose a packet full of the transfer, and the packet with a key that follows it.
    let lost = Arc::new(AtomicUsize::new(0));
    let found = Arc::clone(&lost);
    *ends.tap.lose.lock().unwrap() = Some(Box::new(move |packet| {
        let take = match found.load(Ordering::SeqCst) {
            0 => packet.len() > 1200,
            1 => packet.windows(7).any(|bytes| bytes == b"lose-me"),
            _ => false,
        };
        if take {
            found.fetch_add(1, Ordering::SeqCst);
        }
        take
    }));
    let lost_by = |count| {
        let lost = Arc::clone(&lost);
        async move {
            while lost.load(Ordering::SeqCst) < count {
                sleep(Duration::from_millis(1)).await;
            }
        }
    };
    write(&ends.bulk.0, vec![b'a'; 1200]).await;
    lost_by(1).await;
    write(&ends.keys.0, &b"lose-me"[..]).await;
    lost_by(2).await;
    // Their being missing shows in the acknowledgements of what follows.
    for next in 0..6u8 {
        write(&ends.bulk.0, vec![next; 1200]).await;
    }
    // Both are sent again once that shows. The piece of the transfer comes right behind the key,
    // not after a timeout.
    assert_eq!(read(&ends.keys.1).await, b"lose-me");
    let piece = timeout(Duration::from_millis(200), read(&ends.bulk.1))
        .await
        .expect("the piece of the transfer waited for a timeout");
    assert_eq!(piece, vec![b'a'; 1200]);
    for next in 0..6u8 {
        assert_eq!(read(&ends.bulk.1).await, vec![next; 1200]);
    }
}

#[tokio::test(start_paused = true)]
async fn more_lost_keys_than_one_packet_holds_are_all_sent_again_at_once() {
    let ends = establish().await;
    // The way goes down and a timeout passes; what is typed after it goes into the same outage.
    ends.up.store(false, Ordering::SeqCst);
    write(&ends.keys.0, vec![0]).await;
    sleep(Duration::from_millis(1400)).await;
    for key in 1..121u8 {
        write(&ends.keys.0, vec![key]).await;
    }
    sleep(Duration::from_millis(50)).await;
    ends.up.store(true, Ordering::SeqCst);
    // Their being missing shows in the acknowledgements of what follows.
    for key in 121..127u8 {
        write(&ends.keys.0, vec![key]).await;
        sleep(Duration::from_millis(5)).await;
    }
    // A round trip to learn that they are missing and one to send them again. A packet holds some
    // seventy of them, and what timed out is there with the first: the rest must not be left for
    // the next timeout.
    let started = Instant::now();
    for key in 0..127u8 {
        let left = Duration::from_millis(700).saturating_sub(started.elapsed());
        let got = timeout(left, read(&ends.keys.1)).await;
        assert_eq!(got.expect("a key waited for a timeout"), [key]);
    }
}

#[tokio::test(start_paused = true)]
async fn what_a_timeout_left_is_sent_again_no_faster_than_the_window_grows() {
    let ends = establish().await;
    let count = Arc::new(AtomicUsize::new(0));
    let reader = drain(Arc::clone(&ends.bulk.1), Arc::clone(&count));
    let bulk = Arc::clone(&ends.bulk.0);
    let sending = tokio::spawn(async move { transfer(&bulk, 512).await });
    while count.load(Ordering::SeqCst) < 128 * CHUNK {
        sleep(Duration::from_millis(5)).await;
    }
    ends.up.store(false, Ordering::SeqCst);
    sleep(Duration::from_millis(1500)).await;
    ends.up.store(true, Ordering::SeqCst);
    // Nothing goes until a timer fires; that is the first packet sent again.
    let still = ends.tap.sent.load(Ordering::SeqCst);
    timeout(Duration::from_secs(10), async {
        while ends.tap.sent.load(Ordering::SeqCst) == still {
            sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("nothing was sent again");
    let sent = ends.tap.sent.load(Ordering::SeqCst);
    // Slow start doubles what goes each round trip, some 250 packets in the first eight and a half.
    // Sending a window's worth again for each acknowledgement gets to nearly twice that.
    sleep(17 * ONE_WAY).await;
    let resent = (ends.tap.sent.load(Ordering::SeqCst) - sent) / 1228;
    assert!(resent < 300, "{resent} packets in the first 1.7 s");
    sending.await.unwrap();
    all_of(&count, 512).await;
    reader.abort();
}

#[tokio::test(start_paused = true)]
async fn a_transfer_goes_a_burst_at_a_time() {
    let ends = establish().await;
    // No acknowledgement gets back from here on to call for more.
    *ends.back.lose.lock().unwrap() = Some(Box::new(|_| true));
    let sent: Arc<std::sync::Mutex<Vec<(Instant, usize)>>> = Arc::default();
    let seen = Arc::clone(&sent);
    *ends.tap.lose.lock().unwrap() = Some(Box::new(move |packet| {
        if packet.len() > 1200 {
            seen.lock().unwrap().push((Instant::now(), packet.len()));
        }
        false
    }));
    {
        let mut ai = ends.client.association_internal.lock().await;
        // Room for far more, as once a transfer has filled a long way.
        ai.cwnd = 1 << 20;
        transfer(&ends.bulk.0, 8).await;
        let (packets, _) = ai.gather_outbound().await;
        // 16 KiB in packets of 1200 bytes.
        assert!(
            (13..=15).contains(&packets.len()),
            "{} packets at once",
            packets.len()
        );
        assert!(ai.bulk_resume().is_some());
    }
    // The rest follows a burst at a time, and no faster. (What was gathered here never left.)
    sleep(Duration::from_millis(200)).await;
    let sent = sent.lock().unwrap().clone();
    assert!(sent.len() >= 75, "only {} more packets", sent.len());
    for (i, (at, _)) in sent.iter().enumerate() {
        let within = sent[i..]
            .iter()
            .take_while(|(then, _)| *then - *at < Duration::from_micros(800))
            .count();
        assert!(within <= 14, "{within} packets within 800 us at {i}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_window_held_below_its_size_does_not_grow() {
    // A short way, so that acknowledgements come back while the pace still holds data.
    let ends = establish_after(Duration::from_millis(2)).await;
    {
        let mut ai = ends.client.association_internal.lock().await;
        ai.cwnd = 200 * 1024;
    }
    transfer(&ends.bulk.0, 8).await;
    sleep(Duration::from_millis(60)).await;
    let cwnd = ends.client.association_internal.lock().await.cwnd;
    assert_eq!(cwnd, 200 * 1024, "grew to {cwnd} bytes");
}

#[tokio::test(start_paused = true)]
async fn a_transfer_keeps_no_more_than_its_share_of_the_send_queue() {
    // Bulk has a queue of its own: filling it holds nobody else up.
    let ends = establish().await;
    ends.up.store(false, Ordering::SeqCst);
    let bulk = Arc::clone(&ends.bulk.0);
    let filling = tokio::spawn(async move { transfer(&bulk, 256).await });
    sleep(Duration::from_millis(200)).await;
    assert!(!filling.is_finished(), "nothing bounds the queue");
    timeout(Duration::from_millis(100), write(&ends.keys.0, &b"k"[..]))
        .await
        .expect("a key waited for the transfer");
    filling.abort();
}
