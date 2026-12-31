//! TURN over TCP and TLS (RFC 8656 Sections 3.1 and 12.5).
//!
//! A TCP stream has no message boundaries. A STUN message and a ChannelData frame each announce
//! their length in the header, and ChannelData is padded to a multiple of four bytes on the wire.
//! [`dial`] returns a `Conn` that reads and writes whole frames, so the TURN client runs on it as
//! it runs on UDP.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch, Mutex};
use tokio::time::timeout;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;
use util::sync::Mutex as SyncMutex;
use util::Conn;

use crate::error::{Error, Result};
use crate::url::{SchemeType, Url};

/// How long reaching the TURN server may take, the TCP and TLS handshakes included.
const CONNECT_LIMIT: Duration = Duration::from_secs(3);
/// How long one address of the server may take of that while there is another to try.
const ADDRESS_LIMIT: Duration = Duration::from_secs(1);
/// RFC 5389 Section 6: every STUN message carries this cookie at bytes 4 to 7.
const MAGIC_COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];
const STUN_HEADER_LEN: usize = 20;
const CHANNEL_DATA_HEADER_LEN: usize = 4;
/// The largest frame: a STUN message whose 16-bit length field is at its maximum.
const MAX_FRAME_LEN: usize = STUN_HEADER_LEN + u16::MAX as usize;
const PADDING: [u8; 3] = [0; 3];
/// How many frames wait for the stream, and how long a send waits for room among them. After that the frame is lost, as a
/// datagram is that UDP cannot get rid of: what comes later is worth more than what is late.
const QUEUED_FRAMES: usize = 64;
const ROOM_WITHIN: Duration = Duration::from_millis(250);
/// How long the stream may take for one frame. After that the connection counts as gone.
const WRITE_LIMIT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Stun,
    ChannelData,
}

/// A STUN message starts with two zero bits, and a ChannelData frame starts with 01, because its
/// channel number is in 0x4000 to 0x7FFF.
fn kind_of(first: u8) -> Option<Kind> {
    match first & 0xC0 {
        0x00 => Some(Kind::Stun),
        0x40 => Some(Kind::ChannelData),
        _ => None,
    }
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

/// Reads one frame into `buf` and returns its length. The padding of a ChannelData frame is read
/// and dropped, so the stream stays in step with the frames.
async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    reader
        .read_exact(&mut buf[..CHANNEL_DATA_HEADER_LEN])
        .await?;
    let body = usize::from(u16::from_be_bytes([buf[2], buf[3]]));
    match kind_of(buf[0]).ok_or_else(|| invalid("neither a STUN message nor ChannelData"))? {
        Kind::Stun => {
            if body % 4 != 0 {
                return Err(invalid("STUN message length is not a multiple of four"));
            }
            reader
                .read_exact(&mut buf[CHANNEL_DATA_HEADER_LEN..STUN_HEADER_LEN])
                .await?;
            if buf[4..8] != MAGIC_COOKIE {
                return Err(invalid("STUN magic cookie is missing"));
            }
            let len = STUN_HEADER_LEN + body;
            reader.read_exact(&mut buf[STUN_HEADER_LEN..len]).await?;
            Ok(len)
        }
        Kind::ChannelData => {
            let len = CHANNEL_DATA_HEADER_LEN + body;
            reader
                .read_exact(&mut buf[CHANNEL_DATA_HEADER_LEN..len.next_multiple_of(4)])
                .await?;
            Ok(len)
        }
    }
}

/// The number of padding bytes a frame still needs on a stream: the TURN client pads its ChannelData
/// itself. The length field must agree with the size, so that a frame that is sent is one the peer
/// can read.
fn padding_for(frame: &[u8]) -> io::Result<usize> {
    if frame.len() < CHANNEL_DATA_HEADER_LEN {
        return Err(invalid("a frame is at least four bytes"));
    }
    let body = usize::from(u16::from_be_bytes([frame[2], frame[3]]));
    match kind_of(frame[0]).ok_or_else(|| invalid("neither a STUN message nor ChannelData"))? {
        Kind::Stun => {
            let whole = frame.len() == STUN_HEADER_LEN + body;
            if !whole || body % 4 != 0 || frame.get(4..8) != Some(&MAGIC_COOKIE[..]) {
                return Err(invalid("not a whole STUN message"));
            }
            Ok(0)
        }
        Kind::ChannelData => {
            let len = CHANNEL_DATA_HEADER_LEN + body;
            let padded = len.next_multiple_of(4);
            if frame.len() != len && frame.len() != padded {
                return Err(invalid("ChannelData length does not match the frame"));
            }
            Ok(padded - frame.len())
        }
    }
}

