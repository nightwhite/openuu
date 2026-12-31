//! How programs on this device reach other devices, and how other devices
//! reach programs on this one.
//!
//! Everything here listens on the loopback address only.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use openuu_mesh::network::ConnectionRequest;
use tokio::io::{
    AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, copy_bidirectional_with_sizes,
};
use tokio::net::{TcpSocket, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::engine::NetworkStream;
use super::{Shared, Task};

const LISTEN_BACKLOG: u32 = 128;
const PROXY_HANDSHAKE_LIMIT: Duration = Duration::from_secs(10);
/// Covers switching to the relay when a direct path has just died.
const REMOTE_CONNECT_LIMIT: Duration = Duration::from_secs(10);
const LOCAL_CONNECT_LIMIT: Duration = Duration::from_secs(5);
const COPY_BUFFER: usize = 64 * 1024;

/// An open loopback port. Dropping it closes the port.
pub(super) struct Listener {
    pub address: SocketAddr,
    _task: Task,
}

impl Listener {
    pub fn open<F>(port: u16, serve: impl Fn(TcpStream) -> F + Send + 'static) -> io::Result<Self>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let listener = bind(port)?.listen(LISTEN_BACKLOG)?;
        let address = listener.local_addr()?;
        let task = Task::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let _ = stream.set_nodelay(true);
                        tokio::spawn(serve(stream));
                    }
                    // Out of file descriptors. Trying again at once is useless.
                    Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
        });
        Ok(Self {
            address,
            _task: task,
        })
    }
}

/// Reserve a loopback port without taking it away from another program.
fn bind(port: u16) -> io::Result<TcpSocket> {
    let bind = |address: Ipv4Addr| {
        let socket = TcpSocket::new_v4()?;
        // Connections that ended a moment ago still hold the port after a
        // restart. On Windows they do not, and reuse means something else.
        #[cfg(unix)]
        socket.set_reuseaddr(true)?;
        socket.bind((address, port).into())?;
        io::Result::Ok(socket)
    };
    // If another program serves this port on all addresses, macOS would still
    // let this one have the loopback address, and with it the local callers of
    // that program. This attempt fails then. It never listens.
    if port != 0 {
        drop(bind(Ipv4Addr::UNSPECIFIED)?);
    }
    bind(Ipv4Addr::LOCALHOST)
}

async fn carry(mut local: TcpStream, mut remote: NetworkStream) {
    let copied =
        copy_bidirectional_with_sizes(&mut local, &mut remote, COPY_BUFFER, COPY_BUFFER).await;
    if copied.is_err() {
        reset(&local);
    }
}

/// Make the program see an error. A normal end would tell it that it has
/// received everything.
fn reset(stream: &TcpStream) {
    let _ = stream.set_zero_linger();
}

/// Answer the connections other devices ask for.
pub(super) async fn serve_requests(
    shared: Arc<Shared>,
    mut requests: mpsc::UnboundedReceiver<ConnectionRequest>,
) {
    while let Some(request) = requests.recv().await {
        let shared = Arc::clone(&shared);
        tokio::spawn(async move {
            let local = if shared.admits(&request.peer, request.port) {
                connect_local(request.port).await
            } else {
                None
            };
            // The caller learns of success only after the local service has
            // answered, and of failure as if it had asked the service itself.
            let Some(local) = local else {
                shared.engine.refuse(request.id);
                return;
            };
            if let Some(remote) = shared.engine.accept(request.id) {
                carry(local, remote).await;
            }
        });
    }
}

/// Some development servers listen on the IPv6 loopback address only.
async fn connect_local(port: u16) -> Option<TcpStream> {
    for address in [
        IpAddr::from(Ipv4Addr::LOCALHOST),
        Ipv6Addr::LOCALHOST.into(),
    ] {
        let connected = timeout(LOCAL_CONNECT_LIMIT, TcpStream::connect((address, port))).await;
        if let Ok(Ok(stream)) = connected {
            let _ = stream.set_nodelay(true);
            return Some(stream);
        }
    }
    None
}

