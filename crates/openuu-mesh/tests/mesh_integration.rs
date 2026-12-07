//! End-to-end data-plane tests over an in-memory network.
//!
//! Topology under test:
//!
//! ```text
//!   node A (100.64.0.1)  ── direct candidate (simulated pinhole) ──►  node B (100.64.0.2)
//!         │                                                               │
//!         └──────► relay R (zero-trust forwarder) ◄───────────────────────┘
//! ```
//!
//! The harness executes `MeshAction`s synchronously: every `UdpSend` is either
//! delivered into the target node's `ingest_udp` or — for relay-bound frames —
//! passed through a real `RelayNode`. NAT pinholes are simulated as an
//! admittance rule: direct traffic is delivered only after the receiving
//! node itself has sent toward that source (the state machine property we
//! care about; kernel-level pinhole behaviour is out of scope here).
//! `strict_nat` models a symmetric NAT that never admits unsolicited direct
//! traffic no matter how much the host punches.

use openuu_mesh::keys::MeshKeypair;
use openuu_mesh::model::{DeviceId, MeshIp, OwnerId, PeerEndpoint, RouteKey};
use openuu_mesh::node::{MeshAction, MeshNode};
use openuu_mesh::path::ActivePath;
use openuu_mesh::relay::{REGISTRATION_TTL, RelayAction, RelayAuthorizer, RelayGrant, RelayNode};
use openuu_mesh::routing::PeerSpec;
use std::collections::HashSet;
use std::net::SocketAddr;

fn addr(port: u16) -> SocketAddr {
    SocketAddr::new("192.0.2.1".parse().unwrap(), port)
}

const PORT_A: u16 = 5001;
const PORT_B: u16 = 5002;
const PORT_RELAY: u16 = 41820;

struct TestAuthorizer;
impl RelayAuthorizer for TestAuthorizer {
    fn authorize(&self, _: &RouteKey, _: SocketAddr, credential: &[u8]) -> Option<RelayGrant> {
        (credential == b"valid").then(|| RelayGrant {
            owner: OwnerId("owner-1".into()),
            valid_for: REGISTRATION_TTL,
        })
    }
}

fn ip_packet(src: [u8; 4], dst: [u8; 4], tag: u8) -> Vec<u8> {
    // Minimal IPv4 packet; the mesh reads only version + dst address, the
    // rest is opaque payload as far as the data plane is concerned.
    let len: u16 = 20 + 1;
    let mut p = vec![
        0x45,
        0,
        (len >> 8) as u8,
        (len & 0xff) as u8, // v4/ihl, tos, total len
        0,
        0,
        0,
        0, // id, flags/frag
        64,
        17,
        0,
        0, // ttl, proto=udp, checksum
    ];
    p.extend_from_slice(&src);
    p.extend_from_slice(&dst);
    p.push(tag);
    p
}

struct Harness {
    node_a: MeshNode,
    node_b: MeshNode,
    relay: RelayNode<TestAuthorizer>,
    key_a: MeshKeypair,
    key_b: MeshKeypair,
    /// Simulated NAT admittance: (receiver port, sender port) — a receiver
    /// lets direct traffic in only after itself sending toward that sender.
    pinholes: HashSet<(u16, u16)>,
    strict_nat: bool,
    /// Packets snatched off the wire for manual delivery (reorder/dup tests).
    snatched: Vec<(SocketAddr, SocketAddr, Vec<u8>)>,
    snatching: bool,
    /// Inner packets each node delivered to its "TUN".
    tun_a: Vec<Vec<u8>>,
    tun_b: Vec<Vec<u8>>,
}

impl Harness {
    fn new() -> Self {
        Self::with_keepalive(25)
    }

