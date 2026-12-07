//! The route-table-centric peer store: the single forwarding decision point.
//!
//! # Why this is one table, not three
//!
//! meshnet split peer state across `PeerMesh.peers` (sessions), `by_index`
//! (demux) and `RoutingTable` (VIP → slot), with no unified removal — the
//! review found revoked peers kept decrypting because nothing owned the whole
//! lifecycle. Here `MeshTable` owns everything per peer: the boringtun
//! session, the path state, the endpoint set, the VIP route and the demux
//! prefix allocation. `remove` erases all of it atomically; there is no code
//! path that can forget one aspect.
//!
//! # Lookup directions
//!
//! - outbound: inner packet → dst VIP → `PeerRuntime` (encrypt + pick path)
//! - inbound: datagram → hi24 receiver-index prefix → `PeerRuntime` (decrypt)
//! - control: device id / public key → `PeerRuntime` (topology update, revoke)

use crate::model::{DeviceId, MeshIp, OwnerId, PeerEndpoint, RouteKey, X25519Pubkey};
use crate::path::PathState;
use crate::session::PeerSession;
use std::collections::HashMap;

/// Everything the data plane knows about one peer. Public-key rotation or
/// endpoint changes go through `MeshTable`, never by mutating the session
/// behind its back.
pub struct PeerRuntime {
    pub(crate) owner: OwnerId,
    pub(crate) device: DeviceId,
    pub(crate) vip: MeshIp,
    pub(crate) pubkey: X25519Pubkey,
    pub(crate) session: PeerSession,
    pub path: PathState,
    /// Relay routing key of this peer — the target its home relay expects in
    /// OMR frames. Derived from the pubkey, so it rotates with the key.
    pub(crate) route_key: RouteKey,
    hi24: u32,
}

/// A route entry and its associated WireGuard session share one lifecycle.
pub type RouteEntry = PeerRuntime;

impl PeerRuntime {
    pub fn hi24(&self) -> u32 {
        self.hi24
    }

    pub fn owner(&self) -> &OwnerId {
        &self.owner
    }

    pub fn device(&self) -> &DeviceId {
        &self.device
    }

    pub fn virtual_ip(&self) -> MeshIp {
        self.vip
    }

