//! Automatic path selection for one peer.
//!
//! The relay works from the start, so traffic never waits for hole punching. A
//! direct path takes over only after a full-size probe has made the round trip
//! between exactly those two sockets, and the relay takes over again as soon as
//! the direct path stops answering.
//!
//! All messages travel inside the encrypted tunnel. The service therefore never
//! learns which addresses the devices tell each other.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};

/// Most addresses one device announces.
pub const MAX_ADDRESSES: usize = 16;

/// Home routers have been seen to forget a quiet UDP mapping after 25 s.
const PING_IDLE: Duration = Duration::from_secs(10);
/// While payload flows, a dead path has to be noticed quickly.
const PING_BUSY: Duration = Duration::from_secs(2);
const PING_RETRY: Duration = Duration::from_secs(1);
/// A path is dead if nothing at all arrived for this long after a ping.
const SILENT: Duration = Duration::from_secs(3);
/// A direct path is dead if a ping goes unanswered for this long, even though
/// other packets arrive. Then only one direction works.
const UNANSWERED: Duration = Duration::from_secs(5);
/// Pauses between attempts to find a direct path. The last one repeats.
const ROUNDS_MS: [u64; 8] = [500, 1_000, 2_000, 4_000, 8_000, 16_000, 32_000, 60_000];
/// Pairs of addresses probed at once. If there are more, they take turns.
const MAX_PAIRS: usize = 32;
/// Unanswered pings expire after [`UNANSWERED`], so this also limits how many
/// a peer can provoke per second.
const MAX_PINGS: usize = 4 * MAX_PAIRS;
/// A peer can ask for a round of probes or make this side start over, but not
/// more often than this.
const PUNCH_PAUSE: Duration = Duration::from_millis(250);

/// How a datagram travels between two devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Route {
    /// Through the service, which sees only ciphertext.
    Relay,
    /// Between one local and one remote UDP socket.
    Direct {
        local: SocketAddr,
        remote: SocketAddr,
    },
}

impl Route {
    pub fn is_direct(&self) -> bool {
        matches!(self, Self::Direct { .. })
    }
}

/// What this device can currently use and tell its peers.
#[derive(Debug, Clone, Default)]
pub(crate) struct LocalAddresses {
    /// Addresses of the open UDP sockets.
    pub sockets: Vec<SocketAddr>,
    /// Where peers may reach them, including addresses seen from outside.
    pub announced: Vec<SocketAddr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Message {
    Ping {
        token: u64,
        /// The sender is looking for a direct path right now. Probing back at
        /// the same moment opens both routers.
        search: bool,
        addresses: Vec<SocketAddr>,
    },
    Pong {
        token: u64,
    },
}

const PING: u8 = 1;
const PONG: u8 = 2;

impl Message {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::Pong { token } => [&[PONG][..], &token.to_be_bytes()].concat(),
            Self::Ping {
                token,
                search,
                addresses,
            } => {
                let mut out = [&[PING][..], &token.to_be_bytes()].concat();
                out.push(u8::from(*search));
                let addresses = &addresses[..addresses.len().min(MAX_ADDRESSES)];
                out.push(addresses.len() as u8);
                for address in addresses {
                    match address.ip() {
                        IpAddr::V4(ip) => {
                            out.push(4);
                            out.extend(ip.octets());
                        }
                        IpAddr::V6(ip) => {
                            out.push(6);
                            out.extend(ip.octets());
                        }
                    }
                    out.extend(address.port().to_be_bytes());
                }
                out
            }
        }
    }

    /// Bytes after the message are padding.
    pub fn decode(mut input: &[u8]) -> Option<Self> {
        fn take<const N: usize>(input: &mut &[u8]) -> Option<[u8; N]> {
            let (head, rest) = input.split_first_chunk()?;
            *input = rest;
            Some(*head)
        }
        let input = &mut input;
        let [kind] = take(input)?;
        let token = u64::from_be_bytes(take(input)?);
        match kind {
            PONG => Some(Self::Pong { token }),
            PING => {
                let [search, count] = take(input)?;
                if usize::from(count) > MAX_ADDRESSES {
                    return None;
                }
                let mut addresses = Vec::with_capacity(count.into());
                for _ in 0..count {
                    let ip = match take(input)? {
                        [4] => IpAddr::from(take::<4>(input)?),
                        [6] => IpAddr::from(take::<16>(input)?),
                        _ => return None,
                    };
                    addresses.push(SocketAddr::new(ip, u16::from_be_bytes(take(input)?)));
                }
                Some(Self::Ping {
                    token,
                    search: search != 0,
                    addresses,
                })
            }
            _ => None,
        }
    }
}