/// A TURN connection over TCP or TLS. `send` hands over one frame, and `recv` returns one.
pub(crate) struct FramedConn<S> {
    inbound: Mutex<Inbound<ReadHalf<S>>>,
    /// To the task that writes the frames, until the connection is closed.
    outbound: SyncMutex<Option<mpsc::Sender<Vec<u8>>>>,
    /// Set when the stream takes no more frames.
    broken: watch::Receiver<bool>,
    local: SocketAddr,
    peer: SocketAddr,
}

struct Inbound<R> {
    reader: R,
    buf: Vec<u8>,
}

impl<S: AsyncRead + AsyncWrite + Send + Unpin + 'static> FramedConn<S> {
    pub(crate) fn new(stream: S, local: SocketAddr, peer: SocketAddr) -> Self {
        let (reader, writer) = tokio::io::split(stream);
        let (outbound, frames) = mpsc::channel(QUEUED_FRAMES);
        let (gives_up, broken) = watch::channel(false);
        tokio::spawn(async move {
            if !write_frames(writer, frames).await {
                let _ = gives_up.send(true);
            }
        });
        FramedConn {
            inbound: Mutex::new(Inbound {
                reader,
                buf: vec![0; MAX_FRAME_LEN],
            }),
            outbound: SyncMutex::new(Some(outbound)),
            broken,
            local,
            peer,
        }
    }
}

fn gone() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "the TURN connection is gone")
}

/// Writes the frames whole and in order, and ends the stream after the last one. A send that is given up halfway must not
/// leave half a frame behind, so no send writes by itself. Returns false when the stream takes no more.
async fn write_frames<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut frames: mpsc::Receiver<Vec<u8>>,
) -> bool {
    while let Some(frame) = frames.recv().await {
        if !matches!(
            timeout(WRITE_LIMIT, writer.write_all(&frame)).await,
            Ok(Ok(()))
        ) {
            return false;
        }
    }
    let _ = timeout(WRITE_LIMIT, writer.shutdown()).await;
    true
}

