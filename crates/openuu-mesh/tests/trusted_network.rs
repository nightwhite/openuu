//! Two devices on a simulated internet with a clock the test controls.
//!
//! Each device sits behind its own router. A router hands out one public port
//! per socket, admits only addresses the device has recently written to, and
//! forgets everything after 25 quiet seconds, which is what the relay
//! measurements saw on a real home line. The relay forwards opaque frames.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use openuu_mesh::model::RouteKey;
use openuu_mesh::network::ConnectionRequest;
use openuu_mesh::stack::ConnectionId;
use openuu_mesh::{ActivePath, MeshIp, Network, Route, frame};

const MAPPING_LIFETIME: Duration = Duration::from_secs(25);
const DIRECT_DELAY: Duration = Duration::from_millis(10);
const RELAY_DELAY: Duration = Duration::from_millis(30);
const MS: Duration = Duration::from_millis(1);
const SECOND: Duration = Duration::from_secs(1);

const A: usize = 0;
const B: usize = 1;

struct Router {
    public: Ipv4Addr,
    port: u16,
    used: Option<Instant>,
    /// Where the device wrote to, and when.
    open: HashMap<SocketAddr, Instant>,
}

impl Router {
    fn new(public: [u8; 4]) -> Self {
        Self {
            public: public.into(),
            port: 30_000,
            used: None,
            open: HashMap::new(),
        }
    }

    fn fresh(now: Instant, at: Option<&Instant>) -> bool {
        at.is_some_and(|at| now - *at < MAPPING_LIFETIME)
    }

    fn outbound(&mut self, now: Instant, to: SocketAddr) -> SocketAddr {
        if !Self::fresh(now, self.used.as_ref()) {
            self.port += 1;
            self.open.clear();
        }
        self.used = Some(now);
        self.open.insert(to, now);
        (self.public, self.port).into()
    }

    fn admits(&self, now: Instant, to: SocketAddr, from: SocketAddr) -> bool {
        to == (self.public, self.port).into() && Self::fresh(now, self.open.get(&from))
    }
}

struct Device {
    network: Network,
    secret: [u8; 32],
    address: MeshIp,
    socket: SocketAddr,
    router: Router,
}

fn public_key(secret: [u8; 32]) -> [u8; 32] {
    boringtun::x25519::PublicKey::from(&boringtun::x25519::StaticSecret::from(secret)).to_bytes()
}

impl Device {
    fn new(now: Instant, id: u8) -> Self {
        let secret = [id; 32];
        let address = MeshIp::new([100, 64, 0, id].into()).unwrap();
        Self {
            network: Network::new(secret, address, u64::from(id), now),
            secret,
            address,
            socket: ([10, 0, id, 2], 5_000).into(),
            router: Router::new([192, 0, 2, id]),
        }
    }

    fn key(&self) -> [u8; 32] {
        public_key(self.secret)
    }

    /// What the host does with STUN: announce the socket and how it looks from
    /// outside.
    fn announce(&mut self, now: Instant) {
        let outside = self
            .router
            .outbound(now, "203.0.113.53:3478".parse().unwrap());
        self.network
            .set_addresses(now, vec![self.socket], vec![self.socket, outside]);
    }
}

struct Packet {
    arrives: Instant,
    to: usize,
    route: Route,
    bytes: Vec<u8>,
}

struct World {
    now: Instant,
    devices: [Device; 2],
    wire: Vec<Packet>,
    /// Whether UDP sent by each device passes, and up to which size.
    udp: [bool; 2],
    largest_udp: usize,
    /// Drop one of this many datagrams.
    loss: Option<u64>,
    random: u64,
    relayed: Vec<Vec<u8>>,
    direct_packets: usize,
    wakeups: usize,
}

impl World {
    fn new(udp: bool) -> Self {
        let now = Instant::now();
        let mut world = Self {
            now,
            devices: [Device::new(now, 1), Device::new(now, 2)],
            wire: Vec::new(),
            udp: [udp; 2],
            largest_udp: 1_500,
            loss: None,
            random: 1,
            relayed: Vec::new(),
            direct_packets: 0,
            wakeups: 0,
        };
        for device in &mut world.devices {
            device.announce(now);
        }
        world.introduce(A);
        world.introduce(B);
        world
    }