struct Ping {
    token: u64,
    route: Route,
    sent: Instant,
}

pub(crate) struct Link {
    /// The service can reach the peer right now.
    relayed: bool,
    route: Route,
    /// The peer has answered on `route` since it was chosen.
    confirmed: bool,
    rtt: Duration,
    /// Last authenticated packet on `route`.
    heard: Option<Instant>,
    /// When the oldest ping without an answer left on `route`.
    unanswered: Option<Instant>,
    last_ping: Option<Instant>,
    /// Payload has flowed since the last ping.
    busy: bool,
    pings: Vec<Ping>,
    next_token: u64,
    /// Where the peer says it can be reached.
    remotes: Vec<SocketAddr>,
    round: usize,
    next_round: Option<Instant>,
    last_round: Option<Instant>,
    /// When to probe all pairs next.
    next_punch: Option<Instant>,
    last_punch: Option<Instant>,
    /// Where the next round continues in the list of pairs.
    next_pair: usize,
}

type Outbox = Vec<(Route, Message)>;

impl Link {
    pub fn new(now: Instant) -> Self {
        Self {
            relayed: true,
            route: Route::Relay,
            confirmed: false,
            rtt: Duration::ZERO,
            heard: None,
            unanswered: None,
            last_ping: None,
            busy: false,
            pings: Vec::new(),
            next_token: 0,
            remotes: Vec::new(),
            round: 0,
            next_round: Some(now),
            last_round: None,
            next_punch: None,
            last_punch: None,
            next_pair: 0,
        }
    }

    pub fn route(&self) -> Route {
        self.route
    }

    /// The route and round trip in use, once the peer has answered on it.
    pub fn online(&self) -> Option<(Route, Duration)> {
        self.confirmed.then_some((self.route, self.rtt))
    }

    /// Whether there is any way to the peer worth trying.
    pub fn can_send(&self) -> bool {
        self.relayed || self.route.is_direct()
    }

    fn has_direct(&self) -> bool {
        self.confirmed && self.route.is_direct()
    }

    /// Both sides start over with the most likely pairs, so that their probes
    /// meet.
    fn search(&mut self, now: Instant) {
        self.round = 0;
        self.next_round = Some(not_before(self.last_round, now));
        self.next_pair = 0;
    }

    fn use_route(&mut self, route: Route) {
        self.route = route;
        self.confirmed = false;
        self.heard = None;
        self.unanswered = None;
        self.last_ping = None;
    }

    /// The service gained or lost its connection to the peer. Returns whether
    /// that is news.
    pub fn set_relayed(&mut self, now: Instant, relayed: bool) -> bool {
        if self.relayed == relayed {
            return false;
        }
        self.relayed = relayed;
        if self.has_direct() {
            // The peer may be gone. Find out now, not when the next ping is due.
            self.last_ping = None;
        } else {
            self.use_route(Route::Relay);
            self.search(now);
        }
        true
    }

    /// This device is on a different network, so no direct path can be trusted.
    pub fn on_moved(&mut self, now: Instant) {
        self.use_route(Route::Relay);
        self.search(now);
    }

    /// Peers can reach this device at different addresses than before.
    pub fn on_new_addresses(&mut self, now: Instant) {
        // The next ping carries them.
        self.last_ping = None;
        if !self.has_direct() {
            self.search(now);
        }
    }

