//! `MeshNode`: the data-plane core for one device.
//!
//! Pure synchronous state machine — no sockets, no async, no threads. The host
//! runtime drives it with three kinds of input (inner IP packets read from the
//! TUN device, UDP datagrams received from the network, and timer ticks) and
//! executes the returned `MeshAction`s. That inversion is what makes the whole
//! data plane testable in-memory and keeps boringtun's `!Sync` sessions
//! confined to a single owner.
//!
//! # The forwarding model
//!
//! Every forwarding decision is a lookup in `MeshTable` — the "route-table-
//! centric" model. Reading an inner packet means: parse dst VIP → look up peer
//! → encrypt → choose egress by path state → emit. There is no second place
//! where paths are chosen, so path switching never affects the upper layers'
//! addressing.
//!
//! Path selection is manual at this level. Received packets never change a
//! peer's path or directory-provided endpoints; `network` builds automatic
//! selection on top. Decrypted IPv4 packets are accepted for TUN injection only
//! when their source matches the authenticated peer's mesh IP.

use crate::frame;
use crate::model::{MeshIp, OwnerId, PeerEndpoint, X25519Pubkey};
use crate::mtu;
use crate::path::{ActivePath, PathError};
use crate::routing::{MeshTable, PeerSpec, RoutingError};
use crate::session::{self, SessionOutput};
use boringtun::noise::handshake::parse_handshake_anon;
use boringtun::noise::rate_limiter::RateLimiter;
use boringtun::noise::{Packet, TunnResult};
use boringtun::x25519::{PublicKey, StaticSecret};
use std::net::{Ipv4Addr, SocketAddr};
use zeroize::Zeroize;

/// Handshakes to look at per second, on direct paths and on the relay each.
/// Enough for all peers to come back at once.
const HANDSHAKES_PER_SECOND: u64 = 256;
/// Size of a WireGuard cookie reply.
const COOKIE_REPLY_LEN: usize = 64;

/// A fully-resolved instruction for the host runtime. Owning the bytes keeps
/// the state machine free of lifetime entanglement; the copy is at most
/// ~1.5 KB per packet and trivially cheap next to the noise crypto. (Zero-copy
/// scratch-buffer plumbing is a documented optimization, not a skeleton
/// feature.)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeshAction {
    /// Write these bytes to the UDP socket toward this endpoint.
    UdpSend { to: SocketAddr, bytes: Vec<u8> },
    /// Inject this inner IP packet into the local TUN device.
    TunInject { bytes: Vec<u8> },
}

