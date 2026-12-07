//! IO-free shared types: identities, virtual IPs, endpoints, route keys.
//!
//! These types are the vocabulary the data plane, the relay and the directory
//! interface all speak. They carry no behaviour beyond validation.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::net::{Ipv4Addr, SocketAddr};

/// The mesh virtual network. All peer traffic is `100.64.0.0/10` (CGNAT
/// range), per the architecture design. Assignments come from the directory;
/// the data plane never invents addresses.
pub const VIRTUAL_NET_OCTETS: [u8; 2] = [100, 64];

pub fn in_virtual_net(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == VIRTUAL_NET_OCTETS[0] && (o[1] & 0xC0) == VIRTUAL_NET_OCTETS[1]
}

/// Owner account identifier, as issued by the openuu account system
/// (`rsdesk-owner-v1:` hash form today — a frozen wire value; opaque string
/// here — the data plane never parses it, only compares it).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OwnerId(pub String);

impl fmt::Display for OwnerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Device identifier within an owner account. Opaque string; the data plane
/// treats the wireguard public key as the cryptographic identity and uses this
/// only for bookkeeping, directory correlation and revocation events.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeviceId(pub String);

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A mesh virtual IPv4 address. Construction validates membership in
/// `100.64.0.0/10`; everywhere else the type is proof of validity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "Ipv4Addr", into = "Ipv4Addr")]
pub struct MeshIp(Ipv4Addr);

impl MeshIp {
    pub fn new(ip: Ipv4Addr) -> Option<Self> {
        in_virtual_net(ip).then_some(Self(ip))
    }

    pub fn get(&self) -> Ipv4Addr {
        self.0
    }
}

impl TryFrom<Ipv4Addr> for MeshIp {
    type Error = &'static str;

    fn try_from(ip: Ipv4Addr) -> Result<Self, Self::Error> {
        Self::new(ip).ok_or("mesh address must be in 100.64.0.0/10")
    }
}

impl From<MeshIp> for Ipv4Addr {
    fn from(ip: MeshIp) -> Self {
        ip.0
    }
}

impl fmt::Display for MeshIp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// An X25519 public key — either a peer's mesh transport key (derived from its
/// device certificate key, see `keys`) or the relay bootstrap key.
pub type X25519Pubkey = [u8; 32];

/// A 128-bit relay routing key: `SHA-256(mesh_x25519_pubkey)[..16]`.
///
/// Why not meshnet's 32-bit device slot: that integer was server-local state
/// with a lifecycle tied to a database row — exactly the lifecycle leak the
/// meshnet review documented (revoked devices kept stale sessions). A
/// hash-derived key is stable across relay restarts and does not require a
/// server-local integer allocation. It is a routing identifier, not proof
/// of key ownership or authorization. Federated relays still need trusted
/// route distribution and authenticated registrations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RouteKey(pub [u8; 16]);

impl RouteKey {
    pub fn from_mesh_pubkey(pubkey: &X25519Pubkey) -> Self {
        use sha2::{Digest as _, Sha256};
        let digest = Sha256::digest(pubkey);
        Self(digest[..16].try_into().expect("sha256 half"))
    }
}

impl fmt::Display for RouteKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in &self.0[..4] {
            write!(f, "{b:02x}")?;
        }
        write!(f, "…")
    }
}

/// A peer's network reachability as published by the directory/endpoint
/// exchange. Direct candidates are unverified hints. A caller that manually
/// selects one is responsible for confirming that it is usable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerEndpoint {
    /// UDP endpoint the peer is (allegedly) reachable at directly, observed
    /// server-side or self-reported. Treated as a hint until proven.
    pub direct_candidate: Option<SocketAddr>,
    /// UDP endpoint of the peer's home relay: always considered usable, since
    /// worst case the relay drops traffic it cannot place — it cannot
    /// impersonate plaintext (it never sees any).
    pub relay: SocketAddr,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_net_membership() {
        assert!(in_virtual_net("100.64.0.1".parse().unwrap()));
        assert!(in_virtual_net("100.127.255.254".parse().unwrap()));
        assert!(!in_virtual_net("100.63.255.255".parse().unwrap()));
        assert!(!in_virtual_net("100.128.0.1".parse().unwrap()));
        assert!(!in_virtual_net("192.168.1.1".parse().unwrap()));
    }

    #[test]
    fn mesh_ip_validates() {
        assert!(MeshIp::new("100.64.0.2".parse().unwrap()).is_some());
        assert!(MeshIp::new("8.8.8.8".parse().unwrap()).is_none());
        assert!(serde_json::from_str::<MeshIp>("\"100.64.0.2\"").is_ok());
        assert!(serde_json::from_str::<MeshIp>("\"8.8.8.8\"").is_err());
    }

    #[test]
    fn route_key_is_stable_and_distinct() {
        let a = RouteKey::from_mesh_pubkey(&[1u8; 32]);
        let b = RouteKey::from_mesh_pubkey(&[2u8; 32]);
        assert_eq!(a, RouteKey::from_mesh_pubkey(&[1u8; 32]));
        assert_ne!(a, b);
    }
}