    pub fn on_payload(&mut self) {
        self.busy = true;
    }

    /// An authenticated packet of any kind arrived.
    pub fn on_heard(&mut self, now: Instant, route: Route) {
        if route == self.route {
            self.heard = Some(now);
        }
    }

    pub fn on_message(
        &mut self,
        now: Instant,
        route: Route,
        message: Message,
        local: &LocalAddresses,
        out: &mut Outbox,
    ) {
        match message {
            Message::Ping {
                token,
                search,
                mut addresses,
            } => {
                out.push((route, Message::Pong { token }));
                let mut seen = HashSet::new();
                addresses.retain(|address| plausible(*address) && seen.insert(*address));
                let direct = self.has_direct();
                if self.remotes != addresses {
                    self.remotes = addresses;
                    if !direct {
                        self.search(now);
                    }
                }
                if search {
                    self.want_punch(now);
                    if direct && self.unanswered.is_none() {
                        // The peer has lost the path this side still relies on.
                        self.last_ping = None;
                    }
                }
                // The peer got through on this pair, so its router is open now.
                // An earlier ping may have arrived too early and been dropped.
                if !direct && route.is_direct() {
                    self.probe(now, route, local, out);
                }
            }
            Message::Pong { token } => {
                let Some(index) = self
                    .pings
                    .iter()
                    .position(|ping| ping.token == token && ping.route == route)
                else {
                    return;
                };
                let sent = self.pings.swap_remove(index).sent;
                if route != self.route {
                    if self.has_direct() || !route.is_direct() {
                        return;
                    }
                    self.use_route(route);
                    self.last_ping = Some(sent);
                }
                self.confirmed = true;
                self.heard = Some(now);
                self.unanswered = None;
                self.rtt = now - sent;
                if route.is_direct() {
                    self.next_round = None;
                }
            }
        }
    }

    pub fn poll(&mut self, now: Instant, local: &LocalAddresses, out: &mut Outbox) {
        self.pings.retain(|ping| now - ping.sent < UNANSWERED);
        if let Some(since) = self.unanswered {
            let waited = now - since;
            let silent = self.heard.is_none_or(|heard| heard < since);
            if (silent && waited >= SILENT) || (self.route.is_direct() && waited >= UNANSWERED) {
                self.on_lost(now);
            }
        }
        if self.ping_at(now).is_some_and(|at| at <= now) {
            self.ping(now, self.route, false, local, out);
        }
        if self.next_round.is_some_and(|at| at <= now) {
            let pause = ROUNDS_MS[self.round.min(ROUNDS_MS.len() - 1)];
            self.round += 1;
            self.last_round = Some(now);
            self.next_round = Some(now + Duration::from_millis(pause));
            if self.relayed {
                self.ping(now, Route::Relay, true, local, out);
            }
            self.want_punch(now);
        }
        if self.next_punch.is_some_and(|at| at <= now) {
            self.next_punch = None;
            self.punch(now, local, out);
        }
    }

    pub fn deadline(&self, now: Instant) -> Option<Instant> {
        [self.ping_at(now), self.next_round, self.next_punch]
            .into_iter()
            .flatten()
            .min()
    }

    fn on_lost(&mut self, now: Instant) {
        self.confirmed = false;
        self.unanswered = None;
        if self.route.is_direct() {
            if self.relayed {
                self.use_route(Route::Relay);
            }
            self.search(now);
        }
    }

    /// When the next ping on the current route is due.
    fn ping_at(&self, now: Instant) -> Option<Instant> {
        if !self.can_send() {
            return None;
        }
        let pause = if self.unanswered.is_some() || (self.relayed && !self.confirmed) {
            PING_RETRY
        } else if self.busy {
            PING_BUSY
        } else {
            PING_IDLE
        };
        Some(self.last_ping.map_or(now, |last| last + pause))
    }