#[async_trait]
impl<S: AsyncRead + AsyncWrite + Send + Unpin + 'static> Conn for FramedConn<S> {
    async fn connect(&self, _addr: SocketAddr) -> util::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "a TURN connection is made by dial",
        )
        .into())
    }

    async fn recv(&self, buf: &mut [u8]) -> util::Result<usize> {
        let mut inbound = self.inbound.lock().await;
        let Inbound { reader, buf: frame } = &mut *inbound;
        let mut broken = self.broken.clone();
        // A stream may still bring frames when it takes none. Only a failed read makes the agent give the relay up.
        let len = tokio::select! {
            Ok(_) = broken.wait_for(|broken| *broken) => return Err(gone().into()),
            len = read_frame(reader, frame) => len?,
        };
        if len > buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the frame does not fit the buffer",
            )
            .into());
        }
        buf[..len].copy_from_slice(&frame[..len]);
        Ok(len)
    }

    async fn recv_from(&self, buf: &mut [u8]) -> util::Result<(usize, SocketAddr)> {
        Ok((self.recv(buf).await?, self.peer))
    }

    async fn send(&self, buf: &[u8]) -> util::Result<usize> {
        let frame = [buf, &PADDING[..padding_for(buf)?]].concat();
        let outbound = self.outbound.lock().clone();
        let outbound = outbound.ok_or_else(gone)?;
        if let Ok(taken) = timeout(ROOM_WITHIN, outbound.send(frame)).await {
            taken.map_err(|_| gone())?;
        }
        Ok(buf.len())
    }

    async fn send_to(&self, buf: &[u8], target: SocketAddr) -> util::Result<usize> {
        if target != self.peer {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a TURN connection sends only to its server",
            )
            .into());
        }
        self.send(buf).await
    }

    fn local_addr(&self) -> util::Result<SocketAddr> {
        Ok(self.local)
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        Some(self.peer)
    }

    async fn close(&self) -> util::Result<()> {
        self.outbound.lock().take();
        Ok(())
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

/// Connects to the TURN server of `url`: over TCP for `turn:`, over TLS for `turns:`. The scheme
/// decides the transport; a `transport=` parameter is not read here.
pub(crate) async fn dial(url: &Url) -> Result<Arc<dyn Conn + Send + Sync>> {
    match url.scheme {
        SchemeType::Turn => {
            let stream = within(CONNECT_LIMIT, connect_tcp(&url.host, url.port))
                .await
                .map_err(to_error)?;
            let (local, peer) = (stream.local_addr(), stream.peer_addr());
            let (local, peer) = (local.map_err(to_error)?, peer.map_err(to_error)?);
            Ok(Arc::new(FramedConn::new(stream, local, peer)))
        }
        SchemeType::Turns => {
            let stream = within(CONNECT_LIMIT, connect_tls(&url.host, url.port))
                .await
                .map_err(to_error)?;
            let (tcp, _) = stream.get_ref();
            let (local, peer) = (tcp.local_addr(), tcp.peer_addr());
            let (local, peer) = (local.map_err(to_error)?, peer.map_err(to_error)?);
            Ok(Arc::new(FramedConn::new(stream, local, peer)))
        }
        SchemeType::Stun | SchemeType::Stuns | SchemeType::Unknown => Err(Error::Other(
            "the URL is not a turn: or turns: URL".to_owned(),
        )),
    }
}

/// Gives `connect` at most `limit`. A connection that takes longer fails with a timeout.
async fn within<T>(limit: Duration, connect: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    timeout(limit, connect).await.unwrap_or_else(|_| {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the TURN server did not answer in time",
        ))
    })
}

async fn connect_tcp(host: &str, port: u16) -> io::Result<TcpStream> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port)).await?.collect();
    let stream = first_to_connect(&addrs, TcpStream::connect::<SocketAddr>).await?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

/// Connects to the first of `addrs` that takes the connection. One that leads nowhere has at most `ADDRESS_LIMIT` of the
/// time that `dial` gives them all.
async fn first_to_connect<T, F>(
    addrs: &[SocketAddr],
    connect: impl Fn(SocketAddr) -> F,
) -> io::Result<T>
where
    F: Future<Output = io::Result<T>>,
{
    let mut outcome = Err(io::Error::new(
        io::ErrorKind::NotFound,
        "the TURN server has no address",
    ));
    for (i, addr) in addrs.iter().enumerate() {
        let last = i + 1 == addrs.len();
        let limit = if last { CONNECT_LIMIT } else { ADDRESS_LIMIT };
        outcome = within(limit, connect(*addr)).await;
        if outcome.is_ok() {
            break;
        }
    }
    outcome
}

async fn connect_tls(host: &str, port: u16) -> io::Result<TlsStream<TcpStream>> {
    let config = Arc::new(system_roots_config()?);
    let name = ServerName::try_from(host.to_owned())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    TlsConnector::from(config)
        .connect(name, connect_tcp(host, port).await?)
        .await
}

/// A client configuration that trusts the roots the system trusts.
fn system_roots_config() -> io::Result<ClientConfig> {
    let loaded = rustls_native_certs::load_native_certs();
    let mut roots = RootCertStore::empty();
    let (added, _ignored) = roots.add_parsable_certificates(loaded.certs);
    if added == 0 {
        return Err(io::Error::other(
            "the system has no root certificate that can be used",
        ));
    }
    // ring's provider is deprecated only because it has no post-quantum key exchange. The
    // relay's TLS does not require one, and aws-lc-rs is not in the lock file.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?;
    Ok(config.with_root_certificates(roots).with_no_client_auth())
}