#[derive(Debug, thiserror::Error)]
pub enum NodeError {
    #[error(transparent)]
    Routing(#[from] RoutingError),
    #[error(transparent)]
    Path(#[from] PathError),
    #[error("peer belongs to a different owner")]
    CrossOwner,
    #[error("peer cannot use the local mesh address")]
    LocalAddress,
}

pub struct MeshNode {
    table: MeshTable,
    local_secret: [u8; 32],
    local_pubkey: X25519Pubkey,
    local_ip: MeshIp,
    owner: OwnerId,
    keepalive_secs: u16,
    any_source: bool,
    direct_handshakes: RateLimiter,
    relayed_handshakes: RateLimiter,
}

impl Drop for MeshNode {
    fn drop(&mut self) {
        self.local_secret.zeroize();
    }
}

impl MeshNode {
    /// `owner` must come from the locally verified device identity.
    pub fn new(
        local_secret: [u8; 32],
        owner: OwnerId,
        local_ip: MeshIp,
        keepalive_secs: u16,
    ) -> Self {
        let public = PublicKey::from(&StaticSecret::from(local_secret));
        Self {
            table: MeshTable::new(),
            local_secret,
            local_pubkey: public.to_bytes(),
            local_ip,
            owner,
            keepalive_secs,
            any_source: false,
            direct_handshakes: RateLimiter::new(&public, HANDSHAKES_PER_SECOND),
            relayed_handshakes: RateLimiter::new(&public, HANDSHAKES_PER_SECOND),
        }
    }

    /// Process authenticated datagrams from any address, not only from the
    /// announced endpoints. Automatic path selection needs this, because hole
    /// punching and roaming both begin with an address nobody announced. The
    /// sender is still identified by its key, and hearing from an address
    /// never selects it as a path.
    pub fn accept_any_source(mut self) -> Self {
        self.any_source = true;
        self
    }

    /// Whether data can be sent to a peer without a new handshake.
    pub(crate) fn is_established(&self, pubkey: &X25519Pubkey) -> bool {
        self.table
            .get(pubkey)
            .is_some_and(|peer| peer.session.is_established())
    }

    /// Start a new handshake on the active path.
    pub(crate) fn handshake(&mut self, pubkey: &X25519Pubkey) -> Option<MeshAction> {
        let peer = self.table.get_mut(pubkey)?;
        match peer.session.initiate_handshake(true) {
            SessionOutput::Send(datagram) => Self::egress(peer, datagram),
            _ => None,
        }
    }

    /// Encrypt one inner packet and send it to `dest` instead of the active
    /// path, to find out whether that endpoint works.
    pub(crate) fn send_inner_to(
        &mut self,
        pubkey: &X25519Pubkey,
        packet: &[u8],
        dest: SocketAddr,
    ) -> Option<MeshAction> {
        let peer = self.table.get_mut(pubkey)?;
        match peer.session.encrypt_inner(packet) {
            SessionOutput::Send(datagram) => Self::send_toward(peer, datagram, dest),
            _ => None,
        }
    }

    pub fn local_pubkey(&self) -> X25519Pubkey {
        self.local_pubkey
    }

    pub fn table(&self) -> &MeshTable {
        &self.table
    }

    /// Add a peer and immediately send a handshake initiation framed for the
    /// relay (the initial path), plus — if a direct candidate exists — a bare
    /// initiation to the candidate: the WireGuard handshake *is* the hole
    /// punch, no separate probe protocol (meshnet's one good hole-drilling
    /// decision, inherited). If the candidate is behind the same NAT, the
    /// simultaneous outbound packets are what opens the pinhole.
    pub fn add_peer(&mut self, spec: PeerSpec) -> Result<Vec<MeshAction>, NodeError> {
        if spec.owner != self.owner {
            return Err(NodeError::CrossOwner);
        }
        if spec.vip == self.local_ip {
            return Err(NodeError::LocalAddress);
        }
        let pubkey = spec.pubkey;
        let endpoint = spec.endpoint.clone();
        self.table
            .add(spec, &self.local_secret, self.keepalive_secs)?;
        let mut actions = Vec::new();
        if let Some(peer) = self.table.get_mut(&pubkey)
            && let SessionOutput::Send(init) = peer.session.initiate_handshake(true)
        {
            if let Some(action) = Self::send_toward(peer, init.clone(), endpoint.relay) {
                actions.push(action);
            }
            if let Some(candidate) = endpoint.direct_candidate
                && candidate != endpoint.relay
                && let Some(action) = Self::send_toward(peer, init, candidate)
            {
                actions.push(action);
            }
        }
        Ok(actions)
    }

    /// Remove a peer (topology change or revocation). No datagrams result;
    /// the session simply ceases to exist.
    pub fn remove_peer(&mut self, pubkey: &X25519Pubkey) -> Result<(), NodeError> {
        self.table.remove(pubkey)?;
        Ok(())
    }

    /// Rotate or replace a peer's key material (cert version bump).
    pub fn rotate_peer_key(
        &mut self,
        old_pubkey: &X25519Pubkey,
        spec: PeerSpec,
    ) -> Result<Vec<MeshAction>, NodeError> {
        if spec.owner != self.owner {
            return Err(NodeError::CrossOwner);
        }
        if spec.vip == self.local_ip {
            return Err(NodeError::LocalAddress);
        }
        let pubkey = spec.pubkey;
        let endpoint = spec.endpoint.clone();
        self.table
            .rotate_key(old_pubkey, spec, &self.local_secret, self.keepalive_secs)?;
        let mut actions = Vec::new();
        if let Some(peer) = self.table.get_mut(&pubkey)
            && let SessionOutput::Send(init) = peer.session.initiate_handshake(true)
            && let Some(action) = Self::send_toward(peer, init, endpoint.relay)
        {
            actions.push(action);
        }
        Ok(actions)
    }

    /// Control plane delivered fresh endpoints for a peer.
    pub fn update_peer_endpoints(
        &mut self,
        pubkey: &X25519Pubkey,
        endpoint: &PeerEndpoint,
    ) -> Result<(), NodeError> {
        self.table.update_endpoints(pubkey, endpoint)?;
        Ok(())
    }

    /// Manual operator control over path selection.
    pub fn force_path(
        &mut self,
        pubkey: &X25519Pubkey,
        path: Option<ActivePath>,
    ) -> Result<(), NodeError> {
        let peer = self
            .table
            .get_mut(pubkey)
            .ok_or(RoutingError::UnknownPeer)?;
        peer.path.set_override(path)?;
        Ok(())
    }

    /// Effective inner-packet budget for a peer's current path — see `mtu`.
    pub fn effective_inner_mtu(&self, pubkey: &X25519Pubkey) -> Option<usize> {
        let peer = self.table.get(pubkey)?;
        Some(mtu::inner_budget(
            peer.path.egress_endpoint(),
            peer.path.active() == ActivePath::Relay,
        ))
    }

    /// Ingest one inner IP packet read from the TUN device. The single
    /// outbound forwarding decision point.
    pub fn ingest_inner_ip(&mut self, packet: &[u8]) -> Vec<MeshAction> {
        let mut actions = Vec::new();
        let Some(dst) = dst_v4_of(packet) else {
            return actions; // not IPv4 or unparseable: drop (v6 mesh: TODO)
        };
        let Some(vip) = MeshIp::new(dst) else {
            return actions; // outside the virtual network: not mesh traffic
        };
        let Some(peer) = self.table.by_vip_mut(vip) else {
            return actions; // unknown destination: drop, no route
        };
        if packet.len()
            > mtu::inner_budget(
                peer.path.egress_endpoint(),
                peer.path.active() == ActivePath::Relay,
            )
        {
            return actions;
        }
        // Encrypt, then drain anything the noise layer additionally produces
        // (handshake flushes queued packets).
        let mut produced = Vec::new();
        if let SessionOutput::Send(d) = peer.session.encrypt_inner(packet) {
            produced.push(d);
        }
        produced.extend(peer.session.drain_queued());
        for datagram in produced {
            if let Some(action) = Self::egress(peer, datagram) {
                actions.push(action);
            }
        }
        actions
    }

    /// Demultiplex one bare WireGuard datagram and deliver an authorized
    /// inner packet or protocol response.
    pub fn ingest_udp(&mut self, src: SocketAddr, datagram: &[u8]) -> Vec<MeshAction> {
        let mut actions = Vec::new();
        if datagram.len() > mtu::outer_payload_budget(src) {
            return actions;
        }
        // The relay strips its frame before delivery; a node accepts only bare
        // WireGuard datagrams, whether they arrived directly or via a relay.
        let peer = session::hi24_of_datagram(datagram)
            .or_else(|| self.initiator(src, datagram, &mut actions));
        if let Some(hi24) = peer {
            self.decrypt_for(hi24, src, datagram, &mut actions);
        }
        actions
    }

    /// Find the peer behind a handshake initiation. It has no receiver index
    /// yet, but it names the sender's key, which one decryption reveals. The
    /// peer's session still authenticates the complete handshake.
    ///
    /// Anybody on the internet can send something that looks like one. Without
    /// this node's public key they fail at the first MAC, which costs next to
    /// nothing. Those who know the key are limited: beyond the limit they first
    /// have to show that they can be reached at their address.
    fn initiator(
        &self,
        src: SocketAddr,
        datagram: &[u8],
        actions: &mut Vec<MeshAction>,
    ) -> Option<u32> {
        let mut reply = [0; COOKIE_REPLY_LEN];
        let relayed = self
            .table
            .iter()
            .any(|peer| peer.path.relay_endpoint() == src);
        // A cookie proves an address, but behind the relay all peers share one.
        let (limiter, address) = if relayed {
            (&self.relayed_handshakes, None)
        } else {
            (&self.direct_handshakes, Some(src.ip()))
        };
        let initiation = match limiter.verify_packet(address, datagram, &mut reply) {
            Ok(Packet::HandshakeInit(initiation)) => initiation,
            Err(TunnResult::WriteToNetwork(cookie)) => {
                actions.push(MeshAction::UdpSend {
                    to: src,
                    bytes: cookie.to_vec(),
                });
                return None;
            }
            _ => return None,
        };
        let secret = StaticSecret::from(self.local_secret);
        let public = PublicKey::from(self.local_pubkey);
        let sender = parse_handshake_anon(&secret, &public, &initiation).ok()?;
        self.table
            .get(&sender.peer_static_public)
            .map(|peer| peer.hi24())
    }

    /// Process one datagram against a peer session. Handshake responses and
    /// queued packets return through the ingress path so direct handshakes
    /// can complete before a caller manually selects the direct path.
    fn decrypt_for(
        &mut self,
        hi24: u32,
        src: SocketAddr,
        datagram: &[u8],
        actions: &mut Vec<MeshAction>,
    ) {
        let local_ip = self.local_ip.get();
        let Some(peer) = self.table.by_hi24_mut(hi24) else {
            return;
        };
        if !self.any_source
            && src != peer.path.relay_endpoint()
            && Some(src) != peer.path.candidate()
        {
            return;
        }
        let mut response_datagrams = Vec::new();
        let authenticated = match peer.session.decrypt_datagram(src.ip(), datagram) {
            SessionOutput::Send(d) => {
                response_datagrams.push(d);
                true
            }
            SessionOutput::InnerPacket(ip) => {
                // A valid WireGuard peer may only inject packets with its
                // assigned source address, as with WireGuard AllowedIPs.
                if src_v4_of(&ip) == Some(peer.vip.get()) && dst_v4_of(&ip) == Some(local_ip) {
                    actions.push(MeshAction::TunInject { bytes: ip });
                }
                true
            }
            // Cookie replies are not proof of peer identity.
            SessionOutput::Consumed => !is_cookie_reply(datagram),
            SessionOutput::Rejected | SessionOutput::Idle => false,
        };
        if authenticated {
            response_datagrams.extend(peer.session.drain_queued());
        }
        for d in response_datagrams {
            if let Some(action) = Self::send_toward(peer, d, src) {
                actions.push(action);
            }
        }
    }

    /// Drive WireGuard retransmission, rekey and keepalive timers. The host
    /// should call this once per second; path selection remains manual.
    pub fn tick(&mut self) -> Vec<MeshAction> {
        self.direct_handshakes.reset_count();
        self.relayed_handshakes.reset_count();
        let mut actions = Vec::new();
        for peer in self.table.iter_mut() {
            if let SessionOutput::Send(datagram) = peer.session.update_timers()
                && let Some(action) = Self::egress(peer, datagram)
            {
                actions.push(action);
            }
        }
        actions
    }

    /// Path-driven egress: destination decided by the active path state.
    /// Used for everything *except* direct noise responses — see
    /// `decrypt_for` for why those follow their ingress instead.
    fn egress(peer: &crate::routing::PeerRuntime, datagram: Vec<u8>) -> Option<MeshAction> {
        let endpoint = peer.path.egress_endpoint();
        Self::send_toward(peer, datagram, endpoint)
    }

    /// The single egress choke point: every datagram leaving this node for a
    /// peer passes through here, and is OMR-framed if and only if its actual
    /// UDP destination is the peer's relay endpoint. meshnet lesson #3 (bare
    /// rekey/keepalive packets hitting the relay and poisoning endpoint
    /// state) is designed out: framing is decided by destination, and there
    /// is no send path that bypasses this function.
    ///
    /// An associated function (not a method) so callers holding a `&mut` into
    /// the table can use it — it reads nothing outside the peer itself.
    fn send_toward(
        peer: &crate::routing::PeerRuntime,
        datagram: Vec<u8>,
        dest: SocketAddr,
    ) -> Option<MeshAction> {
        let bytes = if dest == peer.path.relay_endpoint() {
            frame::encode(&peer.route_key, &datagram)
        } else {
            datagram
        };
        // A queued direct-sized packet can be emitted after a switch to the
        // relay. Never send a datagram above the measured outer limit.
        (bytes.len() <= mtu::outer_payload_budget(dest))
            .then_some(MeshAction::UdpSend { to: dest, bytes })
    }
}

/// Extract the destination IPv4 address of an inner packet.
fn dst_v4_of(packet: &[u8]) -> Option<Ipv4Addr> {
    if packet.len() < 20 || packet[0] >> 4 != 4 {
        return None;
    }
    Some(Ipv4Addr::new(
        packet[16], packet[17], packet[18], packet[19],
    ))
}

fn src_v4_of(packet: &[u8]) -> Option<Ipv4Addr> {
    if packet.len() < 20 || packet[0] >> 4 != 4 {
        return None;
    }
    Some(Ipv4Addr::new(
        packet[12], packet[13], packet[14], packet[15],
    ))
}

/// WireGuard cookie reply recognition: message type 3 (little-endian) and
/// exactly 64 bytes. See `decrypt_for` for why these get no trust.
fn is_cookie_reply(datagram: &[u8]) -> bool {
    datagram.len() == COOKIE_REPLY_LEN && datagram[..4] == [3, 0, 0, 0]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DeviceId, RouteKey};
    use crate::session::PeerSession;
    use std::time::{Duration, Instant};

    const RELAY: &str = "192.0.2.10:41820";

    fn public_key(secret: [u8; 32]) -> X25519Pubkey {
        boringtun::x25519::PublicKey::from(&boringtun::x25519::StaticSecret::from(secret))
            .to_bytes()
    }

    /// A node with the secret `[1; 32]` and as many peers, whose secrets are
    /// `[2; 32]`, `[3; 32]` and so on.
    fn node_with_peers(count: u8) -> MeshNode {
        let owner = OwnerId("owner".into());
        let mesh_ip = |id| MeshIp::new(Ipv4Addr::new(100, 64, 0, id)).unwrap();
        let mut node = MeshNode::new([1; 32], owner.clone(), mesh_ip(1), 25).accept_any_source();
        for id in 2..2 + count {
            node.add_peer(PeerSpec {
                owner: owner.clone(),
                device: DeviceId(id.to_string()),
                vip: mesh_ip(id),
                pubkey: public_key([id; 32]),
                endpoint: PeerEndpoint {
                    direct_candidate: None,
                    relay: RELAY.parse().unwrap(),
                },
            })
            .unwrap();
        }
        node
    }

    /// Somebody who knows the public key of the node.
    fn caller(secret: [u8; 32]) -> PeerSession {
        PeerSession::new(&secret, &public_key([1; 32]), 1, 25).unwrap()
    }

    fn initiation(caller: &mut PeerSession) -> Vec<u8> {
        let SessionOutput::Send(initiation) = caller.initiate_handshake(true) else {
            panic!("expected initiation")
        };
        initiation
    }

    /// The bare datagrams a node sends back, and to whom if by the relay.
    fn answers(
        node: &mut MeshNode,
        src: &str,
        datagram: &[u8],
    ) -> Vec<(Option<RouteKey>, Vec<u8>)> {
        let src = src.parse().unwrap();
        let actions = node.ingest_udp(src, datagram).into_iter();
        actions
            .map(|action| match action {
                MeshAction::UdpSend { to, bytes } => {
                    assert_eq!(to, src);
                    match frame::decode(&bytes) {
                        Some((target, bare)) => (Some(target), bare.to_vec()),
                        None => (None, bytes),
                    }
                }
                MeshAction::TunInject { .. } => panic!("no packet was sent"),
            })
            .collect()
    }

    fn is_response(datagram: &[u8]) -> bool {
        datagram.len() == 92 && datagram[..4] == [2, 0, 0, 0]
    }

    #[test]
    fn handshakes_on_the_relay_are_limited_for_one_second_only() {
        let mut node = node_with_peers(1);
        let mut peer = caller([2; 32]);
        let target = Some(RouteKey::from_mesh_pubkey(&public_key([2; 32])));
        let answered = (0..=HANDSHAKES_PER_SECOND)
            .flat_map(|_| {
                let answers = answers(&mut node, RELAY, &initiation(&mut peer));
                assert!(answers.iter().all(|(to, _)| *to == target));
                answers
            })
            .filter(|(_, bytes)| is_response(bytes))
            .count() as u64;
        assert_eq!(answered, HANDSHAKES_PER_SECOND);
        assert_eq!(answers(&mut node, RELAY, &initiation(&mut peer)), []);

        std::thread::sleep(Duration::from_millis(1_100));
        node.tick();
        let later = answers(&mut node, RELAY, &initiation(&mut peer));
        assert!(is_response(&later[0].1));
    }

    #[test]
    fn a_stranger_costs_the_same_no_matter_how_many_peers_there_are() {
        // It looks like the start of a handshake, but the sender does not even
        // know the key of this node.
        let mut garbage = [7; 148];
        garbage[..4].copy_from_slice(&[1, 0, 0, 0]);
        let mut nodes = [node_with_peers(1), node_with_peers(120)];
        let mut fastest = [Duration::MAX; 2];
        for _ in 0..5 {
            for (node, fastest) in nodes.iter_mut().zip(&mut fastest) {
                let start = Instant::now();
                for _ in 0..200 {
                    assert_eq!(answers(node, "198.51.100.7:9", &garbage), []);
                }
                *fastest = start.elapsed().min(*fastest);
            }
        }
        assert!(fastest[1] < 10 * fastest[0], "{fastest:?}");
    }

    #[test]
    fn a_flood_of_handshakes_does_not_keep_peers_out() {
        let mut node = node_with_peers(3);
        // A device that was revoked still knows the key of this one.
        let mut stranger = caller([99; 32]);
        for _ in 0..50 {
            assert_eq!(
                answers(&mut node, "198.51.100.7:9", &initiation(&mut stranger)),
                []
            );
        }
        let first = answers(
            &mut node,
            "198.51.100.2:9",
            &initiation(&mut caller([2; 32])),
        );
        assert!(is_response(&first[0].1), "strangers count for no peer");

        // Somebody repeats what a peer once sent, as if that peer was back.
        let mut peer = caller([3; 32]);
        let overheard = initiation(&mut peer);
        for _ in 0..20 {
            answers(&mut node, "198.51.100.7:9", &overheard);
        }

        // From some point on, everybody has to show first that they can be
        // reached at their address. That takes no expensive computation.
        let flood = initiation(&mut stranger);
        let challenged = (0..1_000)
            .filter(|_| {
                let answers = answers(&mut node, "198.51.100.7:9", &flood);
                answers.iter().any(|(_, bytes)| is_cookie_reply(bytes))
            })
            .count();
        assert!((500..1_000).contains(&challenged), "{challenged}");
        let cookie = answers(&mut node, "198.51.100.3:9", &initiation(&mut peer));
        assert!(is_cookie_reply(&cookie[0].1));
        peer.decrypt_datagram([198, 51, 100, 3].into(), &cookie[0].1);
        let with_cookie = answers(&mut node, "198.51.100.3:9", &initiation(&mut peer));
        assert!(is_response(&with_cookie[0].1));
        // The relay is not affected.
        let relayed = answers(&mut node, RELAY, &initiation(&mut caller([4; 32])));
        assert!(is_response(&relayed[0].1));
    }
}