    fn ping(
        &mut self,
        now: Instant,
        route: Route,
        search: bool,
        local: &LocalAddresses,
        out: &mut Outbox,
    ) {
        let token = self.next_token;
        self.next_token += 1;
        self.pings.push(Ping {
            token,
            route,
            sent: now,
        });
        if route == self.route {
            self.last_ping = Some(now);
            self.busy = false;
            self.unanswered.get_or_insert(now);
        }
        out.push((
            route,
            Message::Ping {
                token,
                search,
                addresses: local.announced.clone(),
            },
        ));
    }

    /// Find out whether a pair of sockets works. A peer can provoke this, so
    /// there is a limit, even for the pair in use.
    fn probe(&mut self, now: Instant, route: Route, local: &LocalAddresses, out: &mut Outbox) {
        if self.pings.len() < MAX_PINGS {
            self.ping(now, route, false, local, out);
        }
    }

    /// Probe as soon as the pause since the last time is over. Skipping the
    /// probes instead would lose the ones for an address that just arrived.
    fn want_punch(&mut self, now: Instant) {
        self.next_punch = Some(not_before(self.last_punch, now));
    }

    /// Probe pairs of sockets that could reach each other.
    fn punch(&mut self, now: Instant, local: &LocalAddresses, out: &mut Outbox) {
        let pairs: Vec<Route> = self
            .remotes
            .iter()
            .flat_map(|remote| {
                local.sockets.iter().filter_map(move |socket| {
                    (socket.is_ipv4() == remote.is_ipv4()
                        && socket.ip().is_loopback() == remote.ip().is_loopback())
                    .then_some(Route::Direct {
                        local: *socket,
                        remote: *remote,
                    })
                })
            })
            .collect();
        if pairs.is_empty() {
            return;
        }
        self.last_punch = Some(now);
        for _ in 0..pairs.len().min(MAX_PAIRS) {
            let route = pairs[self.next_pair % pairs.len()];
            self.next_pair = (self.next_pair + 1) % pairs.len();
            self.probe(now, route, local, out);
        }
    }
}

/// Now, unless the last time was less than a pause ago.
fn not_before(last: Option<Instant>, now: Instant) -> Instant {
    last.map_or(now, |last| now.max(last + PUNCH_PAUSE))
}