    /// A world where both devices already use the expected path.
    fn settled(path: ActivePath) -> Self {
        let mut world = Self::new(path == ActivePath::Direct);
        world.run(SECOND);
        world.assert_path(path);
        world
    }

    /// Tell `device` about the other one, as the service does.
    fn introduce(&mut self, device: usize) {
        let (key, address) = {
            let other = &self.devices[1 - device];
            (other.key(), other.address)
        };
        self.devices[device]
            .network
            .add_peer(self.now, key, address)
            .unwrap();
    }

    fn path(&self, device: usize) -> Option<ActivePath> {
        let peer = self.devices[1 - device].key();
        self.devices[device]
            .network
            .reachability(&peer)
            .map(|reachability| reachability.path)
    }

    fn assert_path(&self, path: ActivePath) {
        assert_eq!([self.path(A), self.path(B)], [Some(path); 2]);
    }

    fn dropped(&mut self) -> bool {
        // xorshift, so that every run sees the same losses.
        self.random ^= self.random << 13;
        self.random ^= self.random >> 7;
        self.random ^= self.random << 17;
        self.loss.is_some_and(|n| self.random.is_multiple_of(n))
    }

    fn send(&mut self, from: usize) {
        for transmit in self.devices[from].network.poll(self.now) {
            let lost = self.dropped();
            match transmit.route {
                Route::Relay => {
                    let (target, payload) = frame::decode(&transmit.bytes).expect("relay frame");
                    self.relayed.push(transmit.bytes.clone());
                    let to = 1 - from;
                    if target == RouteKey::from_mesh_pubkey(&self.devices[to].key()) && !lost {
                        self.wire.push(Packet {
                            arrives: self.now + RELAY_DELAY,
                            to,
                            route: Route::Relay,
                            bytes: payload.to_vec(),
                        });
                    }
                }
                Route::Direct { local, remote } => {
                    assert_eq!(
                        local, self.devices[from].socket,
                        "sent from a closed socket"
                    );
                    let source = self.devices[from].router.outbound(self.now, remote);
                    let to = 1 - from;
                    let target = &self.devices[to];
                    if self.udp[from]
                        && transmit.bytes.len() <= self.largest_udp
                        && !lost
                        && target.router.admits(self.now, remote, source)
                    {
                        self.direct_packets += 1;
                        self.wire.push(Packet {
                            arrives: self.now + DIRECT_DELAY,
                            to,
                            route: Route::Direct {
                                local: target.socket,
                                remote: source,
                            },
                            bytes: transmit.bytes,
                        });
                    }
                }
            }
        }
    }

    fn run(&mut self, duration: Duration) {
        let end = self.now + duration;
        loop {
            self.send(A);
            self.send(B);
            let now = self.now;
            let next = self
                .devices
                .iter_mut()
                .filter_map(|device| device.network.deadline(now))
                .chain(self.wire.iter().map(|packet| packet.arrives))
                .min()
                .unwrap()
                .max(now + MS);
            if next > end {
                self.now = end;
                return;
            }
            self.now = next;
            self.wakeups += 1;
            let mut arrived = Vec::new();
            self.wire.retain_mut(|packet| {
                let due = packet.arrives <= next;
                if due {
                    arrived.push((packet.to, packet.route, std::mem::take(&mut packet.bytes)));
                }
                !due
            });
            for (to, route, bytes) in arrived {
                self.devices[to].network.receive(next, route, &bytes);
            }
        }
    }

    /// Run until `done` returns a value, checking every few milliseconds.
    fn wait<T>(&mut self, limit: Duration, mut done: impl FnMut(&mut Self) -> Option<T>) -> T {
        let end = self.now + limit;
        loop {
            if let Some(value) = done(self) {
                return value;
            }
            assert!(self.now < end, "nothing happened within {limit:?}");
            self.run(5 * MS);
        }
    }

    fn request(&mut self, from: usize, port: u16) -> (ConnectionId, ConnectionRequest) {
        let peer = self.devices[1 - from].key();
        let caller = self.devices[from].network.connect(&peer, port).unwrap();
        let request = self.wait(SECOND, |w| w.devices[1 - from].network.next_request());
        assert_eq!(request.peer, self.devices[from].key());
        assert_eq!(request.port, port);
        (caller, request)
    }

