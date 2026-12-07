//! Ciphertext-only relay forwarding core.
//!
//! The caller must establish UDP return-routability before invoking
//! `register`. The authorizer must verify the credential's route key and
//! owner and may check the observed endpoint against challenge state. There is
//! no wire registration or per-datagram authentication protocol here; source
//! addresses alone are spoofable and this relay is not production-ready.
//!
//! A relay never possesses peer WireGuard keys or decrypts payloads. Handshake
//! sender indexes are retained as bounded, untrusted routing observations;
//! the frame's target key selects the destination, including on the first
//! handshake before the receiver index is known. Observations do not authorize
//! a sender, and identical indexes belonging to different senders do not
//! collide. A production federation must distribute and authenticate routes
//! and propagate revocations to every relay.

use crate::frame;
use crate::model::{OwnerId, RouteKey};
use crate::mtu;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

pub const TARGET_RATE_BYTES_PER_SEC: u64 = 10 * 1024 * 1024;
pub const TARGET_BURST_BYTES: u64 = TARGET_RATE_BYTES_PER_SEC;
pub const REGISTRATION_TTL: Duration = Duration::from_secs(120);
const MAX_REGISTRATIONS: usize = 65_536;
const MAX_SESSION_OBSERVATIONS: usize = 65_536;
const MAX_OBSERVATIONS_PER_SENDER: usize = 256;

/// A verified grant returned by the caller's credential verifier. `valid_for`
/// must not exceed the credential's remaining validity at the time of this
/// call. The relay caps the registration TTL to the shorter of this duration
/// and `REGISTRATION_TTL`.
pub struct RelayGrant {
    pub owner: OwnerId,
    pub valid_for: Duration,
}

pub trait RelayAuthorizer {
    fn authorize(
        &self,
        route_key: &RouteKey,
        endpoint: SocketAddr,
        credential: &[u8],
    ) -> Option<RelayGrant>;
}

struct Registration {
    endpoint: SocketAddr,
    owner: OwnerId,
    expires_at: Instant,
}

struct TokenBucket {
    tokens: f64,
    capacity: f64,
    refill_per_sec: f64,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(now: Instant) -> Self {
        Self {
            tokens: TARGET_BURST_BYTES as f64,
            capacity: TARGET_BURST_BYTES as f64,
            refill_per_sec: TARGET_RATE_BYTES_PER_SEC as f64,
            last_refill: now,
        }
    }

