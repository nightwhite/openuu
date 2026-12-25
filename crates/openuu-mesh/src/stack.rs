//! A TCP stack that lives entirely in this process.
//!
//! The mesh carries IP packets, but a system network interface needs root on
//! macOS and a paid entitlement on iOS. Running TCP here lets an ordinary
//! process open and accept connections over the mesh without either.
//!
//! The stack never listens. Every new connection is held as a
//! [`ConnectionRequest`] until its owner accepts or refuses it, so nothing is
//! reachable by default and a refused port looks closed to the caller.

use std::collections::BTreeMap;
use std::io;
use std::net::Ipv4Addr;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use smoltcp::iface::{Config, Interface, PollResult, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::{Duration as StackDuration, Instant as StackInstant};
use smoltcp::wire::{HardwareAddress, IpCidr, IpProtocol, Ipv4Packet, TcpPacket};

/// Largest IP packet the stack sends. With WireGuard, UDP and IPv6 headers it
/// becomes 1360 bytes, which fits common home, mobile and VPN links.
pub const STACK_MTU: usize = 1280;

const PREFIX_LEN: u8 = 10;
/// Bytes in flight per connection and direction. Reaches about 80 Mbit/s at a
/// round trip of 50 ms. The memory is only committed once it is used.
const WINDOW: usize = 512 * 1024;
/// Each one is also a socket of the host, on both devices. macOS starts
/// background programs with 256 file descriptors for everything they do.
pub const MAX_CONNECTIONS: usize = 128;
const FIRST_LOCAL_PORT: u16 = 49_152;
/// An open but quiet connection survives an outage of this length.
const CONNECTION_TIMEOUT: StackDuration = StackDuration::from_secs(600);
const CONNECTION_KEEPALIVE: StackDuration = StackDuration::from_secs(60);
/// Once nobody uses a connection any more, it is not worth waiting that long
/// for the peer to confirm its end.
const RELEASED_TIMEOUT: StackDuration = StackDuration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConnectionId(u64);

/// A peer wants to open a connection to `port` on this device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Request {
    pub id: ConnectionId,
    pub peer: Ipv4Addr,
    pub port: u16,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Tuple {
    peer: Ipv4Addr,
    peer_port: u16,
    port: u16,
}

pub(crate) struct Connection {
    handle: SocketHandle,
    tuple: Tuple,
    pub inbound: bool,
    /// The owner is gone. The socket only finishes its closing handshake.
    released: bool,
}

impl Connection {
    pub fn peer(&self) -> Ipv4Addr {
        self.tuple.peer
    }

    /// The port on this device.
    pub fn port(&self) -> u16 {
        self.tuple.port
    }
}

pub(crate) struct Stack {
    iface: Interface,
    sockets: SocketSet<'static>,
    queue: PacketQueue,
    connections: BTreeMap<ConnectionId, Connection>,
    /// First packets of connections nobody has decided about yet.
    held: BTreeMap<ConnectionId, (Tuple, Vec<u8>)>,
    address: Ipv4Addr,
    epoch: Instant,
    next_id: u64,
    next_port: u16,
}

impl Stack {
    pub fn new(address: Ipv4Addr, seed: u64, now: Instant) -> Self {
        let mut queue = PacketQueue::default();
        let mut config = Config::new(HardwareAddress::Ip);
        config.random_seed = seed;
        let mut iface = Interface::new(config, &mut queue, StackInstant::ZERO);
        iface.update_ip_addrs(|addresses| {
            addresses
                .push(IpCidr::new(address.into(), PREFIX_LEN))
                .expect("a new interface has room for one address");
        });
        Self {
            iface,
            sockets: SocketSet::new(Vec::new()),
            queue,
            connections: BTreeMap::new(),
            held: BTreeMap::new(),
            address,
            epoch: now,
            next_id: 0,
            // A restarted process must not reuse the ports its predecessor
            // left half open on a peer.
            next_port: FIRST_LOCAL_PORT + (seed % 16_384) as u16,
        }
    }

    fn time(&self, now: Instant) -> StackInstant {
        StackInstant::from_micros(now.saturating_duration_since(self.epoch).as_micros() as i64)
    }

    fn allocate_id(&mut self) -> ConnectionId {
        self.next_id += 1;
        ConnectionId(self.next_id)
    }

    /// Process one TCP packet from an authenticated peer.
    pub fn receive(&mut self, now: Instant, packet: Vec<u8>) -> Option<Request> {
        let (tuple, segment) = parse(&packet)?;
        let opens = segment.syn() && !segment.ack();
        let reset = segment.rst();
        if opens && !self.connections.values().any(|c| c.tuple == tuple) {
            if self.held.values().any(|(held, _)| *held == tuple) {
                // The caller retries while the decision is still pending.
                return None;
            }
            if self.has_room() {
                let id = self.allocate_id();
                self.held.insert(id, (tuple, packet));
                return Some(Request {
                    id,
                    peer: tuple.peer,
                    port: tuple.port,
                });
            }
        }
        self.feed(now, packet);
        if reset {
            self.drop_listeners();
        }
        None
    }

    /// Whether another connection may start. The side that closes first keeps a
    /// finished connection for ten seconds, in case its last packet is lost.
    /// That must not hold up new ones: without it the peer gets a reset for its
    /// repeated packet, and by then it has received everything.
    fn has_room(&mut self) -> bool {
        if self.connections.len() + self.held.len() < MAX_CONNECTIONS {
            return true;
        }
        let finished = self.connections.iter().find(|(_, connection)| {
            let socket = self.sockets.get::<tcp::Socket>(connection.handle);
            connection.released && socket.state() == tcp::State::TimeWait
        });
        let Some((&id, connection)) = finished else {
            return false;
        };
        self.sockets.remove(connection.handle);
        self.connections.remove(&id);
        true
    }

    fn feed(&mut self, now: Instant, packet: Vec<u8>) {
        let time = self.time(now);
        self.queue.incoming = Some(packet);
        self.iface
            .poll_ingress_single(time, &mut self.queue, &mut self.sockets);
    }

    /// A reset during the opening handshake returns a socket to the listening
    /// state, where it would take the next caller without asking anyone.
    fn drop_listeners(&mut self) {
        let sockets = &mut self.sockets;
        self.connections.retain(|_, connection| {
            let listening = sockets.get::<tcp::Socket>(connection.handle).is_listening();
            if listening {
                sockets.remove(connection.handle);
            }
            !listening
        });
    }

    /// Let a held connection in. Returns false if it is already gone.
    pub fn accept(&mut self, now: Instant, id: ConnectionId) -> bool {
        let Some((tuple, packet)) = self.held.remove(&id) else {
            return false;
        };
        let mut socket = new_socket();
        if socket.listen((self.address, tuple.port)).is_err() {
            return false;
        }
        let handle = self.sockets.add(socket);
        self.connections.insert(
            id,
            Connection {
                handle,
                tuple,
                inbound: true,
                released: false,
            },
        );
        self.feed(now, packet);
        self.drop_listeners();
        self.connections.contains_key(&id)
    }

    /// Answer a held connection as if the port were closed.
    pub fn refuse(&mut self, now: Instant, id: ConnectionId) {
        if let Some((_, packet)) = self.held.remove(&id) {
            self.feed(now, packet);
        }
    }

    pub fn connect(&mut self, peer: Ipv4Addr, port: u16) -> io::Result<ConnectionId> {
        if !self.has_room() {
            return Err(io::Error::other("too many open connections"));
        }
        let mut tuple = Tuple {
            peer,
            peer_port: port,
            port: self.next_port,
        };
        while self.connections.values().any(|c| c.tuple == tuple) {
            tuple.port = following_port(tuple.port);
        }
        self.next_port = following_port(tuple.port);
        let mut socket = new_socket();
        socket
            .connect(
                self.iface.context(),
                (peer, port),
                (self.address, tuple.port),
            )
            .map_err(|_| io::ErrorKind::InvalidInput)?;
        let handle = self.sockets.add(socket);
        let id = self.allocate_id();
        self.connections.insert(
            id,
            Connection {
                handle,
                tuple,
                inbound: false,
                released: false,
            },
        );
        Ok(id)
    }

    /// Reset every connection that matches and forget matching requests.
    pub fn abort(&mut self, matches: impl Fn(Ipv4Addr, u16, bool) -> bool) {
        for connection in self.connections.values() {
            if matches(connection.peer(), connection.port(), connection.inbound) {
                self.sockets
                    .get_mut::<tcp::Socket>(connection.handle)
                    .abort();
            }
        }
        self.held
            .retain(|_, (tuple, _)| !matches(tuple.peer, tuple.port, true));
    }

    /// Drop all sockets of a peer. Call after [`abort`](Self::abort) and one
    /// [`poll`](Self::poll), so that the peer has been told.
    pub fn forget(&mut self, peer: Ipv4Addr) {
        let sockets = &mut self.sockets;
        self.connections.retain(|_, connection| {
            let keep = connection.peer() != peer;
            if !keep {
                sockets.remove(connection.handle);
            }
            keep
        });
    }

    /// Packets that are due now.
    pub fn poll(&mut self, now: Instant) -> Vec<Vec<u8>> {
        let time = self.time(now);
        self.iface.poll_maintenance(time);
        while self
            .iface
            .poll_egress(time, &mut self.queue, &mut self.sockets)
            == PollResult::SocketStateChanged
        {}
        let sockets = &mut self.sockets;
        self.connections.retain(|_, connection| {
            let socket = sockets.get::<tcp::Socket>(connection.handle);
            let finished = connection.released
                && socket.state() == tcp::State::Closed
                && socket.remote_endpoint().is_none();
            if finished {
                sockets.remove(connection.handle);
            }
            !finished
        });
        std::mem::take(&mut self.queue.outgoing)
    }

    pub fn deadline(&mut self, now: Instant) -> Option<Instant> {
        let time = self.time(now);
        let at = self.iface.poll_at(time, &self.sockets)?;
        Some(self.epoch + Duration::from_micros(at.total_micros().max(0) as u64))
            .map(|at| at.max(now))
    }

    fn socket(&mut self, id: ConnectionId) -> io::Result<&mut tcp::Socket<'static>> {
        let connection = self
            .connections
            .get(&id)
            .ok_or(io::ErrorKind::ConnectionReset)?;
        Ok(self.sockets.get_mut(connection.handle))
    }

    /// Ready once both sides have agreed to the connection.
    pub fn poll_open(&mut self, id: ConnectionId, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let socket = self.socket(id)?;
        match socket.state() {
            _ if is_opening(socket) => {
                socket.register_recv_waker(cx.waker());
                Poll::Pending
            }
            tcp::State::Closed | tcp::State::Listen => {
                Poll::Ready(Err(io::ErrorKind::ConnectionRefused.into()))
            }
            _ => Poll::Ready(Ok(())),
        }
    }

    /// Zero bytes mean that the peer has finished sending.
    pub fn poll_read(
        &mut self,
        id: ConnectionId,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let socket = self.socket(id)?;
        if is_opening(socket) {
            socket.register_recv_waker(cx.waker());
            return Poll::Pending;
        }
        match socket.recv_slice(buf) {
            Ok(0) if !buf.is_empty() => {
                socket.register_recv_waker(cx.waker());
                Poll::Pending
            }
            Ok(read) => Poll::Ready(Ok(read)),
            Err(tcp::RecvError::Finished) => Poll::Ready(Ok(0)),
            Err(tcp::RecvError::InvalidState) => {
                Poll::Ready(Err(io::ErrorKind::ConnectionReset.into()))
            }
        }
    }

    pub fn poll_write(
        &mut self,
        id: ConnectionId,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let socket = self.socket(id)?;
        if is_opening(socket) {
            socket.register_send_waker(cx.waker());
            return Poll::Pending;
        }
        match socket.send_slice(data) {
            Ok(0) if !data.is_empty() => {
                socket.register_send_waker(cx.waker());
                Poll::Pending
            }
            Ok(written) => Poll::Ready(Ok(written)),
            Err(tcp::SendError::InvalidState) => Poll::Ready(Err(io::ErrorKind::BrokenPipe.into())),
        }
    }

    /// Finish sending. Data already written still reaches the peer.
    pub fn shutdown(&mut self, id: ConnectionId) {
        if let Ok(socket) = self.socket(id) {
            socket.close();
        }
    }

    /// The owner no longer uses this connection.
    pub fn release(&mut self, id: ConnectionId) {
        let Ok(socket) = self.socket(id) else {
            return;
        };
        // Both sides are done only in these states. In any other the peer
        // still expects an answer and has to learn that none will come.
        if !matches!(
            socket.state(),
            tcp::State::Closing | tcp::State::LastAck | tcp::State::TimeWait | tcp::State::Closed
        ) {
            socket.abort();
        }
        socket.set_timeout(Some(RELEASED_TIMEOUT));
        if let Some(connection) = self.connections.get_mut(&id) {
            connection.released = true;
        }
    }
}