    pub fn public_key(&self) -> &X25519Pubkey {
        &self.pubkey
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RoutingError {
    #[error("peer with this public key already exists")]
    DuplicatePeer,
    #[error("peer not present")]
    UnknownPeer,
    #[error("virtual IP is already assigned to another peer")]
    DuplicateVip,
    #[error("owner and device already identify another peer")]
    DuplicateDevice,
    #[error("a key rotation must preserve the peer owner and device")]
    PeerIdentityMismatch,
    #[error("demux index space exhausted")]
    IndexSpaceExhausted,
    #[error(transparent)]
    Session(#[from] crate::session::SessionError),
}

/// Identity facts needed to (re)build a peer, as distilled from the
/// directory's topology. Endpoint candidates are *hints* — see `path`.
#[derive(Debug, Clone)]
pub struct PeerSpec {
    pub owner: OwnerId,
    pub device: DeviceId,
    pub vip: MeshIp,
    pub pubkey: X25519Pubkey,
    pub endpoint: PeerEndpoint,
}

pub struct MeshTable {
    by_hi24: HashMap<u32, usize>,
    by_pubkey: HashMap<X25519Pubkey, usize>,
    by_vip: HashMap<MeshIp, usize>,
    peers: Vec<Option<PeerRuntime>>,
    free_slots: Vec<usize>,
}

impl MeshTable {
    pub fn new() -> Self {
        Self {
            by_hi24: HashMap::new(),
            by_pubkey: HashMap::new(),
            by_vip: HashMap::new(),
            peers: Vec::new(),
            free_slots: Vec::new(),
        }
    }

    /// Insert a new peer. The session is built with a freshly allocated,
    /// unique demux prefix; the peer starts on the relay path.
    pub fn add(
        &mut self,
        spec: PeerSpec,
        local_secret: &[u8; 32],
        keepalive_secs: u16,
    ) -> Result<(), RoutingError> {
        if self.by_pubkey.contains_key(&spec.pubkey) {
            return Err(RoutingError::DuplicatePeer);
        }
        if self.by_vip.contains_key(&spec.vip) {
            return Err(RoutingError::DuplicateVip);
        }
        if self
            .iter()
            .any(|peer| peer.owner == spec.owner && peer.device == spec.device)
        {
            return Err(RoutingError::DuplicateDevice);
        }
        let hi24 = self.alloc_hi24()?;
        let session = PeerSession::new(local_secret, &spec.pubkey, hi24, keepalive_secs)?;
        let runtime = PeerRuntime {
            owner: spec.owner,
            device: spec.device,
            vip: spec.vip,
            pubkey: spec.pubkey,
            session,
            path: PathState::new(spec.endpoint.relay, spec.endpoint.direct_candidate),
            route_key: RouteKey::from_mesh_pubkey(&spec.pubkey),
            hi24,
        };
        let slot = match self.free_slots.pop() {
            Some(slot) => {
                self.peers[slot] = Some(runtime);
                slot
            }
            None => {
                self.peers.push(Some(runtime));
                self.peers.len() - 1
            }
        };
        self.by_hi24.insert(hi24, slot);
        self.by_pubkey.insert(spec.pubkey, slot);
        self.by_vip.insert(spec.vip, slot);
        Ok(())
    }

    /// Remove a peer entirely: session, route, demux prefix, endpoint trust.
    /// After this returns, not one byte of the peer's state can influence
    /// forwarding — this is the data-plane half of revocation.
    pub fn remove(&mut self, pubkey: &X25519Pubkey) -> Result<(), RoutingError> {
        let slot = *self
            .by_pubkey
            .get(pubkey)
            .ok_or(RoutingError::UnknownPeer)?;
        let runtime = self.peers[slot].take().expect("indexed slot occupied");
        self.by_pubkey.remove(&runtime.pubkey);
        self.by_vip.remove(&runtime.vip);
        self.by_hi24.remove(&runtime.hi24);
        self.free_slots.push(slot);
        Ok(())
    }

    /// Endpoint sets are control-plane data: applying them never itself
    /// promotes a path (enforced inside `PathState::update_endpoints`).
    pub fn update_endpoints(
        &mut self,
        pubkey: &X25519Pubkey,
        endpoint: &PeerEndpoint,
    ) -> Result<(), RoutingError> {
        let runtime = self.get_mut(pubkey).ok_or(RoutingError::UnknownPeer)?;
        runtime
            .path
            .update_endpoints(endpoint.relay, endpoint.direct_candidate);
        Ok(())
    }

    /// Replace a device's session and all of its route indexes together.
    /// The caller supplies the old key explicitly; a new key alone cannot
    /// identify the entry that must stop accepting traffic.
    pub fn rotate_key(
        &mut self,
        old_pubkey: &X25519Pubkey,
        spec: PeerSpec,
        local_secret: &[u8; 32],
        keepalive_secs: u16,
    ) -> Result<(), RoutingError> {
        let slot = *self
            .by_pubkey
            .get(old_pubkey)
            .ok_or(RoutingError::UnknownPeer)?;
        let old = self.peers[slot].as_ref().expect("indexed slot occupied");
        if old.owner != spec.owner || old.device != spec.device {
            return Err(RoutingError::PeerIdentityMismatch);
        }
        if self
            .by_pubkey
            .get(&spec.pubkey)
            .is_some_and(|other| *other != slot)
        {
            return Err(RoutingError::DuplicatePeer);
        }
        if self
            .by_vip
            .get(&spec.vip)
            .is_some_and(|other| *other != slot)
        {
            return Err(RoutingError::DuplicateVip);
        }
        let old_vip = old.vip;
        let hi24 = old.hi24;
        let session = PeerSession::new(local_secret, &spec.pubkey, hi24, keepalive_secs)?;
        let runtime = PeerRuntime {
            owner: spec.owner,
            device: spec.device,
            vip: spec.vip,
            pubkey: spec.pubkey,
            session,
            path: PathState::new(spec.endpoint.relay, spec.endpoint.direct_candidate),
            route_key: RouteKey::from_mesh_pubkey(&spec.pubkey),
            hi24,
        };
        self.by_pubkey.remove(old_pubkey);
        self.by_vip.remove(&old_vip);
        self.by_pubkey.insert(spec.pubkey, slot);
        self.by_vip.insert(spec.vip, slot);
        self.peers[slot] = Some(runtime);
        Ok(())
    }

    pub fn get(&self, pubkey: &X25519Pubkey) -> Option<&PeerRuntime> {
        let slot = *self.by_pubkey.get(pubkey)?;
        self.peers[slot].as_ref()
    }

    pub(crate) fn get_mut(&mut self, pubkey: &X25519Pubkey) -> Option<&mut PeerRuntime> {
        let slot = *self.by_pubkey.get(pubkey)?;
        self.peers[slot].as_mut()
    }

    pub fn by_vip(&self, vip: MeshIp) -> Option<&PeerRuntime> {
        let slot = *self.by_vip.get(&vip)?;
        self.peers[slot].as_ref()
    }

    pub(crate) fn by_vip_mut(&mut self, vip: MeshIp) -> Option<&mut PeerRuntime> {
        let slot = *self.by_vip.get(&vip)?;
        self.peers[slot].as_mut()
    }

    pub fn by_hi24(&self, hi24: u32) -> Option<&PeerRuntime> {
        let slot = *self.by_hi24.get(&hi24)?;
        self.peers[slot].as_ref()
    }

    pub(crate) fn by_hi24_mut(&mut self, hi24: u32) -> Option<&mut PeerRuntime> {
        let slot = *self.by_hi24.get(&hi24)?;
        self.peers[slot].as_mut()
    }

    pub(crate) fn iter_mut(&mut self) -> impl Iterator<Item = &mut PeerRuntime> {
        self.peers.iter_mut().filter_map(Option::as_mut)
    }

    pub fn iter(&self) -> impl Iterator<Item = &PeerRuntime> {
        self.peers.iter().filter_map(Option::as_ref)
    }

    pub fn len(&self) -> usize {
        self.by_pubkey.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_pubkey.is_empty()
    }

    /// Allocate a unique high-24-bit prefix. Personal meshes are small; a
    /// linear scan is correct, simple, and allocation-order deterministic.
    fn alloc_hi24(&self) -> Result<u32, RoutingError> {
        (0..(1u32 << 24))
            .find(|candidate| !self.by_hi24.contains_key(candidate))
            .ok_or(RoutingError::IndexSpaceExhausted)
    }
}

impl Default for MeshTable {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    fn relay_addr() -> SocketAddr {
        "203.0.113.5:41820".parse().unwrap()
    }

    fn spec(pubkey: [u8; 32], vip: &str) -> PeerSpec {
        PeerSpec {
            owner: OwnerId("owner-1".into()),
            device: DeviceId(format!("dev-{}", pubkey[0])),
            vip: MeshIp::new(vip.parse().unwrap()).unwrap(),
            pubkey,
            endpoint: PeerEndpoint {
                direct_candidate: None,
                relay: relay_addr(),
            },
        }
    }

    #[test]
    fn add_lookup_remove_lifecycle() {
        let mut table = MeshTable::new();
        let local = [7u8; 32];
        let key_a = [1u8; 32];
        let key_b = [2u8; 32];
        table.add(spec(key_a, "100.64.0.2"), &local, 25).unwrap();
        table.add(spec(key_b, "100.64.0.3"), &local, 25).unwrap();
        assert_eq!(table.len(), 2);

        let vip_a = MeshIp::new("100.64.0.2".parse().unwrap()).unwrap();
        assert!(table.by_vip(vip_a).is_some());

        // distinct demux prefixes
        let hi_a = table.get(&key_a).unwrap().hi24();
        let hi_b = table.get(&key_b).unwrap().hi24();
        assert_ne!(hi_a, hi_b);
        assert!(table.by_hi24(hi_a).is_some());

        // removal erases every index direction
        table.remove(&key_a).unwrap();
        assert!(table.get(&key_a).is_none());
        assert!(table.by_vip(vip_a).is_none());
        assert!(table.by_hi24(hi_a).is_none());
        assert_eq!(table.len(), 1);

        // slot and prefix are reusable for a new peer without collision
        let key_c = [3u8; 32];
        table.add(spec(key_c, "100.64.0.4"), &local, 25).unwrap();
        assert_ne!(table.get(&key_c).unwrap().hi24(), hi_b);
    }

    #[test]
    fn duplicates_rejected() {
        let mut table = MeshTable::new();
        let local = [7u8; 32];
        table
            .add(spec([1u8; 32], "100.64.0.2"), &local, 25)
            .unwrap();
        assert_eq!(
            table.add(spec([1u8; 32], "100.64.0.9"), &local, 25),
            Err(RoutingError::DuplicatePeer)
        );
    }

    #[test]
    fn rejects_duplicate_vip_and_rotates_only_matching_device() {
        let mut table = MeshTable::new();
        let local = [7u8; 32];
        let old = [1u8; 32];
        let new = [2u8; 32];
        table.add(spec(old, "100.64.0.2"), &local, 25).unwrap();
        assert_eq!(
            table.add(spec(new, "100.64.0.2"), &local, 25),
            Err(RoutingError::DuplicateVip)
        );
        let mut replacement = spec(new, "100.64.0.2");
        assert_eq!(
            table.rotate_key(&old, replacement.clone(), &local, 25),
            Err(RoutingError::PeerIdentityMismatch)
        );
        replacement.device = DeviceId("dev-1".into());
        table.rotate_key(&old, replacement, &local, 25).unwrap();
        assert!(table.get(&old).is_none());
        assert_eq!(
            table
                .by_vip(MeshIp::new("100.64.0.2".parse().unwrap()).unwrap())
                .unwrap()
                .pubkey,
            new
        );
        assert_eq!(table.len(), 1);
    }

    #[test]
    fn route_key_derivation_tracks_pubkey() {
        let mut table = MeshTable::new();
        let local = [7u8; 32];
        let key = [42u8; 32];
        table.add(spec(key, "100.64.0.2"), &local, 25).unwrap();
        assert_eq!(
            table.get(&key).unwrap().route_key,
            RouteKey::from_mesh_pubkey(&key)
        );
    }
}