    fn with_keepalive(keepalive_secs: u16) -> Self {
        let seed_a = [0xAAu8; 32];
        let seed_b = [0xBBu8; 32];
        let key_a = MeshKeypair::from_ed25519_seed(&seed_a);
        let key_b = MeshKeypair::from_ed25519_seed(&seed_b);
        let node_a = MeshNode::new(
            *key_a.secret_bytes(),
            OwnerId("owner-1".into()),
            MeshIp::new("100.64.0.1".parse().unwrap()).unwrap(),
            keepalive_secs,
        );
        let node_b = MeshNode::new(
            *key_b.secret_bytes(),
            OwnerId("owner-1".into()),
            MeshIp::new("100.64.0.2".parse().unwrap()).unwrap(),
            keepalive_secs,
        );
        let mut relay = RelayNode::new(TestAuthorizer);
        let now = std::time::Instant::now();
        assert!(relay.register(
            RouteKey::from_mesh_pubkey(&key_a.public),
            addr(PORT_A),
            b"valid",
            now
        ));
        assert!(relay.register(
            RouteKey::from_mesh_pubkey(&key_b.public),
            addr(PORT_B),
            b"valid",
            now
        ));
        Self {
            node_a,
            node_b,
            relay,
            key_a,
            key_b,
            pinholes: HashSet::new(),
            strict_nat: false,
            snatched: Vec::new(),
            snatching: false,
            tun_a: Vec::new(),
            tun_b: Vec::new(),
        }
    }

    fn spec_for(&self, key: &MeshKeypair, vip: &str, device: &str, direct_port: u16) -> PeerSpec {
        self.spec_with_candidate(key, vip, device, Some(addr(direct_port)))
    }

    fn spec_with_candidate(
        &self,
        key: &MeshKeypair,
        vip: &str,
        device: &str,
        candidate: Option<SocketAddr>,
    ) -> PeerSpec {
        PeerSpec {
            owner: OwnerId("owner-1".into()),
            device: DeviceId(device.into()),
            vip: MeshIp::new(vip.parse().unwrap()).unwrap(),
            pubkey: key.public,
            endpoint: PeerEndpoint {
                direct_candidate: candidate,
                relay: addr(PORT_RELAY),
            },
        }
    }

    /// Connect A and B with direct candidates published.
    fn connect(&mut self) {
        self.connect_inner(true);
    }

    /// Connect A and B with no direct candidates — pure relay topology.
    fn connect_relay_only(&mut self) {
        self.connect_inner(false);
    }

    fn connect_inner(&mut self, with_candidates: bool) {
        let spec_b = if with_candidates {
            self.spec_for(&self.key_b, "100.64.0.2", "dev-b", PORT_B)
        } else {
            self.spec_with_candidate(&self.key_b, "100.64.0.2", "dev-b", None)
        };
        let spec_a = if with_candidates {
            self.spec_for(&self.key_a, "100.64.0.1", "dev-a", PORT_A)
        } else {
            self.spec_with_candidate(&self.key_a, "100.64.0.1", "dev-a", None)
        };
        let actions_a = self.node_a.add_peer(spec_b).unwrap();
        let actions_b = self.node_b.add_peer(spec_a).unwrap();
        self.execute(addr(PORT_A), actions_a);
        self.execute(addr(PORT_B), actions_b);
        for _ in 0..4 {
            self.tick_all();
        }
    }

    fn execute(&mut self, from: SocketAddr, actions: Vec<MeshAction>) {
        for action in actions {
            match action {
                MeshAction::UdpSend { to, bytes } => {
                    // Outbound direct traffic opens the pinhole back at the
                    // sender's own NAT — the essence of hole punching.
                    if (to == addr(PORT_A) || to == addr(PORT_B)) && from != addr(PORT_RELAY) {
                        self.pinholes.insert((from.port(), to.port()));
                    }
                    self.transmit(from, to, bytes);
                }
                MeshAction::TunInject { bytes } => {
                    if from == addr(PORT_A) {
                        self.tun_a.push(bytes);
                    } else {
                        self.tun_b.push(bytes);
                    }
                }
            }
        }
    }

    fn transmit(&mut self, from: SocketAddr, to: SocketAddr, bytes: Vec<u8>) {
        if self.snatching {
            self.snatched.push((from, to, bytes));
            return;
        }
        if to == addr(PORT_RELAY) {
            let action = self
                .relay
                .handle_datagram(from, &bytes, std::time::Instant::now());
            if let RelayAction::Forward {
                to: target,
                bytes: inner,
            } = action
            {
                // The relay strips the OMR header and forwards the bare
                // datagram; delivery is always possible — that reachability
                // is the relay's whole purpose.
                self.deliver(addr(PORT_RELAY), target, inner);
            }
            return;
        }
        if to == addr(PORT_A) || to == addr(PORT_B) {
            let direct = from != addr(PORT_RELAY);
            if direct {
                if self.strict_nat {
                    return; // symmetric NAT: direct never lands
                }
                if !self.pinholes.contains(&(to.port(), from.port())) {
                    return; // NAT drop: receiver never sent toward this source
                }
            }
            self.deliver(from, to, bytes);
        }
    }