    /// Open a connection and return its handle on `from` and on the other side.
    fn connect(&mut self, from: usize, port: u16) -> (ConnectionId, ConnectionId) {
        let (caller, request) = self.request(from, port);
        let now = self.now;
        assert!(self.devices[1 - from].network.accept(now, request.id));
        for (device, id) in [(from, caller), (1 - from, request.id)] {
            self.wait(SECOND, |w| w.opened(device, id).map(Result::unwrap));
        }
        (caller, request.id)
    }

    fn opened(&mut self, device: usize, id: ConnectionId) -> Option<Result<(), ErrorKind>> {
        ready(self.devices[device].network.poll_open(id, &mut context()))
    }

    fn read(&mut self, device: usize, id: ConnectionId) -> Option<Result<Vec<u8>, ErrorKind>> {
        let mut buf = vec![0; 64 * 1024];
        let read = self.devices[device]
            .network
            .poll_read(id, &mut context(), &mut buf);
        ready(read).map(|read| {
            read.map(|len| {
                buf.truncate(len);
                buf
            })
        })
    }

    fn write(
        &mut self,
        device: usize,
        id: ConnectionId,
        data: &[u8],
    ) -> Option<Result<usize, ErrorKind>> {
        ready(
            self.devices[device]
                .network
                .poll_write(id, &mut context(), data),
        )
    }

    /// Send `len` bytes and check every one of them on arrival. Returns the
    /// longest time without progress.
    fn transfer(
        &mut self,
        from: (usize, ConnectionId),
        to: ConnectionId,
        len: usize,
        mut at_half: impl FnMut(&mut Self),
    ) -> Duration {
        let data: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
        let (mut written, mut read) = (0, 0);
        let (mut progress, mut longest) = (self.now, Duration::ZERO);
        let mut halfway = false;
        while read < len {
            while written < len
                && let Some(sent) = self.write(from.0, from.1, &data[written..])
            {
                written += sent.unwrap();
            }
            while let Some(received) = self.read(1 - from.0, to) {
                let received = received.unwrap();
                assert!(!received.is_empty(), "closed after {read} of {len} bytes");
                assert!(received == data[read..read + received.len()]);
                read += received.len();
                progress = self.now;
            }
            if !halfway && read >= len / 2 {
                halfway = true;
                at_half(self);
            }
            longest = longest.max(self.now - progress);
            assert!(longest < 30 * SECOND, "stalled at {read} of {len} bytes");
            self.run(5 * MS);
        }
        longest
    }

    /// Move a device to another network with a new local address.
    fn move_to(&mut self, device: usize, socket: SocketAddr, public: [u8; 4]) {
        let now = self.now;
        let device = &mut self.devices[device];
        device.socket = socket;
        device.router = Router::new(public);
        device.announce(now);
    }
}

fn context() -> Context<'static> {
    Context::from_waker(Waker::noop())
}

fn ready<T>(poll: Poll<std::io::Result<T>>) -> Option<Result<T, ErrorKind>> {
    match poll {
        Poll::Ready(result) => Some(result.map_err(|error| error.kind())),
        Poll::Pending => None,
    }
}

#[test]
fn devices_behind_separate_routers_connect_directly_in_both_directions() {
    let mut world = World::settled(ActivePath::Direct);
    let relayed = world.relayed.len();
    for from in [A, B] {
        let (caller, callee) = world.connect(from, 22);
        world.transfer((from, caller), callee, 300_000, |_| {});
        world.transfer((1 - from, callee), caller, 300_000, |_| {});
    }
    world.assert_path(ActivePath::Direct);
    assert_eq!(world.relayed.len(), relayed, "the relay carried nothing");
}

#[test]
fn blocked_udp_uses_the_relay_which_sees_only_ciphertext() {
    const MARKER: &[u8] = b"PLAINTEXT-MARKER-0123456789";
    let mut world = World::settled(ActivePath::Relay);
    for from in [A, B] {
        let (caller, callee) = world.connect(from, 8080);
        world.transfer((from, caller), callee, 100_000, |_| {});
        world.write(from, caller, MARKER).unwrap().unwrap();
        let read = world.wait(SECOND, |w| w.read(1 - from, callee));
        assert_eq!(read.unwrap(), MARKER);
    }
    world.assert_path(ActivePath::Relay);
    assert_eq!(world.direct_packets, 0);
    assert!(
        !world
            .relayed
            .iter()
            .any(|frame| frame.windows(MARKER.len()).any(|bytes| bytes == MARKER))
    );
}

