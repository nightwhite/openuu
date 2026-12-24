//! One device's side of the network: encrypted tunnels, automatic path
//! selection and TCP connections, without sockets, threads or a clock.
//!
//! The host feeds in datagrams and the current time and sends whatever
//! [`Network::poll`] returns. Tests drive it the same way with a simulated
//! network and a clock they control.

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use smoltcp::phy::ChecksumCapabilities;
use smoltcp::wire::{IpProtocol, Ipv4Packet, Ipv4Repr, UDP_HEADER_LEN, UdpPacket, UdpRepr};

use crate::link::{Link, LocalAddresses, MAX_ADDRESSES, Message, Route};
use crate::model::{DeviceId, MeshIp, OwnerId, PeerEndpoint, X25519Pubkey};
use crate::node::{MeshAction, MeshNode, NodeError};
use crate::path::ActivePath;
use crate::routing::PeerSpec;
use crate::stack::{ConnectionId, STACK_MTU, Stack};

/// Stands for the relay where the node expects a UDP endpoint. No datagram can
/// ever arrive from this address.
const RELAY: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0));
/// Inner UDP port of path messages. They never leave this module.
const MESSAGE_PORT: u16 = 1;
/// WireGuard's own keepalive. Path messages keep a link alive much earlier.
const WIREGUARD_KEEPALIVE_SECS: u16 = 25;
const TICK: Duration = Duration::from_secs(1);
const HANDSHAKE_RETRY: Duration = Duration::from_secs(5);

/// A datagram for the host to send. Relay datagrams carry the relay framing of
/// [`crate::frame`], direct ones are bare WireGuard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transmit {
    pub route: Route,
    pub bytes: Vec<u8>,
}

/// A peer asks to connect to `port` on this device. It waits until the host
/// calls [`Network::accept`] or [`Network::refuse`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionRequest {
    pub id: ConnectionId,
    pub peer: X25519Pubkey,
    pub port: u16,
}

/// How a peer is reachable right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reachability {
    pub path: ActivePath,
    pub rtt: Duration,
}

struct Peer {
    address: Ipv4Addr,
    link: Link,
    /// Route the node currently uses for this peer.
    applied: Route,
    next_handshake: Instant,
}

pub struct Network {
    node: MeshNode,
    stack: Stack,
    peers: BTreeMap<X25519Pubkey, Peer>,
    address: Ipv4Addr,
    local: LocalAddresses,
    requests: VecDeque<ConnectionRequest>,
    outbox: Vec<Transmit>,
    next_tick: Instant,
}

impl Network {
    /// `seed` must differ on every start.
    pub fn new(secret: [u8; 32], address: MeshIp, seed: u64, now: Instant) -> Self {
        Self {
            node: MeshNode::new(secret, owner(), address, WIREGUARD_KEEPALIVE_SECS)
                .accept_any_source(),
            stack: Stack::new(address.get(), seed, now),
            peers: BTreeMap::new(),
            address: address.get(),
            local: LocalAddresses::default(),
            requests: VecDeque::new(),
            outbox: Vec::new(),
            next_tick: now,
        }
    }

    /// Add a device this one trusts, and that the relay can reach now.
    pub fn add_peer(
        &mut self,
        now: Instant,
        key: X25519Pubkey,
        address: MeshIp,
    ) -> Result<(), NodeError> {
        let actions = self.node.add_peer(PeerSpec {
            owner: owner(),
            device: DeviceId(address.to_string()),
            vip: address,
            pubkey: key,
            endpoint: PeerEndpoint {
                direct_candidate: None,
                relay: RELAY,
            },
        })?;
        self.peers.insert(
            key,
            Peer {
                address: address.get(),
                link: Link::new(now),
                applied: Route::Relay,
                next_handshake: now + HANDSHAKE_RETRY,
            },
        );
        push(&mut self.outbox, Route::Relay, actions);
        Ok(())
    }

    /// End all contact with a peer. Its connections are already dead when this
    /// returns. The next poll still tells the peer so.
    pub fn remove_peer(&mut self, now: Instant, key: &X25519Pubkey) {
        let Some(address) = self.peers.get(key).map(|peer| peer.address) else {
            return;
        };
        self.stack.abort(|peer, _, _| peer == address);
        self.send_tcp(now);
        self.stack.forget(address);
        self.requests.retain(|request| request.peer != *key);
        self.peers.remove(key);
        let _ = self.node.remove_peer(key);
    }

    pub fn has_peer(&self, key: &X25519Pubkey) -> bool {
        self.peers.contains_key(key)
    }