    fn deliver(&mut self, from: SocketAddr, to: SocketAddr, bytes: Vec<u8>) {
        let actions = if to == addr(PORT_A) {
            self.node_a.ingest_udp(from, &bytes)
        } else if to == addr(PORT_B) {
            self.node_b.ingest_udp(from, &bytes)
        } else {
            return;
        };
        self.execute(to, actions);
    }

    fn send_inner_from_a(&mut self, tag: u8) {
        let packet = ip_packet([100, 64, 0, 1], [100, 64, 0, 2], tag);
        let actions = self.node_a.ingest_inner_ip(&packet);
        self.execute(addr(PORT_A), actions);
    }

    fn send_inner_from_b(&mut self, tag: u8) {
        let packet = ip_packet([100, 64, 0, 2], [100, 64, 0, 1], tag);
        let actions = self.node_b.ingest_inner_ip(&packet);
        self.execute(addr(PORT_B), actions);
    }

    fn tick_all(&mut self) {
        let actions_a = self.node_a.tick();
        let actions_b = self.node_b.tick();
        self.execute(addr(PORT_A), actions_a);
        self.execute(addr(PORT_B), actions_b);
    }

    /// Deliver snatched packets in the given order (test-controlled).
    fn flush_snatched(&mut self, reverse: bool) {
        let mut batch = std::mem::take(&mut self.snatched);
        if reverse {
            batch.reverse();
        }
        for (from, to, bytes) in batch {
            self.transmit(from, to, bytes);
        }
    }

    fn path_a(&self) -> ActivePath {
        self.node_a
            .table()
            .get(&self.key_b.public)
            .unwrap()
            .path
            .active()
    }

    fn path_b(&self) -> ActivePath {
        self.node_b
            .table()
            .get(&self.key_a.public)
            .unwrap()
            .path
            .active()
    }

    fn tun_b_count(&self, tag: u8) -> usize {
        self.tun_b.iter().filter(|p| p.last() == Some(&tag)).count()
    }

    fn tun_a_count(&self, tag: u8) -> usize {
        self.tun_a.iter().filter(|p| p.last() == Some(&tag)).count()
    }
}

// ---------------------------------------------------------------------------
// Relay path
// ---------------------------------------------------------------------------

#[test]
fn relay_path_establishes_and_carries_inner_packets() {
    let mut h = Harness::new();
    h.connect_relay_only();

    assert_eq!(h.path_a(), ActivePath::Relay);
    assert_eq!(h.path_b(), ActivePath::Relay);
    h.send_inner_from_a(1);
    h.send_inner_from_b(2);
    for _ in 0..4 {
        h.tick_all();
    }
    assert_eq!(
        h.tun_b_count(1),
        1,
        "A's inner packet must reach B exactly once"
    );
    assert_eq!(
        h.tun_a_count(2),
        1,
        "B's inner packet must reach A exactly once"
    );
}

#[test]
fn mtu_limits_match_actual_wireguard_datagram_lengths() {
    use openuu_mesh::mtu::OUTER_PAYLOAD_BUDGET;
    let mut h = Harness::new();
    h.connect();
    let packet = |len: usize| {
        let mut packet = ip_packet([100, 64, 0, 1], [100, 64, 0, 2], 1);
        packet.resize(len, 0x5a);
        packet[2..4].copy_from_slice(&(len as u16).to_be_bytes());
        packet
    };
    let relay_actions = h.node_a.ingest_inner_ip(&packet(1400));
    assert!(
        matches!(&relay_actions[..], [MeshAction::UdpSend { to, bytes }] if *to == addr(PORT_RELAY) && bytes.len() == OUTER_PAYLOAD_BUDGET)
    );
    assert!(h.node_a.ingest_inner_ip(&packet(1401)).is_empty());
    h.node_a
        .force_path(&h.key_b.public, Some(ActivePath::Direct))
        .unwrap();
    let direct_actions = h.node_a.ingest_inner_ip(&packet(1420));
    assert!(
        matches!(&direct_actions[..], [MeshAction::UdpSend { to, bytes }] if *to == addr(PORT_B) && bytes.len() == OUTER_PAYLOAD_BUDGET)
    );
    assert!(h.node_a.ingest_inner_ip(&packet(1421)).is_empty());
}

