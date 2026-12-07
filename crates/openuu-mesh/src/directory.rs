//! Directory service interface — **definition only, no implementation**.
//!
//! This is the contract the mesh data plane needs from `openuu-server` once
//! the PostgreSQL migration lands. Nothing in this crate calls it yet; it
//! exists so the server-side work and the agent-side control loop each have
//! a stable, reviewable target type set. Design inputs:
//!
//! - The meshnet review's lifecycle findings: revocation must propagate to
//!   the data plane *atomically* (`remove_peer` exists precisely for this),
//!   and full-snapshot topology is acceptable at personal-mesh scale but must
//!   carry a revision so deltas can replace it later without a flag day.
//! - The architecture decision (2026-12-07): devices authenticate with their
//!   owner-signed `DeviceCertificate`; there is **no** meshnet-style parallel
//!   bearer-token registration. The directory operations below hang off the
//!   existing owner session; this trait models only the mesh-specific
//!   payload exchange.
//! - Relay federation: assignments name a home relay by stable id plus its
//!   current UDP endpoints, so self-hosted relays can join the directory.
//!
//! # What the server must provide (checklist for the PG-migration session)
//!
//! 1. Virtual IP allocation out of `100.64.0.0/10`, per-owner namespace,
//!    transactional cursor (meshnet's `SELECT ... FOR UPDATE` pattern is fine).
//! 2. `mesh_device` rows binding `{owner_id, device_id, cert_version}` →
//!    `{mesh_ip, mesh_x25519_pubkey, home_relay}` — key material is the
//!    certificate-derived X25519 public key (see `keys`), so `cert_version`
//!    rotation invalidates old bindings.
//! 3. Topology snapshot/delta distribution over the existing owner WebSocket,
//!    including `removed` device ids so revocation is positive information,
//!    not absence-with-a-timeout (meshnet's `removed_device_ids` was stubbed
//!    empty forever — the single worst lifecycle bug there).
//! 4. Endpoint exchange: observed/reflexive UDP endpoints of online devices,
//!    distributed as *candidates* — the data plane treats them as unproven
//!    hints regardless of source.
//! 5. Relay directory: which relays exist, their UDP endpoints, and
//!    TURN-style time-limited HMAC credentials authorizing a device to
//!    register a route key on its home relay (the production implementation
//!    of `relay::RelayAuthorizer` verifies exactly these).
//! 6. Revocation events with monotonic cursors so reconnecting devices can
//!    catch up without a full re-sync.

use crate::model::{DeviceId, MeshIp, OwnerId, RouteKey, X25519Pubkey};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use zeroize::Zeroize;

/// What a device presents when joining the mesh. The certificate itself is
/// verified by the account layer *before* any of this is consulted — these
/// fields are the mesh-relevant projection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshRegistration {
    pub owner: OwnerId,
    pub device: DeviceId,
    /// The certificate version this registration is bound to. A bump means
    /// new key material: the directory must rebind, and peers must rebuild
    /// sessions (`MeshNode::rotate_peer_key`).
    pub cert_version: u64,
    /// Device certificate ed25519 public key. The mesh X25519 public key is
    /// derived from it (`keys::x25519_public_from_ed25519_public`) — peers
    /// can independently verify the binding, no trust in the directory's
    /// arithmetic required.
    pub device_ed25519_pubkey: [u8; 32],
    /// The UDP port the device actually listens on, self-reported. Combined
    /// with server-side source observation to form candidates.
    pub listen_port: u16,
}

/// The directory's answer: the device's own assignment.
#[derive(Serialize, Deserialize)]
pub struct MeshAssignment {
    pub mesh_ip: MeshIp,
    /// Derived X25519 public key the directory computed. The device must
    /// verify it matches its own derivation; a mismatch means directory
    /// corruption or an attack, and the assignment must be refused.
    pub mesh_x25519_pubkey: X25519Pubkey,
    pub home_relay: RelayInfo,
    /// Credential for this device only; never include it in peer topology.
    pub relay_credential: RelayCredential,
}

#[derive(Serialize, Deserialize)]
pub struct RelayCredential {
    /// Opaque credential whose integrity and expiry the authorizer verifies.
    pub token: Vec<u8>,
    /// Informational expiry; authorization must use the authenticated token.
    pub expires_unix: i64,
}