/// Reject addresses that can never be one device's UDP socket. A peer must not
/// be able to turn this device into a source of broadcasts.
fn plausible(address: SocketAddr) -> bool {
    address.port() != 0
        && match address.ip() {
            IpAddr::V4(ip) => {
                ip != Ipv4Addr::BROADCAST && !ip.is_unspecified() && !ip.is_multicast()
            }
            IpAddr::V6(ip) => ip != Ipv6Addr::UNSPECIFIED && !ip.is_multicast(),
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(text: &str) -> SocketAddr {
        text.parse().unwrap()
    }

    #[test]
    fn messages_round_trip_and_ignore_padding() {
        for message in [
            Message::Pong { token: u64::MAX },
            Message::Ping {
                token: 7,
                search: true,
                addresses: vec![],
            },
            Message::Ping {
                token: 0,
                search: false,
                addresses: vec![addr("192.0.2.1:5000"), addr("[2001:db8::1]:65535")],
            },
        ] {
            let mut bytes = message.encode();
            assert_eq!(Message::decode(&bytes), Some(message.clone()));
            bytes.resize(1_000, 0);
            assert_eq!(Message::decode(&bytes), Some(message));
        }
    }

    #[test]
    fn malformed_messages_are_ignored() {
        let ping = Message::Ping {
            token: 1,
            search: false,
            addresses: vec![addr("192.0.2.1:5000")],
        }
        .encode();
        for len in 0..ping.len() {
            assert_eq!(Message::decode(&ping[..len]), None, "{len}");
        }
        let mut unknown = ping.clone();
        unknown[0] = 9;
        assert_eq!(Message::decode(&unknown), None);
        let mut too_many = ping.clone();
        too_many[10] = MAX_ADDRESSES as u8 + 1;
        too_many.resize(1_000, 4);
        assert_eq!(Message::decode(&too_many), None);
    }

    #[test]
    fn a_peer_cannot_aim_probes_at_groups_or_flood_an_address() {
        let now = Instant::now();
        let local = LocalAddresses {
            sockets: vec![addr("198.51.100.1:4000")],
            announced: vec![],
        };
        let ask = |link: &mut Link, now, token| {
            let mut out = Vec::new();
            link.on_message(
                now,
                Route::Relay,
                Message::Ping {
                    token,
                    search: true,
                    addresses: vec![
                        addr("255.255.255.255:9"),
                        addr("224.0.0.251:5353"),
                        addr("0.0.0.0:9"),
                        addr("192.0.2.1:0"),
                        addr("127.0.0.1:9"),
                        addr("[2001:db8::1]:9"),
                        addr("192.0.2.1:5000"),
                    ],
                },
                &local,
                &mut out,
            );
            link.poll(now, &local, &mut out);
            out.into_iter()
                .filter(|(route, _)| route.is_direct())
                .map(|(route, _)| route)
                .collect::<Vec<_>>()
        };
        let mut link = Link::new(now);
        assert_eq!(
            ask(&mut link, now, 1),
            [Route::Direct {
                local: local.sockets[0],
                remote: addr("192.0.2.1:5000"),
            }]
        );
        assert_eq!(ask(&mut link, now, 2), []);
        // The second round was postponed, not forgotten.
        let mut out = Vec::new();
        link.poll(now + PUNCH_PAUSE, &local, &mut out);
        assert!(out.iter().any(|(route, _)| route.is_direct()));
        assert_eq!(ask(&mut link, now + PUNCH_PAUSE, 3), []);

        // Neither can it by sending pings from ever new addresses.
        let mut provoked = Vec::new();
        for port in 1..=1_000 {
            let route = Route::Direct {
                local: local.sockets[0],
                remote: SocketAddr::new([192, 0, 2, 1].into(), port),
            };
            let ping = Message::Ping {
                token: 0,
                search: false,
                addresses: vec![],
            };
            link.on_message(now, route, ping, &local, &mut provoked);
        }
        provoked.retain(|(_, message)| matches!(message, Message::Ping { .. }));
        assert!(provoked.len() <= MAX_PINGS);
    }

    #[test]
    fn a_peer_cannot_provoke_a_flood_on_the_path_in_use_either() {
        let start = Instant::now();
        let local = LocalAddresses {
            sockets: vec![addr("198.51.100.1:4000")],
            announced: vec![],
        };
        let peer = addr("192.0.2.1:5000");
        let direct = Route::Direct {
            local: local.sockets[0],
            remote: peer,
        };
        let ping = |search, addresses| Message::Ping {
            token: 0,
            search,
            addresses,
        };
        let pings = |out: &Outbox| {
            let is_ping = |(_, message): &&_| matches!(message, Message::Ping { .. });
            out.iter().filter(is_ping).count()
        };
        // The peer names the address in use many times.
        let mut link = Link::new(start);
        let mut out = Vec::new();
        let many = ping(true, vec![peer; MAX_ADDRESSES]);
        link.on_message(start, Route::Relay, many, &local, &mut out);
        link.poll(start, &local, &mut out);
        let to_peer = out.iter().filter(|(route, _)| *route == direct).count();
        assert_eq!(to_peer, 1, "once is enough");
        let token = out.iter().find_map(|(route, message)| match message {
            Message::Ping { token, .. } if *route == direct => Some(*token),
            _ => None,
        });
        let pong = Message::Pong {
            token: token.unwrap(),
        };
        link.on_message(start, direct, pong, &local, &mut out);
        assert_eq!(link.online().unwrap().0, direct);

        // Without the service, a direct path stays selected when it is lost.
        link.set_relayed(start, false);
        let lost = start + 10 * UNANSWERED;
        for second in 0..50 {
            link.poll(start + second * PING_RETRY, &local, &mut out);
        }
        assert_eq!((link.route(), link.online()), (direct, None));
        out.clear();
        for _ in 0..1_000 {
            link.on_message(lost, direct, ping(false, vec![]), &local, &mut out);
        }
        assert!(pings(&out) <= MAX_PINGS, "{}", pings(&out));

        // New addresses start a new search, but not one after the other.
        let mut link = Link::new(start);
        out.clear();
        for port in 1..=1_000 {
            let addresses = vec![SocketAddr::new(peer.ip(), port)];
            link.on_message(
                start,
                Route::Relay,
                ping(false, addresses),
                &local,
                &mut out,
            );
            link.poll(start, &local, &mut out);
        }
        assert!(pings(&out) <= 3, "{}", pings(&out));
        link.poll(start + PUNCH_PAUSE, &local, &mut out);
        let latest = Route::Direct {
            local: local.sockets[0],
            remote: SocketAddr::new(peer.ip(), 1_000),
        };
        assert!(out.iter().any(|(route, _)| *route == latest));
    }

    #[test]
    fn every_pair_gets_its_turn_when_there_are_many_interfaces() {
        let now = Instant::now();
        let local = LocalAddresses {
            sockets: (1..=6).map(|n| ([10, 0, n, 1], 4000).into()).collect(),
            announced: vec![],
        };
        // The address that works from anywhere comes after all the others.
        let mut addresses: Vec<SocketAddr> =
            (1..=6).map(|n| ([172, 16, n, 1], 5000).into()).collect();
        addresses.push(addr("192.0.2.1:5000"));
        let mut link = Link::new(now);
        let mut tried = std::collections::HashSet::new();
        let ping = Message::Ping {
            token: 0,
            search: false,
            addresses: addresses.clone(),
        };
        let mut out = Vec::new();
        link.on_message(now, Route::Relay, ping, &local, &mut out);
        for quarter in 0..8 {
            link.poll(now + quarter * PUNCH_PAUSE, &local, &mut out);
            tried.extend(out.drain(..).map(|(route, _)| route));
        }
        let missing: Vec<_> = addresses
            .iter()
            .filter(|remote| {
                let (local, remote) = (local.sockets[5], **remote);
                !tried.contains(&Route::Direct { local, remote })
            })
            .collect();
        assert!(missing.is_empty(), "never tried: {missing:?}");
    }

    #[test]
    fn only_an_answer_on_the_same_pair_selects_a_direct_path() {
        let now = Instant::now();
        let local = LocalAddresses {
            sockets: vec![addr("198.51.100.1:4000")],
            announced: vec![],
        };
        let good = Route::Direct {
            local: local.sockets[0],
            remote: addr("192.0.2.1:5000"),
        };
        let other = Route::Direct {
            local: local.sockets[0],
            remote: addr("192.0.2.9:5000"),
        };
        let mut link = Link::new(now);
        let mut out = Vec::new();
        // A ping from the peer alone proves only one direction.
        link.on_message(
            now,
            good,
            Message::Ping {
                token: 90,
                search: false,
                addresses: vec![],
            },
            &local,
            &mut out,
        );
        assert_eq!(link.route(), Route::Relay);
        let token = out
            .iter()
            .find_map(|(route, message)| match message {
                Message::Ping { token, .. } if *route == good => Some(*token),
                _ => None,
            })
            .expect("the pair is checked in the other direction");
        for (route, token) in [(other, token), (Route::Relay, token), (good, token + 1)] {
            link.on_message(now, route, Message::Pong { token }, &local, &mut out);
            assert_eq!(link.route(), Route::Relay);
        }
        let later = now + Duration::from_millis(30);
        link.on_message(later, good, Message::Pong { token }, &local, &mut out);
        assert_eq!(link.online(), Some((good, Duration::from_millis(30))));
    }
}