    /// Whether the relay can reach the peer. An existing direct path does not
    /// depend on it.
    pub fn set_relayed(&mut self, now: Instant, key: &X25519Pubkey, relayed: bool) {
        if let Some(peer) = self.peers.get_mut(key)
            && peer.link.set_relayed(now, relayed)
            && relayed
        {
            // It may have been away for long. Do not wait for the retry.
            peer.next_handshake = now;
        }
    }

    /// Replace the open UDP sockets and the addresses peers should try. A direct
    /// path ends only if its own socket is gone.
    pub fn set_addresses(
        &mut self,
        now: Instant,
        sockets: Vec<SocketAddr>,
        mut announced: Vec<SocketAddr>,
    ) {
        announced.truncate(MAX_ADDRESSES);
        if self.local.sockets == sockets && self.local.announced == announced {
            return;
        }
        self.local = LocalAddresses { sockets, announced };
        for peer in self.peers.values_mut() {
            match peer.link.route() {
                Route::Direct { local, .. } if !self.local.sockets.contains(&local) => {
                    peer.link.on_moved(now);
                }
                _ => peer.link.on_new_addresses(now),
            }
        }
    }

    /// The device may be on another network even though its addresses are the
    /// same, for example after sleep.
    pub fn network_changed(&mut self, now: Instant) {
        for peer in self.peers.values_mut() {
            peer.link.on_moved(now);
        }
    }

    /// `None` while the peer does not answer.
    pub fn reachability(&self, key: &X25519Pubkey) -> Option<Reachability> {
        let (route, rtt) = self.peers.get(key)?.link.online()?;
        let path = if route.is_direct() {
            ActivePath::Direct
        } else {
            ActivePath::Relay
        };
        Some(Reachability { path, rtt })
    }

    /// Process a datagram. From the relay it arrives without relay framing.
    pub fn receive(&mut self, now: Instant, route: Route, datagram: &[u8]) {
        // The host may still hand over what a socket received before it was
        // closed. An answer must not turn it into the path to the peer.
        if let Route::Direct { local, .. } = route
            && !self.local.sockets.contains(&local)
        {
            return;
        }
        let source = endpoint(route);
        for action in self.node.ingest_udp(source, datagram) {
            match action {
                MeshAction::UdpSend { bytes, .. } => self.outbox.push(Transmit { route, bytes }),
                MeshAction::TunInject { bytes } => self.deliver(now, route, bytes),
            }
        }
    }

    /// The node has verified the sender's key and that it uses its own address.
    fn deliver(&mut self, now: Instant, route: Route, packet: Vec<u8>) {
        let Ok(ip) = Ipv4Packet::new_checked(&packet[..]) else {
            return;
        };
        let source = ip.src_addr();
        let Some((key, peer)) = self
            .peers
            .iter_mut()
            .find(|(_, peer)| peer.address == source)
        else {
            return;
        };
        let key = *key;
        peer.link.on_heard(now, route);
        match ip.next_header() {
            IpProtocol::Tcp => {
                peer.link.on_payload();
                if let Some(request) = self.stack.receive(now, packet) {
                    self.requests.push_back(ConnectionRequest {
                        id: request.id,
                        peer: key,
                        port: request.port,
                    });
                }
            }
            IpProtocol::Udp => {
                let message = UdpPacket::new_checked(ip.payload())
                    .ok()
                    .filter(|udp| udp.dst_port() == MESSAGE_PORT)
                    .and_then(|udp| Message::decode(udp.payload()));
                if let Some(message) = message {
                    let mut messages = Vec::new();
                    peer.link
                        .on_message(now, route, message, &self.local, &mut messages);
                    self.send_messages(&key, messages);
                }
            }
            _ => {}
        }
    }

    /// Do everything that is due and return what has to be sent.
    pub fn poll(&mut self, now: Instant) -> Vec<Transmit> {
        let keys: Vec<X25519Pubkey> = self.peers.keys().copied().collect();
        for key in &keys {
            let peer = self.peers.get_mut(key).expect("listed above");
            if self.node.is_established(key) {
                let mut messages = Vec::new();
                peer.link.poll(now, &self.local, &mut messages);
                self.send_messages(key, messages);
            } else if peer.link.can_send() && now >= peer.next_handshake {
                peer.next_handshake = now + HANDSHAKE_RETRY;
                let route = peer.link.route();
                self.apply_route(key);
                push(&mut self.outbox, route, self.node.handshake(key));
            }
        }
        if now >= self.next_tick {
            self.next_tick = now + TICK;
            for action in self.node.tick() {
                if let MeshAction::UdpSend { to, bytes } = action {
                    let route = self
                        .peers
                        .values()
                        .map(|peer| peer.applied)
                        .find(|route| endpoint(*route) == to)
                        .unwrap_or(Route::Relay);
                    self.outbox.push(Transmit { route, bytes });
                }
            }
        }
        self.send_tcp(now);
        std::mem::take(&mut self.outbox)
    }