    fn try_take(&mut self, bytes: usize, now: Instant) -> bool {
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.capacity);
        self.last_refill = now;
        if self.tokens >= bytes as f64 {
            self.tokens -= bytes as f64;
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayAction {
    Forward { to: SocketAddr, bytes: Vec<u8> },
    Drop(DropReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DropReason {
    NotAFrame,
    InvalidDatagram,
    UnknownTarget,
    UnregisteredSender,
    CrossOwner,
    RateLimited,
    SelfTargeted,
}

pub struct RelayNode<A: RelayAuthorizer> {
    registrations: HashMap<RouteKey, Registration>,
    by_endpoint: HashMap<SocketAddr, RouteKey>,
    sender_buckets: HashMap<RouteKey, TokenBucket>,
    target_buckets: HashMap<RouteKey, TokenBucket>,
    // The sender's identity scopes its 32-bit index; the value is the target
    // route and last observation. Never consulted for authentication.
    sessions: HashMap<(RouteKey, u32), (RouteKey, Instant)>,
    revoked: HashSet<RouteKey>,
    authorizer: A,
    pub drop_counts: HashMap<DropReason, u64>,
    pub forwarded_count: u64,
    pub forwarded_bytes: u64,
}

impl<A: RelayAuthorizer> RelayNode<A> {
    pub fn new(authorizer: A) -> Self {
        Self {
            registrations: HashMap::new(),
            by_endpoint: HashMap::new(),
            sender_buckets: HashMap::new(),
            target_buckets: HashMap::new(),
            sessions: HashMap::new(),
            revoked: HashSet::new(),
            authorizer,
            drop_counts: HashMap::new(),
            forwarded_count: 0,
            forwarded_bytes: 0,
        }
    }

    /// Register a verified, return-routable endpoint. The caller is responsible
    /// for the challenge/response; authorization alone does not prove that the
    /// UDP source owns the address. One endpoint may identify only one route;
    /// revoke or unregister the old route before registering a rotated key.
    pub fn register(
        &mut self,
        route_key: RouteKey,
        endpoint: SocketAddr,
        credential: &[u8],
        now: Instant,
    ) -> bool {
        if self.revoked.contains(&route_key) {
            return false;
        }
        let Some(grant) = self.authorizer.authorize(&route_key, endpoint, credential) else {
            return false;
        };
        let ttl = grant.valid_for.min(REGISTRATION_TTL);
        if ttl.is_zero() {
            return false;
        }
        if let Some(existing) = self.by_endpoint.get(&endpoint).copied()
            && existing != route_key
        {
            if self.is_registered_at(&existing, now) {
                return false;
            }
            self.unregister(&existing);
        }
        if !self.registrations.contains_key(&route_key)
            && self.registrations.len() >= MAX_REGISTRATIONS
        {
            self.sweep_expired(now);
            if self.registrations.len() >= MAX_REGISTRATIONS {
                return false;
            }
        }
        if let Some(old) = self.registrations.get(&route_key)
            && old.endpoint != endpoint
        {
            self.by_endpoint.remove(&old.endpoint);
            self.sessions.retain(|(sender, _), _| *sender != route_key);
        }
        self.registrations.insert(
            route_key,
            Registration {
                endpoint,
                owner: grant.owner,
                expires_at: now + ttl,
            },
        );
        self.by_endpoint.insert(endpoint, route_key);
        self.sender_buckets
            .entry(route_key)
            .or_insert_with(|| TokenBucket::new(now));
        self.target_buckets
            .entry(route_key)
            .or_insert_with(|| TokenBucket::new(now));
        true
    }

    /// Remove the active registration and all observations involving it.
    pub fn unregister(&mut self, route_key: &RouteKey) {
        if let Some(registration) = self.registrations.remove(route_key) {
            self.by_endpoint.remove(&registration.endpoint);
        }
        self.sender_buckets.remove(route_key);
        self.target_buckets.remove(route_key);
        self.sessions
            .retain(|(sender, _), (target, _)| sender != route_key && target != route_key);
    }

    /// Apply a revocation from the trusted control plane. A revoked route key
    /// cannot re-register during this process lifetime, even with an otherwise
    /// valid credential. The host must replay persisted revocations on restart
    /// and broadcast them to every relay; neither operation is implemented here.
    pub fn revoke(&mut self, route_key: RouteKey) {
        self.revoked.insert(route_key);
        self.unregister(&route_key);
    }

    pub fn sweep_expired(&mut self, now: Instant) {
        let expired: Vec<_> = self
            .registrations
            .iter()
            .filter(|(_, registration)| registration.expires_at <= now)
            .map(|(key, _)| *key)
            .collect();
        for key in expired {
            self.unregister(&key);
        }
        self.sessions
            .retain(|_, (_, seen)| now.saturating_duration_since(*seen) < REGISTRATION_TTL);
    }

    pub fn is_registered_at(&self, route_key: &RouteKey, now: Instant) -> bool {
        self.registrations
            .get(route_key)
            .is_some_and(|r| r.expires_at > now)
    }

    /// Return a recent handshake sender-index observation. It is untrusted
    /// network metadata, not proof that either peer authenticated a session.
    pub fn observed_session(&self, sender: RouteKey, index: u32, now: Instant) -> Option<RouteKey> {
        let (target, seen) = self.sessions.get(&(sender, index))?;
        (now.saturating_duration_since(*seen) < REGISTRATION_TTL
            && self.is_registered_at(&sender, now)
            && self.is_registered_at(target, now))
        .then_some(*target)
    }

    /// Forward one opaque datagram from an endpoint registered by the caller.
    /// IP/port matching is not per-packet authentication and must not be used
    /// as the sole anti-abuse boundary in a public service.
    pub fn handle_datagram(
        &mut self,
        src: SocketAddr,
        datagram: &[u8],
        now: Instant,
    ) -> RelayAction {
        let Some((target, payload)) = frame::decode(datagram) else {
            return self.drop(DropReason::NotAFrame);
        };
        if datagram.len() > mtu::outer_payload_budget(src)
            || payload.len() < 32
            || frame::is_frame(payload)
        {
            return self.drop(DropReason::InvalidDatagram);
        }
        let Some(sender) = self.by_endpoint.get(&src).copied() else {
            return self.drop(DropReason::UnregisteredSender);
        };
        let Some(source) = self
            .registrations
            .get(&sender)
            .filter(|r| r.expires_at > now)
        else {
            return self.drop(DropReason::UnregisteredSender);
        };
        let Some(dest) = self
            .registrations
            .get(&target)
            .filter(|r| r.expires_at > now)
        else {
            return self.drop(DropReason::UnknownTarget);
        };
        if sender == target {
            return self.drop(DropReason::SelfTargeted);
        }
        if source.owner != dest.owner {
            return self.drop(DropReason::CrossOwner);
        }
        let destination = dest.endpoint;
        if payload.len() > mtu::outer_payload_budget(destination) {
            return self.drop(DropReason::InvalidDatagram);
        }
        // Charge frame bytes and a 48-byte IPv6 UDP/IP header per packet.
        let charge = datagram.len() + 48;
        if !self
            .sender_buckets
            .entry(sender)
            .or_insert_with(|| TokenBucket::new(now))
            .try_take(charge, now)
            || !self
                .target_buckets
                .entry(target)
                .or_insert_with(|| TokenBucket::new(now))
                .try_take(charge, now)
        {
            return self.drop(DropReason::RateLimited);
        }
        // Only handshake initiation/response contain a sender index. A data
        // packet contains a receiver index instead and must not be entered.
        if (payload.len() == 148 && payload[..4] == [1, 0, 0, 0])
            || (payload.len() == 92 && payload[..4] == [2, 0, 0, 0])
        {
            let index = u32::from_le_bytes(payload[4..8].try_into().expect("length checked"));
            let session_key = (sender, index);
            let can_add = self.sessions.len() < MAX_SESSION_OBSERVATIONS
                && self
                    .sessions
                    .keys()
                    .filter(|(owner, _)| *owner == sender)
                    .take(MAX_OBSERVATIONS_PER_SENDER)
                    .count()
                    < MAX_OBSERVATIONS_PER_SENDER;
            if self.sessions.contains_key(&session_key) || can_add {
                self.sessions.insert(session_key, (target, now));
            }
        }
        self.forwarded_count += 1;
        self.forwarded_bytes += payload.len() as u64;
        RelayAction::Forward {
            to: destination,
            bytes: payload.to_vec(),
        }
    }

    fn drop(&mut self, reason: DropReason) -> RelayAction {
        *self.drop_counts.entry(reason).or_insert(0) += 1;
        RelayAction::Drop(reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestAuthorizer;
    impl RelayAuthorizer for TestAuthorizer {
        fn authorize(&self, _: &RouteKey, _: SocketAddr, credential: &[u8]) -> Option<RelayGrant> {
            match credential {
                b"valid" => Some(RelayGrant {
                    owner: OwnerId("owner".into()),
                    valid_for: REGISTRATION_TTL,
                }),
                b"other" => Some(RelayGrant {
                    owner: OwnerId("other".into()),
                    valid_for: Duration::from_secs(1),
                }),
                _ => None,
            }
        }
    }

    fn key(byte: u8) -> RouteKey {
        RouteKey([byte; 16])
    }
    fn ep(port: u16) -> SocketAddr {
        SocketAddr::new("192.0.2.1".parse().unwrap(), port)
    }
    fn setup() -> (RelayNode<TestAuthorizer>, Instant) {
        let now = Instant::now();
        let mut relay = RelayNode::new(TestAuthorizer);
        assert!(relay.register(key(1), ep(1001), b"valid", now));
        assert!(relay.register(key(2), ep(1002), b"valid", now));
        (relay, now)
    }

    #[test]
    fn forwards_ciphertext_unchanged_and_rejects_unauthorized_packets() {
        let (mut relay, now) = setup();
        let payload: Vec<u8> = (0..200u32).map(|i| (i * 31 % 256) as u8).collect();
        let frame = frame::encode(&key(2), &payload);
        assert_eq!(
            relay.handle_datagram(ep(1001), &frame, now),
            RelayAction::Forward {
                to: ep(1002),
                bytes: payload
            }
        );
        assert_eq!(
            relay.handle_datagram(ep(9999), &frame, now),
            RelayAction::Drop(DropReason::UnregisteredSender)
        );
        assert_eq!(
            relay.handle_datagram(ep(1001), &frame::encode(&key(77), &[0; 32]), now),
            RelayAction::Drop(DropReason::UnknownTarget)
        );
        assert_eq!(
            relay.handle_datagram(ep(1001), &frame::encode(&key(2), &[0; 1]), now),
            RelayAction::Drop(DropReason::InvalidDatagram)
        );
        assert!(!relay.register(key(2), ep(9999), b"wrong", now));
        assert_eq!(
            relay.handle_datagram(ep(1001), &frame, now),
            RelayAction::Forward {
                to: ep(1002),
                bytes: frame::decode(&frame).unwrap().1.to_vec()
            }
        );
    }

    #[test]
    fn credential_owner_and_expiry_bound_relay_access() {
        let (mut relay, now) = setup();
        assert!(!relay.register(key(3), ep(1001), b"other", now));
        assert!(relay.register(key(3), ep(1003), b"other", now));
        let frame = frame::encode(&key(3), &[0; 32]);
        assert_eq!(
            relay.handle_datagram(ep(1001), &frame, now),
            RelayAction::Drop(DropReason::CrossOwner)
        );
        assert!(!relay.is_registered_at(&key(3), now + Duration::from_secs(1)));
        assert_eq!(
            relay.handle_datagram(ep(1001), &frame, now + Duration::from_secs(1)),
            RelayAction::Drop(DropReason::UnknownTarget)
        );
    }

    #[test]
    fn revocation_removes_all_session_state_and_blocks_reregistration() {
        let (mut relay, now) = setup();
        let mut handshake = [0u8; 148];
        handshake[..4].copy_from_slice(&1u32.to_le_bytes());
        handshake[4..8].copy_from_slice(&7u32.to_le_bytes());
        let frame = frame::encode(&key(2), &handshake);
        assert!(matches!(
            relay.handle_datagram(ep(1001), &frame, now),
            RelayAction::Forward { .. }
        ));
        assert_eq!(relay.observed_session(key(1), 7, now), Some(key(2)));
        relay.revoke(key(2));
        assert_eq!(relay.observed_session(key(1), 7, now), None);
        assert!(!relay.register(key(2), ep(1002), b"valid", now));
        assert_eq!(
            relay.handle_datagram(ep(1001), &frame, now),
            RelayAction::Drop(DropReason::UnknownTarget)
        );
    }

    #[test]
    fn session_indices_are_scoped_and_expire() {
        let (mut relay, now) = setup();
        let mut init = [0u8; 148];
        init[..4].copy_from_slice(&1u32.to_le_bytes());
        init[4..8].copy_from_slice(&7u32.to_le_bytes());
        relay.handle_datagram(ep(1001), &frame::encode(&key(2), &init), now);
        relay.handle_datagram(ep(1002), &frame::encode(&key(1), &init), now);
        assert_eq!(relay.observed_session(key(1), 7, now), Some(key(2)));
        assert_eq!(relay.observed_session(key(2), 7, now), Some(key(1)));
        let later = now + REGISTRATION_TTL;
        assert_eq!(relay.observed_session(key(1), 7, later), None);
        relay.sweep_expired(later);
        assert!(!relay.is_registered_at(&key(1), later));
    }

    #[test]
    fn session_observations_are_bounded_per_sender() {
        let (mut relay, now) = setup();
        let mut response = [0u8; 92];
        response[..4].copy_from_slice(&2u32.to_le_bytes());
        for index in 0..(MAX_OBSERVATIONS_PER_SENDER as u32 + 3) {
            response[4..8].copy_from_slice(&index.to_le_bytes());
            assert!(matches!(
                relay.handle_datagram(ep(1001), &frame::encode(&key(2), &response), now),
                RelayAction::Forward { .. }
            ));
        }
        assert_eq!(relay.sessions.len(), MAX_OBSERVATIONS_PER_SENDER);
        response[4..8].copy_from_slice(&0u32.to_le_bytes());
        relay.handle_datagram(ep(1002), &frame::encode(&key(1), &response), now);
        assert_eq!(relay.observed_session(key(2), 0, now), Some(key(1)));
        assert_eq!(relay.sessions.len(), MAX_OBSERVATIONS_PER_SENDER + 1);
    }

    #[test]
    fn token_bucket_charges_per_packet_and_refills() {
        let now = Instant::now();
        let mut bucket = TokenBucket::new(now);
        assert!(bucket.try_take(TARGET_BURST_BYTES as usize, now));
        assert!(!bucket.try_take(1, now));
        assert!(bucket.try_take(1024, now + Duration::from_secs(1)));
    }
}