/// Zero-trust verification: everything the relay forwards is ciphertext. The
/// strongest check available at this layer: capture the exact bytes the relay
/// forwards and confirm the inner plaintext pattern appears nowhere in them,
/// while the system still delivers the packet exactly once (proving the
/// plaintext only ever existed inside noise sessions).
#[test]
fn relay_never_encounters_plaintext() {
    let mut h = Harness::new();
    h.connect_relay_only();

    // distinctive plaintext payload pattern
    let mut inner = ip_packet([100, 64, 0, 1], [100, 64, 0, 2], 0x5A);
    inner.extend_from_slice(b"PLAINTEXT-MARKER-0123456789");
    inner[2] = 0;
    inner[3] = inner.len() as u8;

    // capture what the relay forwards by hooking a snatch after the frame
    // leaves A: relay-bound traffic is the framed ciphertext already.
    h.snatching = true;
    let actions = h.node_a.ingest_inner_ip(&inner);
    h.execute(addr(PORT_A), actions);
    for _ in 0..3 {
        h.tick_all();
    }
    let captured = std::mem::take(&mut h.snatched);
    h.snatching = false;
    assert!(!captured.is_empty(), "relay-bound traffic must exist");
    for (_from, to, bytes) in &captured {
        if *to == addr(PORT_RELAY) {
            assert!(
                !bytes
                    .windows(b"PLAINTEXT-MARKER".len())
                    .any(|w| w == b"PLAINTEXT-MARKER"),
                "plaintext must never appear in relay-bound traffic"
            );
        }
    }
    // now actually deliver the captured traffic — delivery must work
    for (from, to, bytes) in captured {
        h.transmit(from, to, bytes);
    }
    for _ in 0..4 {
        h.tick_all();
    }
    let delivered: Vec<&Vec<u8>> = h
        .tun_b
        .iter()
        .filter(|p| {
            p.windows(b"PLAINTEXT-MARKER".len())
                .any(|w| w == b"PLAINTEXT-MARKER")
        })
        .collect();
    assert_eq!(
        delivered.len(),
        1,
        "the inner packet must arrive exactly once"
    );
}

#[test]
fn symmetric_nat_stays_on_relay_forever() {
    let mut h = Harness::new();
    h.strict_nat = true;
    h.connect(); // candidates exist and probes fire, but nothing lands
    h.send_inner_from_a(3);
    h.send_inner_from_b(4);
    for _ in 0..8 {
        h.tick_all();
    }
    assert_eq!(
        h.path_a(),
        ActivePath::Relay,
        "no direct evidence may ever accumulate"
    );
    assert_eq!(h.path_b(), ActivePath::Relay);
    // and traffic still flows — via the relay
    assert_eq!(h.tun_b_count(3), 1);
    assert_eq!(h.tun_a_count(4), 1);
}

// ---------------------------------------------------------------------------
// Direct path: hole punching and promotion
// ---------------------------------------------------------------------------

#[test]
fn manually_selected_direct_path_carries_traffic_both_ways() {
    let mut h = Harness::new();
    h.connect();
    assert_eq!(h.path_a(), ActivePath::Relay);
    assert_eq!(h.path_b(), ActivePath::Relay);
    h.node_a
        .force_path(&h.key_b.public, Some(ActivePath::Direct))
        .unwrap();
    h.node_b
        .force_path(&h.key_a.public, Some(ActivePath::Direct))
        .unwrap();
    h.send_inner_from_a(90);
    h.send_inner_from_b(91);
    for _ in 0..4 {
        h.tick_all();
    }
    assert_eq!(h.tun_b_count(90), 1);
    assert_eq!(h.tun_a_count(91), 1);
}