#[test]
fn an_open_connection_moves_to_the_relay_within_eight_seconds() {
    // The path is checked every two seconds. Cut it at every point in between.
    for phase in 0..8 {
        let mut world = World::settled(ActivePath::Direct);
        world.run(phase * 250 * MS);
        let (caller, callee) = world.connect(A, 445);
        let outage = world.transfer((A, caller), callee, 2_000_000, |w| {
            w.assert_path(ActivePath::Direct);
            w.udp = [false; 2];
        });
        assert!(outage > SECOND, "the path was not interrupted");
        assert!(outage <= 8 * SECOND, "phase {phase}: {outage:?}");
        world.assert_path(ActivePath::Relay);
    }
}

#[test]
fn a_path_that_fails_in_one_direction_is_given_up_by_both_sides() {
    for broken in [A, B] {
        let mut world = World::settled(ActivePath::Direct);
        let (caller, callee) = world.connect(A, 445);
        let outage = world.transfer((A, caller), callee, 2_000_000, |w| w.udp[broken] = false);
        assert!(outage <= 16 * SECOND, "{outage:?}");
        world.run(5 * SECOND);
        world.assert_path(ActivePath::Relay);
    }
}

#[test]
fn a_direct_path_comes_back_after_a_long_outage() {
    let mut world = World::settled(ActivePath::Direct);
    let (caller, callee) = world.connect(A, 445);
    world.udp = [false; 2];
    // Long enough for the search to slow down and for the routers to forget.
    world.run(180 * SECOND);
    world.assert_path(ActivePath::Relay);
    world.udp = [true; 2];
    for device in &mut world.devices {
        device.announce(world.now);
    }
    world.run(5 * SECOND);
    world.assert_path(ActivePath::Direct);
    world.transfer((B, callee), caller, 200_000, |_| {});
}

#[test]
fn a_path_that_drops_large_packets_is_never_chosen() {
    let mut world = World::settled(ActivePath::Relay);
    world.udp = [true; 2];
    world.largest_udp = 1_300;
    world.run(30 * SECOND);
    world.assert_path(ActivePath::Relay);
    let (caller, callee) = world.connect(A, 445);
    world.transfer((A, caller), callee, 100_000, |_| {});
}

#[test]
fn both_sides_can_connect_at_once_after_sixty_idle_seconds() {
    for path in [ActivePath::Direct, ActivePath::Relay] {
        let mut world = World::settled(path);
        let (caller, callee) = world.connect(A, 22);
        let relayed = world.relayed.len();
        world.wakeups = 0;
        world.run(60 * SECOND);
        // One tick per second and device, one ping round trip every 10 s.
        assert!(world.wakeups < 200, "woke {} times", world.wakeups);
        world.assert_path(path);
        for from in [B, A] {
            let started = world.now;
            world.connect(from, 80);
            assert!(world.now - started < 200 * MS, "{path:?}");
        }
        // The connection that was open all along still works both ways.
        world.transfer((B, callee), caller, 10_000, |_| {});
        world.transfer((A, caller), callee, 10_000, |_| {});
        if path == ActivePath::Direct {
            assert_eq!(world.relayed.len(), relayed);
        }
    }
}

#[test]
fn the_simulated_router_forgets_quiet_mappings() {
    // Without this property the idle test above would prove nothing.
    let now = Instant::now();
    let peer = "192.0.2.9:4000".parse().unwrap();
    let mut router = Router::new([192, 0, 2, 1]);
    let public = router.outbound(now, peer);
    assert!(router.admits(now + 24 * SECOND, public, peer));
    assert!(!router.admits(now + 25 * SECOND, public, peer));
    assert!(!router.admits(now, public, "192.0.2.9:4001".parse().unwrap()));
    assert_ne!(router.outbound(now + 25 * SECOND, peer), public);
}

#[test]
fn an_open_connection_survives_a_change_of_network() {
    let mut world = World::settled(ActivePath::Direct);
    let (caller, callee) = world.connect(B, 22);
    let outage = world.transfer((A, callee), caller, 1_000_000, |w| {
        w.move_to(A, "10.9.0.2:6000".parse().unwrap(), [198, 51, 100, 7]);
    });
    assert!(outage <= 8 * SECOND, "{outage:?}");
    world.run(5 * SECOND);
    world.assert_path(ActivePath::Direct);

    // The same local address behind another router, as after waking up in a
    // different home that also uses 192.168.1.x.
    let socket = world.devices[B].socket;
    let outage = world.transfer((B, caller), callee, 1_000_000, |w| {
        w.devices[B].network.network_changed(w.now);
        w.move_to(B, socket, [198, 51, 100, 8]);
    });
    assert!(outage <= 8 * SECOND, "{outage:?}");
    world.run(5 * SECOND);
    world.assert_path(ActivePath::Direct);
}