fn to_error(e: io::Error) -> Error {
    Error::Other(format!("TURN connection: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;
    use tokio::net::TcpListener;

    #[tokio::test(start_paused = true)]
    async fn an_address_that_leads_nowhere_leaves_time_for_the_next() {
        let addrs: Vec<SocketAddr> = ["[2001:db8::1]:3478", "192.0.2.1:3478"]
            .map(|addr| addr.parse().unwrap())
            .to_vec();
        let reached = within(
            CONNECT_LIMIT,
            first_to_connect(&addrs, |addr| async move {
                if addr.is_ipv6() {
                    std::future::pending::<()>().await;
                }
                Ok(addr)
            }),
        );
        assert_eq!(reached.await.unwrap(), addrs[1]);
    }

    /// The connection under test, and the raw stream of the fake server at the other end.
    async fn pair() -> (FramedConn<TcpStream>, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (client, accepted) = tokio::join!(TcpStream::connect(addr), listener.accept());
        let client = client.unwrap();
        let local = client.local_addr().unwrap();
        (FramedConn::new(client, local, addr), accepted.unwrap().0)
    }

    /// A STUN Binding request whose attributes take `body` bytes.
    fn stun(body: usize) -> Vec<u8> {
        let mut m = vec![0, 1, (body >> 8) as u8, body as u8, 0x21, 0x12, 0xA4, 0x42];
        m.extend(std::iter::repeat(7).take(12 + body));
        m
    }

    /// A ChannelData frame on channel 0x4001 carrying `data`.
    fn channel_data(data: &[u8]) -> Vec<u8> {
        let mut m = vec![0x40, 0x01, (data.len() >> 8) as u8, data.len() as u8];
        m.extend_from_slice(data);
        m
    }

    #[tokio::test]
    async fn frames_are_read_whole_and_channel_data_without_its_padding() {
        let (conn, mut server) = pair().await;
        let request = stun(4);
        let frame = channel_data(&[1, 2, 3, 4, 5]);
        server.write_all(&request).await.unwrap();
        server.write_all(&frame).await.unwrap();
        server.write_all(&PADDING).await.unwrap();
        server.write_all(&request).await.unwrap();
        let mut buf = vec![0; 2048];

        assert_eq!(conn.recv(&mut buf).await.unwrap(), request.len());
        assert_eq!(&buf[..request.len()], &request[..]);
        assert_eq!(conn.recv(&mut buf).await.unwrap(), frame.len());
        assert_eq!(&buf[..frame.len()], &frame[..]);
        assert_eq!(conn.recv(&mut buf).await.unwrap(), request.len());
    }

    #[tokio::test]
    async fn send_pads_channel_data_to_a_multiple_of_four_and_writes_stun_as_it_is() {
        let (conn, mut server) = pair().await;
        let frame = channel_data(&[1, 2, 3, 4, 5]);
        conn.send(&frame).await.unwrap();
        let mut wire = [0u8; 12];
        server.read_exact(&mut wire).await.unwrap();
        assert_eq!(&wire[..9], &frame[..]);
        assert_eq!(&wire[9..], &PADDING);

        let request = stun(4);
        conn.send(&request).await.unwrap();
        let mut got = vec![0u8; request.len()];
        server.read_exact(&mut got).await.unwrap();
        assert_eq!(got, request);
    }

    #[tokio::test]
    async fn a_frame_that_is_neither_stun_nor_channel_data_is_refused() {
        let mut buf = vec![0; MAX_FRAME_LEN];
        let err = read_frame(&mut &[0x80u8, 0, 0, 0][..], &mut buf)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn a_stun_header_without_the_magic_cookie_is_refused() {
        let mut bad = stun(0);
        bad[4] = 0;
        let mut buf = vec![0; MAX_FRAME_LEN];
        let err = read_frame(&mut &bad[..], &mut buf).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn a_frame_larger_than_the_buffer_is_refused_and_the_next_frame_still_reads() {
        let (conn, mut server) = pair().await;
        server.write_all(&stun(40)).await.unwrap();
        server.write_all(&stun(4)).await.unwrap();
        let mut small = vec![0; 30];
        assert!(conn.recv(&mut small).await.is_err());
        let mut buf = vec![0; 2048];
        assert_eq!(conn.recv(&mut buf).await.unwrap(), 24);
    }

    /// The connection under test over a stream that takes only so much before its server reads, and that server's end.
    fn narrow_pair() -> (FramedConn<DuplexStream>, DuplexStream) {
        let (client, server) = tokio::io::duplex(4096);
        let addr = "127.0.0.1:3478".parse().unwrap();
        (FramedConn::new(client, addr, addr), server)
    }

    /// Sends frames that nobody reads, until the stream takes no more, and gives up the send it stops at. On the paused
    /// clock a send waits only when nothing else can go on.
    async fn fill(conn: &FramedConn<DuplexStream>) {
        let frame = channel_data(&[9; 1201]);
        while timeout(Duration::from_millis(50), conn.send(&frame))
            .await
            .is_ok()
        {}
    }

    #[tokio::test(start_paused = true)]
    async fn a_send_that_is_given_up_leaves_no_half_frame_on_the_stream() {
        let (conn, mut server) = narrow_pair();
        fill(&conn).await;

        let reading = tokio::spawn(async move {
            let mut buf = vec![0; MAX_FRAME_LEN];
            loop {
                let len = read_frame(&mut server, &mut buf)
                    .await
                    .expect("the stream is out of step");
                if buf[0] == 0 {
                    return buf[..len].to_vec();
                }
                assert_eq!(len, CHANNEL_DATA_HEADER_LEN + 1201);
            }
        });
        let last = stun(4);
        tokio::time::sleep(Duration::from_millis(300)).await;
        conn.send(&last).await.unwrap();

        let read = timeout(Duration::from_secs(5), reading).await;
        assert_eq!(read.expect("the last frame never came").unwrap(), last);
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_that_reads_nothing_holds_up_neither_a_send_nor_the_close() {
        let (conn, _server) = narrow_pair();
        fill(&conn).await;

        let within = Duration::from_secs(1);
        let sent = timeout(within, conn.send(&stun(4))).await;
        assert!(sent.expect("the send waits for the server").is_ok());
        let closed = timeout(within, conn.close()).await;
        assert!(closed.expect("the close waits for the server").is_ok());
        assert!(conn.send(&stun(4)).await.is_err(), "nothing goes out after");
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_that_takes_nothing_more_ends_the_reading_too() {
        let (conn, _server) = narrow_pair();
        fill(&conn).await;
        let mut buf = vec![0; 2048];
        let read = timeout(2 * WRITE_LIMIT, conn.recv(&mut buf)).await;
        assert!(read.expect("the reader waits on").is_err());
        assert!(conn.recv(&mut buf).await.is_err(), "it reads again");
    }

    #[tokio::test]
    async fn what_was_sent_before_the_close_still_goes_out() {
        let (conn, mut server) = pair().await;
        let request = stun(4);
        conn.send(&request).await.unwrap();
        conn.close().await.unwrap();

        let mut got = Vec::new();
        let all = timeout(Duration::from_secs(5), server.read_to_end(&mut got)).await;
        all.expect("the stream stays open").unwrap();
        assert_eq!(got, request);
    }

    #[test]
    fn a_frame_whose_length_field_disagrees_with_its_size_is_not_sent() {
        let mut too_long = channel_data(&[1, 2, 3, 4, 5]);
        too_long.push(9);
        assert_eq!(
            padding_for(&too_long).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let mut frame = channel_data(&[1, 2, 3, 4, 5]);
        assert_eq!(padding_for(&frame).unwrap(), 3);
        frame.extend(PADDING);
        assert_eq!(padding_for(&frame).unwrap(), 0);
        assert_eq!(padding_for(&stun(4)).unwrap(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_that_takes_longer_than_three_seconds_fails() {
        let start = tokio::time::Instant::now();
        let err = within(CONNECT_LIMIT, std::future::pending::<io::Result<()>>())
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(start.elapsed(), CONNECT_LIMIT);
    }
}