#[test]
fn spoofed_candidate_source_does_not_promote() {
    let mut h = Harness::new();
    h.strict_nat = true; // no legitimate direct path can form
    h.connect();
    assert_eq!(h.path_a(), ActivePath::Relay);

    // Attacker sprays garbage UDP at A from B's exact candidate socket
    // address — including handshake-initiation-shaped and data-shaped junk.
    let junks: Vec<Vec<u8>> = vec![
        b"\x01\x00\x00\x00fakeinit-with-garbage-tail".to_vec(),
        vec![4u8, 0, 0, 0, 1, 2, 3, 4, 0, 0, 0, 0, 0, 0, 0, 0, 9, 9, 9, 9],
        vec![2u8, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8],
    ];
    for junk in &junks {
        let actions = h.node_a.ingest_udp(addr(PORT_B), junk);
        h.execute(addr(PORT_A), actions);
    }
    assert_eq!(
        h.path_a(),
        ActivePath::Relay,
        "unauthenticated spoofed traffic must not promote the path"
    );

    // Nor may it disturb the relay service.
    h.send_inner_from_a(60);
    for _ in 0..4 {
        h.tick_all();
    }
    assert_eq!(h.tun_b_count(60), 1);
}

#[test]
fn manual_override_pins_path() {
    let mut h = Harness::new();
    h.connect();
    h.node_a
        .force_path(&h.key_b.public, Some(ActivePath::Relay))
        .unwrap();
    for round in 0..8 {
        h.send_inner_from_a((70 + round) as u8);
        for _ in 0..2 {
            h.tick_all();
        }
    }
    assert_eq!(
        h.path_a(),
        ActivePath::Relay,
        "manual override must hold even when direct evidence accumulates"
    );
}

// ---------------------------------------------------------------------------
// Reordering and duplication
// ---------------------------------------------------------------------------

#[test]
fn reordered_datagrams_both_delivered() {
    let mut h = Harness::new();
    h.connect_relay_only();
    h.snatching = true;
    h.send_inner_from_a(20);
    h.send_inner_from_a(21);
    for _ in 0..2 {
        h.tick_all();
    }
    h.snatching = false;
    h.flush_snatched(true); // reverse wire order
    for _ in 0..4 {
        h.tick_all();
    }
    assert_eq!(
        h.tun_b_count(20),
        1,
        "reordered first packet must deliver exactly once"
    );
    assert_eq!(
        h.tun_b_count(21),
        1,
        "reordered second packet must deliver exactly once"
    );
}

#[test]
fn duplicated_datagrams_deliver_once() {
    let mut h = Harness::new();
    h.connect_relay_only();
    h.snatching = true;
    h.send_inner_from_a(30);
    for _ in 0..2 {
        h.tick_all();
    }
    h.snatching = false;
    let batch: Vec<(SocketAddr, SocketAddr, Vec<u8>)> = h.snatched.clone();
    assert!(!batch.is_empty(), "must have captured wire traffic");
    h.snatched.clear();
    // deliver everything twice — classic UDP duplication
    for (from, to, bytes) in batch.iter().cloned().chain(batch.iter().cloned()) {
        h.transmit(from, to, bytes);
    }
    for _ in 0..4 {
        h.tick_all();
    }
    assert_eq!(
        h.tun_b_count(30),
        1,
        "wireguard replay protection must suppress duplicates"
    );
}

// ---------------------------------------------------------------------------
// Session lifecycle
// ---------------------------------------------------------------------------

#[test]
fn rejects_peer_from_another_owner() {
    let mut h = Harness::new();
    let mut spec = h.spec_for(&h.key_b, "100.64.0.2", "dev-b", PORT_B);
    spec.owner = OwnerId("different-owner".into());
    assert!(matches!(
        h.node_a.add_peer(spec),
        Err(openuu_mesh::node::NodeError::CrossOwner)
    ));
    assert!(h.node_a.table().is_empty());
}

#[test]
fn authenticated_peer_cannot_spoof_another_virtual_ip() {
    let mut h = Harness::new();
    h.connect_relay_only();
    // A is authenticated as 100.64.0.1 but sends with a different source.
    let forged = ip_packet([100, 64, 0, 99], [100, 64, 0, 2], 39);
    let actions = h.node_a.ingest_inner_ip(&forged);
    h.execute(addr(PORT_A), actions);
    assert_eq!(h.tun_b_count(39), 0);
    h.send_inner_from_a(40);
    assert_eq!(h.tun_b_count(40), 1);
}