/// Serve a program that connected to a fixed port.
pub(super) async fn serve_forward(shared: Arc<Shared>, stream: TcpStream) {
    let target = stream
        .local_addr()
        .ok()
        .and_then(|address| shared.forward_target(address.port()));
    if let Some((peer, port)) = target
        && let Ok(remote) = connect_remote(&shared, &peer, port).await
    {
        carry(stream, remote).await;
    } else {
        reset(&stream);
    }
}

async fn connect_remote(shared: &Shared, peer: &[u8; 32], port: u16) -> io::Result<NetworkStream> {
    timeout(REMOTE_CONNECT_LIMIT, shared.engine.connect(peer, port)).await?
}

/// Serve a program that uses the SOCKS5 proxy (RFC 1928).
pub(super) async fn serve_proxy(shared: Arc<Shared>, mut stream: TcpStream) {
    let request = timeout(PROXY_HANDSHAKE_LIMIT, read_request(&mut stream)).await;
    let Ok(Ok((host, port))) = request else {
        return;
    };
    let result = match shared.resolve(&host) {
        Ok(peer) => {
            connect_remote(&shared, &peer, port)
                .await
                .map_err(|error| match error.kind() {
                    io::ErrorKind::ConnectionRefused => Reply::Refused,
                    _ => Reply::Unreachable,
                })
        }
        Err(reply) => Err(reply),
    };
    let reply = result.as_ref().err().copied().unwrap_or(Reply::Connected);
    if write_reply(&mut stream, reply).await.is_ok()
        && let Ok(remote) = result
    {
        carry(stream, remote).await;
    }
}

/// Where a program wants to go.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ProxyHost {
    Address(IpAddr),
    Name(String),
}

#[derive(Clone, Copy)]
pub(super) enum Reply {
    Connected = 0,
    NotAllowed = 2,
    Unreachable = 4,
    Refused = 5,
    UnknownCommand = 7,
    UnknownAddress = 8,
}

const SOCKS_VERSION: u8 = 5;
const NO_AUTHENTICATION: u8 = 0;
const CONNECT: u8 = 1;

async fn write_reply(stream: &mut (impl AsyncWrite + Unpin), reply: Reply) -> io::Result<()> {
    // The bound address that follows means nothing here. IPv4 zero is usual.
    let message = [SOCKS_VERSION, reply as u8, 0, 1, 0, 0, 0, 0, 0, 0];
    stream.write_all(&message).await
}

async fn read_request(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
) -> io::Result<(ProxyHost, u16)> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    let [version, count] = read_array(stream).await?;
    if version != SOCKS_VERSION {
        return Err(invalid());
    }
    let mut methods = vec![0; count.into()];
    stream.read_exact(&mut methods).await?;
    if !methods.contains(&NO_AUTHENTICATION) {
        stream.write_all(&[SOCKS_VERSION, 0xff]).await?;
        return Err(invalid());
    }
    stream
        .write_all(&[SOCKS_VERSION, NO_AUTHENTICATION])
        .await?;

    let [version, command, _, kind] = read_array(stream).await?;
    if version != SOCKS_VERSION {
        return Err(invalid());
    }
    let host = match kind {
        1 => ProxyHost::Address(read_array::<4>(stream).await?.into()),
        4 => ProxyHost::Address(read_array::<16>(stream).await?.into()),
        3 => {
            let [len] = read_array(stream).await?;
            let mut name = vec![0; len.into()];
            stream.read_exact(&mut name).await?;
            let name = String::from_utf8(name).map_err(|_| invalid())?;
            // Chrome sends addresses like names.
            match name.parse() {
                Ok(address) => ProxyHost::Address(address),
                Err(_) => ProxyHost::Name(name),
            }
        }
        _ => {
            write_reply(stream, Reply::UnknownAddress).await?;
            return Err(invalid());
        }
    };
    let port = u16::from_be_bytes(read_array(stream).await?);
    if command != CONNECT {
        write_reply(stream, Reply::UnknownCommand).await?;
        return Err(invalid());
    }
    Ok((host, port))
}