    /// When [`poll`](Self::poll) has to run next if nothing else happens.
    /// Without peers there is nothing to wait for.
    pub fn deadline(&mut self, now: Instant) -> Option<Instant> {
        if self.peers.is_empty() {
            return None;
        }
        let node = &self.node;
        let links = self.peers.iter().filter_map(|(key, peer)| {
            if node.is_established(key) {
                peer.link.deadline(now)
            } else {
                peer.link.can_send().then_some(peer.next_handshake)
            }
        });
        let next = links
            .chain(self.stack.deadline(now))
            .fold(self.next_tick, Instant::min);
        Some(next.max(now))
    }

    fn send_messages(&mut self, key: &X25519Pubkey, messages: Vec<(Route, Message)>) {
        let Some(peer) = self.peers.get_mut(key) else {
            return;
        };
        for (route, message) in messages {
            // A path that only passes small packets is useless for payload.
            let full_size = route.is_direct() && matches!(message, Message::Ping { .. });
            let packet = message_packet(self.address, peer.address, &message, full_size);
            push(
                &mut self.outbox,
                route,
                self.node.send_inner_to(key, &packet, endpoint(route)),
            );
        }
        self.apply_route(key);
    }

    /// Make the node use the route that the link has chosen.
    fn apply_route(&mut self, key: &X25519Pubkey) {
        let Some(peer) = self.peers.get_mut(key) else {
            return;
        };
        let route = peer.link.route();
        if peer.applied != route {
            peer.applied = route;
            let direct = match route {
                Route::Relay => None,
                Route::Direct { remote, .. } => Some(remote),
            };
            let endpoint = PeerEndpoint {
                direct_candidate: direct,
                relay: RELAY,
            };
            let _ = self.node.update_peer_endpoints(key, &endpoint);
            let _ = self
                .node
                .force_path(key, direct.map(|_| ActivePath::Direct));
        }
    }

    fn send_tcp(&mut self, now: Instant) {
        for packet in self.stack.poll(now) {
            let destination = Ipv4Packet::new_unchecked(&packet[..]).dst_addr();
            let Some(peer) = self
                .peers
                .values_mut()
                .find(|peer| peer.address == destination)
            else {
                continue;
            };
            peer.link.on_payload();
            push(
                &mut self.outbox,
                peer.applied,
                self.node.ingest_inner_ip(&packet),
            );
        }
    }

    /// Connections waiting for a decision, oldest first.
    pub fn next_request(&mut self) -> Option<ConnectionRequest> {
        self.requests.pop_front()
    }

    /// Let a requested connection in. Returns false if the caller has gone.
    pub fn accept(&mut self, now: Instant, id: ConnectionId) -> bool {
        self.stack.accept(now, id)
    }

    /// Answer a request the way a closed port would.
    pub fn refuse(&mut self, now: Instant, id: ConnectionId) {
        self.stack.refuse(now, id);
    }

    /// Start connecting to a port of a peer.
    pub fn connect(&mut self, key: &X25519Pubkey, port: u16) -> io::Result<ConnectionId> {
        let peer = self.peers.get(key).ok_or(io::ErrorKind::HostUnreachable)?;
        self.stack.connect(peer.address, port)
    }

    /// Reset connections that peers opened to this device and that `allowed`
    /// no longer permits. The host calls this whenever its rules change.
    pub fn restrict_inbound(&mut self, allowed: impl Fn(&X25519Pubkey, u16) -> bool) {
        let peers = &self.peers;
        self.stack.abort(|address, port, inbound| {
            inbound
                && !peers
                    .iter()
                    .any(|(key, peer)| peer.address == address && allowed(key, port))
        });
        self.requests
            .retain(|request| allowed(&request.peer, request.port));
    }

    /// Ready once the peer has accepted the connection.
    pub fn poll_open(&mut self, id: ConnectionId, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.stack.poll_open(id, cx)
    }

    /// Zero bytes mean that the peer has finished sending.
    pub fn poll_read(
        &mut self,
        id: ConnectionId,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        self.stack.poll_read(id, cx, buf)
    }

    pub fn poll_write(
        &mut self,
        id: ConnectionId,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.stack.poll_write(id, cx, data)
    }