#[test]
fn an_additional_socket_does_not_disturb_a_direct_path() {
    let mut world = World::settled(ActivePath::Direct);
    let relayed = world.relayed.len();
    let socket = world.devices[A].socket;
    // Starting a VPN, for example, adds an interface.
    let sockets = vec![socket, "10.99.0.2:5000".parse().unwrap()];
    let now = world.now;
    world.devices[A]
        .network
        .set_addresses(now, sockets.clone(), sockets);
    world.run(5 * SECOND);
    world.assert_path(ActivePath::Direct);
    assert_eq!(world.relayed.len(), relayed, "the relay carried nothing");
}

#[test]
fn a_direct_path_outlives_the_relay() {
    let mut world = World::settled(ActivePath::Direct);
    let (caller, callee) = world.connect(A, 22);
    for device in [A, B] {
        let (now, peer) = (world.now, world.devices[1 - device].key());
        world.devices[device].network.set_relayed(now, &peer, false);
    }
    world.run(30 * SECOND);
    world.assert_path(ActivePath::Direct);
    world.transfer((A, caller), callee, 100_000, |_| {});

    // A peer that disappears from the service is checked right away.
    let (now, peer) = (world.now, world.devices[B].key());
    world.devices[A].network.set_relayed(now, &peer, true);
    world.run(5 * SECOND);
    world.udp = [false; 2];
    let now = world.now;
    world.devices[A].network.set_relayed(now, &peer, false);
    world.run(4 * SECOND);
    assert_eq!(world.path(A), None);

    // Without either path the peer is offline, not merely slow.
    world.run(20 * SECOND);
    assert_eq!([world.path(A), world.path(B)], [None; 2]);
}

#[test]
fn removing_a_device_ends_its_connections_immediately() {
    for path in [ActivePath::Direct, ActivePath::Relay] {
        let mut world = World::settled(path);
        let (keep_busy, sink) = world.connect(B, 22);
        let (outbound, _) = world.connect(A, 80);
        let (_, waiting) = world.request(B, 443);
        world.write(B, keep_busy, &[7; 50_000]).unwrap().unwrap();
        world.run(5 * MS);

        let (now, revoked) = (world.now, world.devices[B].key());
        world.devices[A].network.remove_peer(now, &revoked);
        // No time has passed and nothing has been sent yet.
        for id in [sink, outbound] {
            assert_eq!(world.read(A, id), Some(Err(ErrorKind::ConnectionReset)));
            assert_eq!(
                world.write(A, id, b"x"),
                Some(Err(ErrorKind::ConnectionReset))
            );
        }
        assert!(!world.devices[A].network.accept(now, waiting.id));
        assert!(world.devices[A].network.connect(&revoked, 80).is_err());

        // The other side learns of it instead of hanging.
        let error = world.wait(SECOND, |w| w.read(B, keep_busy));
        assert_eq!(error, Err(ErrorKind::ConnectionReset));

        // Whatever the removed device still tries is neither delivered nor
        // answered.
        let peer = world.devices[A].key();
        world.devices[B].network.connect(&peer, 22).unwrap();
        for _ in 0..200 {
            assert!(world.devices[A].network.poll(world.now).is_empty());
            world.run(100 * MS);
            assert_eq!(world.devices[A].network.next_request(), None);
        }
        assert_eq!(world.path(B), None);
    }
}

#[test]
fn a_port_looks_closed_until_the_owner_lets_the_caller_in() {
    let mut world = World::settled(ActivePath::Direct);
    let (caller, request) = world.request(A, 5432);
    // Undecided for longer than the caller's first retries.
    world.run(4 * SECOND);
    assert_eq!(world.opened(A, caller), None);
    assert_eq!(world.devices[B].network.next_request(), None);
    let now = world.now;
    world.devices[B].network.refuse(now, request.id);
    let refused = world.wait(SECOND, |w| w.opened(A, caller));
    assert_eq!(refused, Err(ErrorKind::ConnectionRefused));
}