async fn read_array<const N: usize>(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    stream.read_exact(&mut bytes).await?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use openuu_core::network::NETWORK_DOMAIN;

    #[tokio::test]
    async fn a_port_is_available_again_right_after_a_restart() {
        let first = Listener::open(0, |stream| async move { drop(stream) }).unwrap();
        let address = first.address;
        // The listening side closes first, so its end of the connection stays
        // behind for a while.
        let mut stream = TcpStream::connect(address).await.unwrap();
        assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
        drop(stream);
        drop(first);
        tokio::task::yield_now().await;
        let plain = TcpSocket::new_v4().unwrap();
        assert!(plain.bind(address).is_err(), "nothing stayed behind");
        // Both ends are closed, and the system takes a moment to finish with a connection.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let again = loop {
            match Listener::open(address.port(), |stream| async move { drop(stream) }) {
                Err(_) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                opened => break opened,
            }
        };
        assert_eq!(again.unwrap().address, address);
    }

    #[tokio::test]
    async fn a_port_that_another_program_holds_on_all_addresses_is_left_alone() {
        // Holding it is enough. Listening would make the macOS firewall ask.
        let other = TcpSocket::new_v4().unwrap();
        other.bind((Ipv4Addr::UNSPECIFIED, 0).into()).unwrap();
        let port = other.local_addr().unwrap().port();
        let taken = Listener::open(port, |stream| async move { drop(stream) });
        assert_eq!(taken.err().unwrap().kind(), io::ErrorKind::AddrInUse);
    }

    async fn ask(input: &[u8]) -> (io::Result<(ProxyHost, u16)>, Vec<u8>) {
        let (mut program, mut proxy) = tokio::io::duplex(1_024);
        program.write_all(input).await.unwrap();
        program.shutdown().await.unwrap();
        let request = read_request(&mut proxy).await;
        drop(proxy);
        let mut answer = Vec::new();
        program.read_to_end(&mut answer).await.unwrap();
        (request, answer)
    }

    #[tokio::test]
    async fn the_proxy_understands_names_and_addresses() {
        let name = format!("office.{NETWORK_DOMAIN}");
        let by_name = [
            &[5, 2, 2, 0, 5, 1, 0, 3, name.len() as u8][..],
            name.as_bytes(),
            &[0, 22],
        ]
        .concat();
        let (request, answer) = ask(&by_name).await;
        assert_eq!(request.unwrap(), (ProxyHost::Name(name), 22));
        assert_eq!(answer, [5, 0]);

        // Chrome sends an address like a name.
        let as_name = [&[5, 1, 0, 5, 1, 0, 3, 10], &b"100.64.1.2"[..], &[1, 187]].concat();
        for request in [&[5, 1, 0, 5, 1, 0, 1, 100, 64, 1, 2, 1, 187], &as_name[..]] {
            let (request, _) = ask(request).await;
            let expected = ProxyHost::Address([100, 64, 1, 2].into());
            assert_eq!(request.unwrap(), (expected, 443));
        }
    }

    #[tokio::test]
    async fn the_proxy_answers_what_it_does_not_support() {
        // Only password authentication offered.
        let (request, answer) = ask(&[5, 1, 2]).await;
        assert!(request.is_err());
        assert_eq!(answer, [5, 0xff]);
        // UDP, and an address type that does not exist.
        for (request, code) in [
            (&[5, 1, 0, 5, 3, 0, 1, 100, 64, 0, 1, 0, 53][..], 7),
            (&[5, 1, 0, 5, 1, 0, 9], 8),
        ] {
            let (request, answer) = ask(request).await;
            assert!(request.is_err());
            assert_eq!(answer[..4], [5, 0, 5, code]);
        }
        // A web page can make a browser send this. It must get nothing.
        let (request, answer) = ask(b"GET / HTTP/1.1\r\n\r\n").await;
        assert!(request.is_err());
        assert!(answer.is_empty());
    }
}