impl Drop for RelayCredential {
    fn drop(&mut self) {
        self.token.zeroize();
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayInfo {
    /// Stable relay identifier (directory-assigned; federated relays carry
    /// the operator's chosen unique name).
    pub relay_id: String,
    /// Public UDP endpoints of the relay, preference-ordered. Multiple
    /// endpoints cover NLB EIP redundancy and future multi-node UDP pools.
    pub endpoints: Vec<SocketAddr>,
}

/// One peer as the data plane needs to know it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshPeerInfo {
    pub device: DeviceId,
    pub mesh_ip: MeshIp,
    /// Serialized owner-signed device certificate. The adapter must verify
    /// its signature, owner, device id, version and revocation status before
    /// accepting this peer; this crate does not perform that verification.
    pub signed_device_certificate: Vec<u8>,
    /// Must match the verified certificate; local conversion alone does not
    /// protect against a directory substituting an unsigned public key.
    pub device_ed25519_pubkey: [u8; 32],
    pub cert_version: u64,
    /// Candidate direct UDP endpoints: unproven hints, newest first.
    pub direct_candidates: Vec<SocketAddr>,
    pub relay: RelayInfo,
    pub online: bool,
}

/// Topology distribution unit. `revision` is monotonic per owner; `removed`
/// is always authoritative, never best-effort. A full snapshot is simply a
/// delta with `complete: true` — one wire type, two population patterns,
/// no protocol fork.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopologyUpdate {
    pub revision: u64,
    pub complete: bool,
    pub peers: Vec<MeshPeerInfo>,
    /// Device ids revoked/removed since the previous revision. The data
    /// plane maps these to sessions and erases them (`MeshNode::remove_peer`)
    /// — the mechanism that makes certificate revocation real at the network
    /// layer.
    pub removed: Vec<DeviceId>,
}

/// Revocations for a relay to apply with `RelayNode::revoke`. Revisions allow
/// reconnecting relays to replay missed events before accepting registrations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayRevocations {
    pub revision: u64,
    /// True when this batch is a full snapshot rather than a delta.
    pub complete: bool,
    pub revoked: Vec<RouteKey>,
}

/// The service interface. Async because the real implementation is networked;
/// the data-plane core never sees it — an agent-side control task implements
/// the driving.
///
/// Error type left to implementors: the contract that matters is behavioural
/// (retryability, revocation positivity), not a shared error enum.
pub trait MeshDirectory {
    /// Register this device (idempotent per cert_version) and return its
    /// assignment.
    fn register(
        &self,
        registration: &MeshRegistration,
    ) -> impl std::future::Future<Output = anyhow::Result<MeshAssignment>> + Send;

    /// Heartbeat/report: publishes this device's listen port and liveness,
    /// returns the newest topology revision number so the caller knows
    /// whether a sync is needed. Implementations may fold this into a
    /// long-lived event stream instead.
    fn heartbeat(
        &self,
        listen_port: u16,
    ) -> impl std::future::Future<Output = anyhow::Result<u64>> + Send;

    /// Fetch the topology since `since_revision` (0 = full snapshot).
    fn sync_topology(
        &self,
        since_revision: u64,
    ) -> impl std::future::Future<Output = anyhow::Result<TopologyUpdate>> + Send;

    /// Return relay revocations newer than the persisted revision. Access to
    /// this feed must be restricted to an authenticated relay.
    fn relay_revocations(
        &self,
        relay_id: &str,
        since_revision: u64,
    ) -> impl std::future::Future<Output = anyhow::Result<RelayRevocations>> + Send;

    /// Stream of topology updates pushed by the server (WebSocket in
    /// production). Separate from `sync_topology` because push and pull have
    /// different failure semantics: pull is authoritative, push is latency.
    fn subscribe(
        &self,
    ) -> impl std::future::Future<Output = anyhow::Result<Box<dyn TopologyStream>>> + Send;
}

/// Boxed stream abstraction so implementors can pick their own channel type.
/// (`async fn` in a trait is not object-safe, hence the explicit boxed
/// future — the type erasure lives exactly at this boundary and nowhere
/// else.)
pub trait TopologyStream: Send {
    fn next<'a>(
        &'a mut self,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Option<anyhow::Result<TopologyUpdate>>> + Send + 'a>,
    >;
}