/// The other side has not confirmed the connection yet. The socket reports this
/// like a closed connection, but its user only has to wait.
fn is_opening(socket: &tcp::Socket) -> bool {
    matches!(
        socket.state(),
        tcp::State::SynSent | tcp::State::SynReceived
    )
}

fn following_port(port: u16) -> u16 {
    port.checked_add(1).unwrap_or(FIRST_LOCAL_PORT)
}

fn new_socket() -> tcp::Socket<'static> {
    let buffer = || tcp::SocketBuffer::new(vec![0; WINDOW]);
    let mut socket = tcp::Socket::new(buffer(), buffer());
    socket.set_congestion_control(tcp::CongestionControl::Cubic);
    // Interactive sessions send single keystrokes.
    socket.set_nagle_enabled(false);
    socket.set_timeout(Some(CONNECTION_TIMEOUT));
    socket.set_keep_alive(Some(CONNECTION_KEEPALIVE));
    socket
}

/// The connection an incoming packet belongs to, and its TCP segment.
fn parse(packet: &[u8]) -> Option<(Tuple, TcpPacket<&[u8]>)> {
    let ip = Ipv4Packet::new_checked(packet).ok()?;
    if ip.next_header() != IpProtocol::Tcp || ip.more_frags() || ip.frag_offset() != 0 {
        return None;
    }
    let header = ip.header_len() as usize;
    let segment = TcpPacket::new_checked(&packet[header..ip.total_len() as usize]).ok()?;
    let tuple = Tuple {
        peer: ip.src_addr(),
        peer_port: segment.src_port(),
        port: segment.dst_port(),
    };
    Some((tuple, segment))
}

#[derive(Default)]
struct PacketQueue {
    incoming: Option<Vec<u8>>,
    outgoing: Vec<Vec<u8>>,
}

struct Received(Vec<u8>);

impl RxToken for Received {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

struct Send<'a>(&'a mut Vec<Vec<u8>>);

impl TxToken for Send<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut packet = vec![0; len];
        let result = f(&mut packet);
        self.0.push(packet);
        result
    }
}

impl Device for PacketQueue {
    type RxToken<'a> = Received;
    type TxToken<'a> = Send<'a>;

    fn receive(&mut self, _: StackInstant) -> Option<(Received, Send<'_>)> {
        let packet = self.incoming.take()?;
        Some((Received(packet), Send(&mut self.outgoing)))
    }

    fn transmit(&mut self, _: StackInstant) -> Option<Send<'_>> {
        Some(Send(&mut self.outgoing))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut capabilities = DeviceCapabilities::default();
        capabilities.medium = Medium::Ip;
        capabilities.max_transmission_unit = STACK_MTU;
        capabilities
    }
}