    /// Finish sending. Data already written still reaches the peer.
    pub fn shutdown(&mut self, id: ConnectionId) {
        self.stack.shutdown(id);
    }

    /// Give up a connection. If it was not finished properly, the peer sees a
    /// reset.
    pub fn release(&mut self, id: ConnectionId) {
        self.stack.release(id);
    }
}

/// Membership is decided per device before a peer is added, so all peers of
/// this node share one group.
fn owner() -> OwnerId {
    OwnerId("trusted-devices".into())
}

fn endpoint(route: Route) -> SocketAddr {
    match route {
        Route::Relay => RELAY,
        Route::Direct { remote, .. } => remote,
    }
}

fn push(outbox: &mut Vec<Transmit>, route: Route, actions: impl IntoIterator<Item = MeshAction>) {
    for action in actions {
        if let MeshAction::UdpSend { bytes, .. } = action {
            outbox.push(Transmit { route, bytes });
        }
    }
}

fn message_packet(
    source: Ipv4Addr,
    destination: Ipv4Addr,
    message: &Message,
    full_size: bool,
) -> Vec<u8> {
    const HEADERS: usize = smoltcp::wire::IPV4_HEADER_LEN + UDP_HEADER_LEN;
    let checksums = ChecksumCapabilities::default();
    let mut body = message.encode();
    if full_size {
        body.resize(STACK_MTU - HEADERS, 0);
    }
    let mut packet = vec![0; HEADERS + body.len()];
    let mut ip = Ipv4Packet::new_unchecked(&mut packet[..]);
    Ipv4Repr {
        src_addr: source,
        dst_addr: destination,
        next_header: IpProtocol::Udp,
        payload_len: UDP_HEADER_LEN + body.len(),
        hop_limit: 64,
    }
    .emit(&mut ip, &checksums);
    UdpRepr {
        src_port: MESSAGE_PORT,
        dst_port: MESSAGE_PORT,
    }
    .emit(
        &mut UdpPacket::new_unchecked(ip.payload_mut()),
        &source.into(),
        &destination.into(),
        body.len(),
        |payload| payload.copy_from_slice(&body),
        &checksums,
    );
    packet
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame;

    /// WireGuard forgets a session after three minutes on its own clock, which
    /// tests cannot advance. A session that never existed is just as useless.
    #[test]
    fn without_a_session_the_handshake_follows_the_link_back_to_the_relay() {
        let start = Instant::now();
        let mesh_ip = |id| MeshIp::new(Ipv4Addr::new(100, 64, 0, id)).unwrap();
        let mut network = Network::new([1; 32], mesh_ip(1), 1, start);
        let key = MeshNode::new([2; 32], owner(), mesh_ip(2), 25).local_pubkey();
        network.add_peer(start, key, mesh_ip(2)).unwrap();
        let _ = network.poll(start);

        // The peer answers on a direct path.
        let [local, remote] = ["10.0.1.2:5000", "192.0.2.2:30001"].map(|a| a.parse().unwrap());
        let direct = Route::Direct { local, remote };
        let addresses = LocalAddresses {
            sockets: vec![local],
            announced: vec![],
        };
        let mut out = Vec::new();
        let link = &mut network.peers.get_mut(&key).unwrap().link;
        let hello = Message::Ping {
            token: 0,
            search: true,
            addresses: vec![remote],
        };
        link.on_message(start, Route::Relay, hello, &addresses, &mut out);
        link.poll(start, &addresses, &mut out);
        let token = out.iter().find_map(|(route, message)| match message {
            Message::Ping { token, .. } if *route == direct => Some(*token),
            _ => None,
        });
        let token = token.expect("the pair is probed");
        link.on_message(start, direct, Message::Pong { token }, &addresses, &mut out);
        network.send_messages(&key, vec![]);
        assert_eq!(network.peers[&key].applied, direct);

        // The service goes away, and then the direct path dies as well.
        network.set_relayed(start, &key, false);
        let link = &mut network.peers.get_mut(&key).unwrap().link;
        for second in 1..=10 {
            link.poll(start + second * TICK, &addresses, &mut out);
        }
        assert_eq!(link.online(), None);
        assert_eq!(link.route(), direct, "there is nothing better to try");

        // Only the service comes back.
        let later = start + 300 * TICK;
        let _ = network.poll(later);
        network.set_relayed(later, &key, true);
        let sent = network.poll(later);
        assert_eq!(sent.len(), 1, "a handshake at once");
        assert_eq!(sent[0].route, Route::Relay);
        assert!(frame::decode(&sent[0].bytes).is_some());
    }
}