#[test]
fn both_sides_can_use_a_connection_before_it_is_open() {
    let mut world = World::settled(ActivePath::Relay);
    let (caller, request) = world.request(A, 22);
    let now = world.now;
    assert!(world.devices[B].network.accept(now, request.id));
    for (device, id) in [(A, caller), (B, request.id)] {
        assert_eq!(world.read(device, id), None);
        assert_eq!(world.write(device, id, b"early"), None);
    }
    world.transfer((B, request.id), caller, 10_000, |_| {});
    world.transfer((A, caller), request.id, 10_000, |_| {});
}

#[test]
fn changed_rules_reset_only_what_they_forbid() {
    let mut world = World::settled(ActivePath::Direct);
    let (ssh, ssh_here) = world.connect(B, 22);
    let (web, web_here) = world.connect(B, 80);
    let (outbound, outbound_there) = world.connect(A, 80);
    world.devices[A]
        .network
        .restrict_inbound(|_, port| port == 22);
    assert_eq!(
        world.read(A, web_here),
        Some(Err(ErrorKind::ConnectionReset))
    );
    let error = world.wait(SECOND, |w| w.read(B, web));
    assert_eq!(error, Err(ErrorKind::ConnectionReset));
    world.transfer((B, ssh), ssh_here, 10_000, |_| {});
    world.transfer((B, outbound_there), outbound, 10_000, |_| {});
}

#[test]
fn a_restarted_device_is_reachable_again_and_old_connections_end() {
    let mut world = World::settled(ActivePath::Direct);
    let (caller, _) = world.connect(A, 22);
    let restarted = Device {
        network: Network::new(
            world.devices[B].secret,
            world.devices[B].address,
            99,
            world.now,
        ),
        ..Device::new(world.now, 2)
    };
    world.devices[B] = restarted;
    world.devices[B].announce(world.now);
    world.introduce(B);
    world.run(SECOND);
    world.write(A, caller, b"still there?").unwrap().unwrap();
    let error = world.wait(10 * SECOND, |w| w.read(A, caller));
    assert_eq!(error, Err(ErrorKind::ConnectionReset));
    for from in [A, B] {
        let (caller, callee) = world.connect(from, 22);
        world.transfer((from, caller), callee, 10_000, |_| {});
    }
}

#[test]
fn a_lossy_link_still_delivers_every_byte_and_closes_cleanly() {
    let mut world = World::settled(ActivePath::Direct);
    world.loss = Some(50);
    let (caller, callee) = world.connect(A, 445);
    world.transfer((A, caller), callee, 1_000_000, |_| {});
    // Data written right before closing arrives before the end does.
    world.write(A, caller, b"last words").unwrap().unwrap();
    world.devices[A].network.shutdown(caller);
    let last = world.wait(10 * SECOND, |w| w.read(B, callee));
    assert_eq!(last.unwrap(), b"last words");
    let end = world.wait(10 * SECOND, |w| w.read(B, callee));
    assert_eq!(end.unwrap(), b"");
    // The other direction stays open until it is closed as well.
    world.transfer((B, callee), caller, 10_000, |_| {});
    world.devices[B].network.shutdown(callee);
    let end = world.wait(10 * SECOND, |w| w.read(A, caller));
    assert_eq!(end.unwrap(), b"");
}

#[test]
fn a_stranger_gets_no_answer() {
    let mut world = World::settled(ActivePath::Direct);
    // It knows everything the service knows, including A's public key.
    let mut stranger = Device::new(world.now, 9);
    let (key, address) = (world.devices[A].key(), world.devices[A].address);
    stranger.network.add_peer(world.now, key, address).unwrap();
    let hello = stranger.network.poll(world.now);
    assert!(!hello.is_empty());
    let from_stranger = Route::Direct {
        local: world.devices[A].socket,
        remote: "192.0.2.9:4000".parse().unwrap(),
    };
    let _ = world.devices[A].network.poll(world.now);
    for transmit in hello {
        let (_, datagram) = frame::decode(&transmit.bytes).unwrap();
        for route in [Route::Relay, from_stranger] {
            world.devices[A].network.receive(world.now, route, datagram);
        }
    }
    assert!(world.devices[A].network.poll(world.now).is_empty());
    assert_eq!(world.devices[A].network.next_request(), None);
    world.assert_path(ActivePath::Direct);
}