#[test]
fn removal_erases_forwarding() {
    let mut h = Harness::new();
    h.connect_relay_only();
    h.send_inner_from_a(40);
    for _ in 0..3 {
        h.tick_all();
    }
    assert_eq!(h.tun_b_count(40), 1);

    h.node_a.remove_peer(&h.key_b.public).unwrap();
    h.tun_b.clear();
    h.send_inner_from_a(41);
    for _ in 0..3 {
        h.tick_all();
    }
    assert_eq!(h.tun_b_count(41), 0, "removed peer must receive nothing");

    // And nothing may arrive FROM the removed peer either: B still has its
    // session, but A's side must drop everything unauthenticated-unknown.
    h.send_inner_from_b(42);
    for _ in 0..3 {
        h.tick_all();
    }
    assert_eq!(
        h.tun_a_count(42),
        0,
        "removed peer's traffic must be undeliverable"
    );
}

#[test]
fn key_rotation_recovers_session() {
    let mut h = Harness::new();
    h.connect_relay_only();
    h.send_inner_from_a(50);
    for _ in 0..3 {
        h.tick_all();
    }
    assert_eq!(h.tun_b_count(50), 1);
    // Capture an authenticated B→A data packet from the old session.
    h.snatching = true;
    h.send_inner_from_b(52);
    h.snatching = false;
    let old_frames = std::mem::take(&mut h.snatched);
    assert!(!old_frames.is_empty());

    // B rotates its key material (cert version bump): new device identity,
    // new noise session, new relay route key.
    let old_key_b = h.key_b.public;
    let new_seed_b = [0xBCu8; 32];
    let new_key_b = MeshKeypair::from_ed25519_seed(&new_seed_b);
    h.node_b = MeshNode::new(
        *new_key_b.secret_bytes(),
        OwnerId("owner-1".into()),
        MeshIp::new("100.64.0.2".parse().unwrap()).unwrap(),
        25,
    );
    h.relay.revoke(RouteKey::from_mesh_pubkey(&old_key_b));
    assert!(h.relay.register(
        RouteKey::from_mesh_pubkey(&new_key_b.public),
        addr(PORT_B),
        b"valid",
        std::time::Instant::now()
    ));
    let spec_a = h.spec_with_candidate(&h.key_a, "100.64.0.1", "dev-a", None);
    let actions_b = h.node_b.add_peer(spec_a).unwrap();
    h.execute(addr(PORT_B), actions_b);
    let spec_b = h.spec_with_candidate(&new_key_b, "100.64.0.2", "dev-b", None);
    let actions_a = h.node_a.rotate_peer_key(&old_key_b, spec_b).unwrap();
    assert!(h.node_a.table().get(&old_key_b).is_none());
    assert!(h.node_a.table().get(&new_key_b.public).is_some());
    assert_eq!(h.node_a.table().len(), 1);
    // Deliver the old WireGuard ciphertext directly as if the relay had
    // forwarded it. Replacing B's session must reject it even if a stale
    // relay forwards a packet after the revocation.
    for (_, to, bytes) in old_frames {
        if to == addr(PORT_RELAY) {
            let (_, old_datagram) = openuu_mesh::frame::decode(&bytes).unwrap();
            h.deliver(addr(PORT_RELAY), addr(PORT_A), old_datagram.to_vec());
        }
    }
    assert_eq!(h.tun_a_count(52), 0);
    h.key_b = new_key_b;
    h.execute(addr(PORT_A), actions_a);
    for _ in 0..6 {
        h.tick_all();
    }
    h.tun_b.clear();
    h.send_inner_from_a(51);
    for _ in 0..4 {
        h.tick_all();
    }
    assert_eq!(
        h.tun_b_count(51),
        1,
        "traffic must flow again after key rotation"
    );
}

#[test]
fn keepalive_flows_after_idle() {
    // 1-second keepalive so the test doesn't sleep long.
    let mut h = Harness::with_keepalive(1);
    h.connect_relay_only();
    let before = h.relay.forwarded_count;
    std::thread::sleep(std::time::Duration::from_millis(1300));
    for _ in 0..3 {
        h.tick_all();
    }
    let after = h.relay.forwarded_count;
    assert!(
        after > before,
        "keepalive or timer-driven datagrams must flow while idle (before={before}, after={after})"
    );
}
