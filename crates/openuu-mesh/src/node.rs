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
use std::net::{Ipv4Addr, SocketAddr};
use zeroize::Zeroize;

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
        let secret = boringtun::x25519::StaticSecret::from(local_secret);
        let local_pubkey = boringtun::x25519::PublicKey::from(&secret).to_bytes();
        Self {
            table: MeshTable::new(),
            local_secret,
            local_pubkey,
            local_ip,
            owner,
            keepalive_secs,
            any_source: false,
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
        let bare = datagram;
        // Fast path: receiver-index demux. Handshake initiations (hi24 None)
        // need the trial scan below.
        let hi24 = session::hi24_of_datagram(bare);
        let mut matched = false;
        if let Some(hi24) = hi24
            && self.table.by_hi24(hi24).is_some()
        {
            matched = true;
            self.decrypt_for(hi24, src, bare, &mut actions);
        }
        if !matched && session::is_handshake_initiation(bare) {
            // Linear trial over peers, meshnet's validated fallback. Bounded
            // by peer count and only for initiations.
            let prefixes: Vec<u32> = self.table.iter().map(|p| p.hi24()).collect();
            for prefix in prefixes {
                let before = actions.len();
                let accepted = self.decrypt_for(prefix, src, bare, &mut actions);
                if accepted {
                    break;
                }
                // Under load boringtun can emit a cookie before it has
                // authenticated the peer. A cookie is tied to that peer's
                // limiter, so do not emit one created by an unrelated trial.
                let cookie_generated = actions.len() > before;
                actions.truncate(before);
                if cookie_generated {
                    if let Some(real_prefix) = self.handshake_peer_prefix(bare) {
                        self.decrypt_for(real_prefix, src, bare, &mut actions);
                    }
                    break;
                }
            }
        }
        actions
    }

    /// Identify the claimed public key in a rate-limited initiation after
    /// boringtun has verified its MAC1. This is only a lookup hint; the peer
    /// session still authenticates the complete handshake.
    fn handshake_peer_prefix(&self, datagram: &[u8]) -> Option<u32> {
        use boringtun::noise::{Packet, Tunn, handshake::parse_handshake_anon};
        let Packet::HandshakeInit(init) = Tunn::parse_incoming_packet(datagram).ok()? else {
            return None;
        };
        let secret = boringtun::x25519::StaticSecret::from(self.local_secret);
        let public = boringtun::x25519::PublicKey::from(self.local_pubkey);
        let half = parse_handshake_anon(&secret, &public, &init).ok()?;
        self.table
            .get(&half.peer_static_public)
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
    ) -> bool {
        let local_ip = self.local_ip.get();
        let Some(peer) = self.table.by_hi24_mut(hi24) else {
            return false;
        };
        if !self.any_source
            && src != peer.path.relay_endpoint()
            && Some(src) != peer.path.candidate()
        {
            return false;
        }
        let result = peer.session.decrypt_datagram(src.ip(), datagram);
        let mut authenticated = false;
        let mut response_datagrams = Vec::new();
        match result {
            SessionOutput::Send(d) => {
                // A cookie reply may be generated before authentication.
                // Do not treat it as a peer match in the initiation scan.
                authenticated = !is_cookie_reply(&d);
                response_datagrams.push(d);
                if authenticated {
                    response_datagrams.extend(peer.session.drain_queued());
                }
            }
            SessionOutput::InnerPacket(ip) => {
                authenticated = true;
                response_datagrams.extend(peer.session.drain_queued());
                // A valid WireGuard peer may only inject packets with its
                // assigned source address, as with WireGuard AllowedIPs.
                if src_v4_of(&ip) == Some(peer.vip.get()) && dst_v4_of(&ip) == Some(local_ip) {
                    actions.push(MeshAction::TunInject { bytes: ip });
                }
            }
            SessionOutput::Consumed => {
                // Cookie replies are not proof of peer identity.
                if !is_cookie_reply(datagram) {
                    authenticated = true;
                    response_datagrams.extend(peer.session.drain_queued());
                }
            }
            SessionOutput::Rejected | SessionOutput::Idle => {}
        }
        for d in response_datagrams {
            if let Some(action) = Self::send_toward(peer, d, src) {
                actions.push(action);
            }
        }
        authenticated
    }

    /// Drive WireGuard retransmission, rekey and keepalive timers. The host
    /// should call this once per second; path selection remains manual.
    pub fn tick(&mut self) -> Vec<MeshAction> {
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
    datagram.len() == 64 && datagram[..4] == [3, 0, 0, 0]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DeviceId, RouteKey};
    use crate::session::PeerSession;

    #[test]
    fn cookie_challenge_uses_the_matching_peer_limiter() {
        let owner = OwnerId("owner".into());
        let relay: SocketAddr = "192.0.2.10:41820".parse().unwrap();
        let local_ip = MeshIp::new("100.64.0.2".parse().unwrap()).unwrap();
        let mut node = MeshNode::new([2; 32], owner.clone(), local_ip, 25);
        let initiator_secret = [1; 32];
        let key = |secret: [u8; 32]| {
            boringtun::x25519::PublicKey::from(&boringtun::x25519::StaticSecret::from(secret))
                .to_bytes()
        };
        for (id, public, ip) in [
            ("other", key([3; 32]), "100.64.0.3"),
            ("initiator", key(initiator_secret), "100.64.0.1"),
        ] {
            node.add_peer(PeerSpec {
                owner: owner.clone(),
                device: DeviceId(id.into()),
                vip: MeshIp::new(ip.parse().unwrap()).unwrap(),
                pubkey: public,
                endpoint: PeerEndpoint {
                    direct_candidate: None,
                    relay,
                },
            })
            .unwrap();
        }
        let mut initiator =
            PeerSession::new(&initiator_secret, &node.local_pubkey(), 1, 25).unwrap();
        let mut cookie = None;
        for _ in 0..20 {
            let SessionOutput::Send(init) = initiator.initiate_handshake(true) else {
                panic!("expected initiation")
            };
            let actions = node.ingest_udp(relay, &init);
            for action in actions {
                if let MeshAction::UdpSend { bytes, .. } = action
                    && let Some((target, bare)) = frame::decode(&bytes)
                    && is_cookie_reply(bare)
                {
                    assert_eq!(target, RouteKey::from_mesh_pubkey(&key(initiator_secret)));
                    cookie = Some(bare.to_vec());
                }
            }
            if cookie.is_some() {
                break;
            }
        }
        let cookie = cookie.expect("rate-limited initiation should receive a cookie");
        assert!(matches!(
            initiator.decrypt_datagram(relay.ip(), &cookie),
            SessionOutput::Consumed
        ));
        let SessionOutput::Send(init) = initiator.initiate_handshake(true) else {
            panic!("expected cookie-bearing initiation")
        };
        assert!(node.ingest_udp(relay, &init).into_iter().any(|action| {
            let MeshAction::UdpSend { bytes, .. } = action else {
                return false;
            };
            frame::decode(&bytes)
                .is_some_and(|(_, bare)| bare.len() == 92 && bare[..4] == [2, 0, 0, 0])
        }));
    }
}
