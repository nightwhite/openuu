//! Who is let in. No service is running here, so nothing ever connects.

use super::*;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use openuu_core::ledger::{MAX_DEVICE_KEYS, TrustedDeviceRecord};
use openuu_core::service::{PairedHost, private_host_id};
use std::net::TcpListener;

const NOWHERE: &str = "http://127.0.0.1:1";

/// This device, with pairings the test makes up.
struct Desk {
    dir: PathBuf,
    ledger: Arc<Mutex<LedgerStore>>,
    network: NetworkService,
}

impl Desk {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("openuu-network-{:x}", rand::random::<u64>()));
        let ledger = Arc::new(Mutex::new(LedgerStore::open_in_memory().unwrap()));
        let desk = Self {
            network: start(&dir, &ledger),
            dir,
            ledger,
        };
        desk.use_service();
        desk
    }

    /// Switch to a service with a new key.
    fn use_service(&self) {
        let key = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 24]>());
        ServiceSettings::update(&self.dir, |_| {
            let mut settings = ServiceSettings::new(NOWHERE, &key)?;
            settings.sharing = true;
            Ok(settings)
        })
        .unwrap();
        self.network.refresh();
    }

    fn scope(&self) -> String {
        self.network.shared.state().scope().unwrap()
    }

    /// The other device may control this one.
    fn pair_controller(&self, other: &Other, platform: DevicePlatform) -> String {
        let key = other.controller.public_key_bytes().to_vec();
        let record = TrustedDeviceRecord {
            device_id: self.controller_id(other),
            name: "Mac".into(),
            platform,
            pubkey_pem: key.clone(),
            created_at: 1,
            last_seen_at: 1,
            revoked: false,
        };
        let mut ledger = self.ledger.lock().unwrap();
        ledger.upsert_trusted_device(&record).unwrap();
        drop(ledger);
        self.network.refresh();
        peer_id(&key)
    }

    fn controller_id(&self, other: &Other) -> String {
        format!("{}{}", self.scope(), other.id)
    }

    /// This device may control the other one.
    fn pair_host(&self, other: &Other) -> String {
        let key = other.host.public_key_bytes();
        ServiceSettings::update(&self.dir, |settings| {
            let mut settings = settings.unwrap();
            settings.hosts.push(PairedHost {
                host_id: private_host_id(&key),
                host_name: format!("Mac · {}", other.id),
                host_pubkey_b64: STANDARD.encode(key),
                fingerprint: PinnedHost::from_pubkey(key).fingerprint,
                signal_url: settings.signal_url.clone(),
                device_id: "this".into(),
            });
            Ok(settings)
        })
        .unwrap();
        self.network.refresh();
        peer_id(&key)
    }

    fn peer(&self, peer_id: &str) -> PeerStatus {
        let peers = self.network.status().peers;
        let mut found = peers.into_iter().filter(|peer| peer.peer_id == peer_id);
        found.next().expect("listed")
    }

    fn allowed(&self) -> Vec<bool> {
        let peers = self.network.status().peers;
        peers.into_iter().map(|peer| peer.allowed).collect()
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn start(dir: &std::path::Path, ledger: &Arc<Mutex<LedgerStore>>) -> NetworkService {
    NetworkService::start(
        NetworkConfig {
            data_dir: dir.to_owned(),
            name: "This Mac".into(),
            proxy_port: 0,
            addresses: Vec::new,
        },
        &HostIdentity::from_seed([1; 32]),
        MasterIdentity::from_seed([2; 32]),
        Arc::clone(ledger),
    )
    .unwrap()
}

/// A cancelled task lets go of its port when the runtime gets to it.
async fn ports_close() {
    tokio::task::yield_now().await;
}

/// Another device with its own keys.
struct Other {
    id: u8,
    host: HostIdentity,
    controller: MasterIdentity,
}

impl Other {
    fn new(id: u8) -> Self {
        Self {
            id,
            host: HostIdentity::from_seed([id; 32]),
            controller: MasterIdentity::from_seed([id + 100; 32]),
        }
    }

    fn card(&self) -> DeviceCard {
        self.card_with_transport([self.id; 32])
    }

    fn card_with_transport(&self, transport: [u8; 32]) -> DeviceCard {
        DeviceCard::issue(
            &format!("Studio {}", self.id),
            DevicePlatform::MacOs,
            transport,
            &[
                (self.host.public_key_bytes().to_vec(), &|m| {
                    self.host.sign_raw(m)
                }),
                (self.controller.public_key_bytes().to_vec(), &|m| {
                    self.controller.sign(m)
                }),
            ],
        )
    }
}

#[tokio::test]
async fn pairings_that_exist_already_open_nothing() {
    let desk = Desk::new();
    desk.pair_controller(&Other::new(10), DevicePlatform::MacOs);
    desk.pair_host(&Other::new(11));
    let status = desk.network.status();
    assert_eq!(desk.allowed(), [false, false]);
    assert!(
        status
            .peers
            .iter()
            .all(|p| p.state == PeerState::NotAllowed)
    );
    assert!(!status.auto_allow);
    // Not even a connection to the service or an open port.
    assert_eq!(status.relay, RelayStatus::Off);
    assert_eq!((status.proxy, status.proxy_error), (None, None));
}

#[tokio::test]
async fn the_switch_lets_in_devices_that_are_paired_later() {
    let desk = Desk::new();
    let early = desk.pair_controller(&Other::new(10), DevicePlatform::MacOs);
    desk.network.set_auto(true).unwrap();
    assert!(desk.network.status().auto_allow);
    assert!(desk.peer(&early).allowed);

    // Either direction of pairing counts.
    let controller = desk.pair_controller(&Other::new(11), DevicePlatform::MacOs);
    let host = desk.pair_host(&Other::new(12));
    for id in [&controller, &host] {
        let peer = desk.peer(id);
        assert_eq!((peer.allowed, peer.state), (true, PeerState::Waiting));
        assert_eq!(peer.ports, None);
    }

    // Without the switch only an explicit decision remains.
    desk.network.allow(&host, Some(vec![22])).unwrap();
    desk.network.set_auto(false).unwrap();
    assert!(!desk.peer(&early).allowed && !desk.peer(&controller).allowed);
    let host = desk.peer(&host);
    assert_eq!((host.allowed, host.ports), (true, Some(vec![22])));
}

#[tokio::test]
async fn the_switch_does_not_let_in_a_device_that_was_revoked_on_its_own() {
    let desk = Desk::new();
    let (one, two) = (Other::new(10), Other::new(11));
    let revoked = desk.pair_controller(&one, DevicePlatform::MacOs);
    let unpaired = desk.pair_controller(&two, DevicePlatform::MacOs);
    desk.network.set_auto(true).unwrap();
    assert_eq!(desk.allowed(), [true, true]);

    desk.network.revoke(&revoked).unwrap();
    let revoke_pairing = |other: &Other| {
        let id = desk.controller_id(other);
        assert!(desk.ledger.lock().unwrap().revoke_device(&id).unwrap());
        desk.network.refresh();
    };
    revoke_pairing(&two);
    // A device without a pairing is not listed at all.
    assert_eq!(desk.allowed(), [false]);

    // Neither the switch nor pairing again changes that.
    desk.network.set_auto(false).unwrap();
    desk.network.set_auto(true).unwrap();
    revoke_pairing(&one);
    for other in [&one, &two] {
        desk.pair_controller(other, DevicePlatform::MacOs);
    }
    assert_eq!(desk.allowed(), [false, false]);
    desk.pair_controller(&Other::new(12), DevicePlatform::MacOs);
    assert_eq!(desk.allowed(), [false, false, true]);

    for id in [&revoked, &unpaired] {
        desk.network.allow(id, None).unwrap();
        assert!(desk.peer(id).allowed);
    }
}

#[tokio::test]
async fn another_service_key_starts_from_nothing() {
    let desk = Desk::new();
    let other = Other::new(10);
    let id = desk.pair_controller(&other, DevicePlatform::MacOs);
    desk.network.set_auto(true).unwrap();
    desk.network.allow(&id, None).unwrap();
    assert!(desk.network.status().proxy.is_some());

    desk.use_service();
    let status = desk.network.status();
    assert_eq!((status.auto_allow, status.proxy), (false, None));
    assert_eq!(status.peers, []);
    desk.pair_controller(&other, DevicePlatform::MacOs);
    assert_eq!(desk.allowed(), [false]);
}

#[tokio::test]
async fn commands_say_why_they_fail() {
    let desk = Desk::new();
    let mac = desk.pair_controller(&Other::new(10), DevicePlatform::MacOs);
    let phone = desk.pair_controller(&Other::new(11), DevicePlatform::Ios);
    let network = &desk.network;
    assert_eq!(
        network.allow("unknown", None),
        Err(NetworkError::UnknownDevice)
    );
    assert_eq!(
        network.allow(&phone, None),
        Err(NetworkError::UnsupportedDevice)
    );
    assert_eq!(
        network.add_forward(&phone, 22, None),
        Err(NetworkError::UnsupportedDevice)
    );
    assert_eq!(
        network.allow(&mac, Some(vec![0])),
        Err(NetworkError::InvalidPort)
    );
    assert_eq!(
        network.add_forward(&mac, 22, None),
        Err(NetworkError::NotAllowed)
    );
    network.set_auto(true).unwrap();
    assert_eq!(desk.peer(&phone).state, PeerState::Unsupported);
    assert!(!desk.peer(&phone).allowed);
    assert_eq!(
        network.add_forward(&mac, 0, None),
        Err(NetworkError::InvalidPort)
    );
    let holder = TcpListener::bind("127.0.0.1:0").unwrap();
    let taken = holder.local_addr().unwrap().port();
    assert_eq!(
        network.add_forward(&mac, 22, Some(taken)),
        Err(NetworkError::PortInUse)
    );
    assert_eq!(network.remove_forward(taken), Ok(false));

    std::fs::remove_file(desk.dir.join(openuu_core::service::SERVICE_FILE)).unwrap();
    assert_eq!(network.set_auto(true), Err(NetworkError::NotConfigured));
    assert_eq!(network.status().peers, []);
}

#[tokio::test]
async fn a_fixed_port_never_changes_and_reports_when_it_is_taken() {
    let mut desk = Desk::new();
    let id = desk.pair_controller(&Other::new(10), DevicePlatform::MacOs);
    desk.network.allow(&id, None).unwrap();
    let port = desk.network.add_forward(&id, 445, None).unwrap();
    assert!(FORWARD_PORTS.contains(&port));
    assert_eq!(desk.network.add_forward(&id, 445, None), Ok(port));
    let other = desk.network.add_forward(&id, 22, None).unwrap();
    assert_ne!(other, port);
    assert_eq!(
        desk.network.add_forward(&id, 80, Some(port)),
        Err(NetworkError::PortInUse)
    );

    // Another program takes the port while this one is not running.
    desk.network = start(&std::env::temp_dir().join("openuu-none"), &desk.ledger);
    ports_close().await;
    let holder = TcpListener::bind(("127.0.0.1", port)).unwrap();
    desk.network = start(&desk.dir, &desk.ledger);
    let forward = |desk: &Desk| {
        let forwards = desk.peer(&id).forwards;
        forwards.into_iter().find(|f| f.local_port == port).unwrap()
    };
    assert_eq!(forward(&desk).error.as_deref(), Some("port_in_use"));
    assert_eq!(forward(&desk).remote_port, 445);
    drop(holder);
    desk.network.refresh();
    assert_eq!(forward(&desk).error, None);

    assert_eq!(desk.network.remove_forward(port), Ok(true));
    ports_close().await;
    TcpListener::bind(("127.0.0.1", port)).expect("closed again");
    desk.network.revoke(&id).unwrap();
    assert_eq!(desk.peer(&id).forwards, []);
}

#[tokio::test]
async fn only_a_card_signed_by_an_allowed_device_opens_a_tunnel() {
    let desk = Desk::new();
    let [allowed, paired, stranger] = [10, 11, 12].map(Other::new);
    let id = desk.pair_host(&allowed);
    let paired_id = desk.pair_host(&paired);
    desk.network.allow(&id, None).unwrap();

    let mut forged = allowed.card();
    forged.transport_key = stranger.card().transport_key;
    let shared = &desk.network.shared;
    shared.introduce(&[forged, paired.card(), stranger.card()]);
    assert!(shared.state().peers.is_empty());
    assert_eq!(desk.peer(&id).state, PeerState::Waiting);

    shared.introduce(&[allowed.card(), paired.card(), stranger.card()]);
    let peer = desk.peer(&id);
    assert_eq!(peer.state, PeerState::Connecting);
    assert_eq!(peer.name, "Studio 10");
    assert_eq!(
        peer.hostname,
        Some(format!("studio-10.{NETWORK_DOMAIN}")),
        "chosen once, when the card is first seen"
    );
    assert_eq!(
        peer.address,
        Some(allowed.card().verify().unwrap().address())
    );
    assert_eq!(desk.peer(&paired_id).state, PeerState::NotAllowed);
    assert_eq!(shared.state().peers.len(), 1);

    // It leaves. The name stays.
    shared.introduce(&[]);
    assert_eq!(desk.peer(&id).state, PeerState::Waiting);
    assert_eq!(desk.peer(&id).hostname, peer.hostname);
}

#[tokio::test]
async fn a_revoked_key_on_the_card_keeps_the_device_out() {
    let desk = Desk::new();
    let other = Other::new(10);
    desk.pair_controller(&other, DevicePlatform::MacOs);
    let id = desk.pair_host(&other);
    let revoked = desk.controller_id(&other);
    desk.ledger.lock().unwrap().revoke_device(&revoked).unwrap();
    // Nobody knows yet that both pairings belong to the same device.
    desk.network.set_auto(true).unwrap();
    assert!(desk.peer(&id).allowed);

    let shared = &desk.network.shared;
    shared.introduce(&[other.card()]);
    assert!(shared.state().peers.is_empty());
    assert_eq!(desk.allowed(), [false]);
}

#[tokio::test]
async fn a_device_with_many_keys_does_not_crowd_others_off_the_roster() {
    let desk = Desk::new();
    // More devices than a third of the list, each carrying the most keys it may.
    let count = 100;
    let others: Vec<Other> = (0..count).map(|n| Other::new(n + 3)).collect();
    let mut ids = Vec::new();
    for other in &others {
        ids.push(desk.pair_controller(other, DevicePlatform::MacOs));
        let keys: Vec<Vec<u8>> = (0..MAX_DEVICE_KEYS)
            .map(|n| {
                if n == 0 {
                    other.controller.public_key_bytes().to_vec()
                } else {
                    let mut key = vec![0xa0 | (other.id % 64); 16];
                    key.extend_from_slice(&[other.id, n as u8][..]);
                    key.extend_from_slice(&[0; 14]);
                    key
                }
            })
            .collect();
        desk.ledger
            .lock()
            .unwrap()
            .record_network_card(&desk.scope(), &keys, "Mac")
            .unwrap();
    }
    desk.network.set_auto(true).unwrap();
    desk.network.refresh();
    let roster = desk.network.shared.state().target().unwrap().roster;
    assert!(roster.len() <= MAX_ROSTER);
    for id in &ids {
        assert!(roster.contains(id), "{id} was left off the roster");
    }
}

#[tokio::test]
async fn hiding_a_key_does_not_help_a_revoked_device() {
    let desk = Desk::new();
    let other = Other::new(10);
    let controller = desk.pair_controller(&other, DevicePlatform::MacOs);
    let host = desk.pair_host(&other);
    let bystander = desk.pair_host(&Other::new(11));
    desk.network.set_auto(true).unwrap();
    let shared = &desk.network.shared;

    // Every computer has two keys. A card with one of them hides the other.
    let sign = |message: &[u8]| other.host.sign_raw(message);
    let key = other.host.public_key_bytes().to_vec();
    let half = DeviceCard::issue("Studio", DevicePlatform::MacOs, [10; 32], &[(key, &sign)]);
    shared.introduce(&[half]);
    assert!(shared.state().peers.is_empty());
    assert_eq!(desk.peer(&host).state, PeerState::Waiting);

    // It can still show a key that nobody has ever seen.
    let disguised = Other {
        controller: MasterIdentity::from_seed([99; 32]),
        ..Other::new(10)
    };
    shared.introduce(&[disguised.card()]);
    assert_eq!(desk.peer(&host).state, PeerState::Connecting);
    assert_eq!(desk.peer(&controller).state, PeerState::Waiting);
    let id = desk.controller_id(&other);
    desk.ledger.lock().unwrap().revoke_device(&id).unwrap();
    desk.network.refresh();
    assert!(shared.state().peers.is_empty());
    shared.introduce(&[disguised.card()]);
    assert!(shared.state().peers.is_empty());
    assert_eq!(desk.allowed(), [false, false]);

    // The owner brings back the one that was a different device after all.
    desk.network.allow(&bystander, None).unwrap();
    assert!(desk.peer(&bystander).allowed && !desk.peer(&host).allowed);
}

#[tokio::test]
async fn a_device_cannot_take_the_place_of_another_one() {
    let desk = Desk::new();
    let (one, two) = (Other::new(10), Other::new(11));
    let first = desk.pair_host(&one);
    let second = desk.pair_host(&two);
    desk.network.set_auto(true).unwrap();
    let copied = two.card_with_transport([one.id; 32]);
    let shared = &desk.network.shared;
    shared.introduce(&[one.card(), copied.clone()]);
    assert_eq!(desk.peer(&first).state, PeerState::Connecting);
    assert_eq!(desk.peer(&second).state, PeerState::Conflict);

    // It gets its own tunnel as soon as it shows its own key.
    shared.introduce(&[one.card(), two.card()]);
    assert_eq!(desk.peer(&second).state, PeerState::Connecting);
}

#[tokio::test]
async fn a_fixed_port_is_open_only_while_its_device_is_allowed() {
    let desk = Desk::new();
    let id = desk.pair_controller(&Other::new(10), DevicePlatform::MacOs);
    desk.network.set_auto(true).unwrap();
    // Not one of the usual ports, which another test could take meanwhile.
    let free = TcpListener::bind("127.0.0.1:0").unwrap().local_addr();
    let port = free.unwrap().port();
    let added = desk.network.add_forward(&id, 445, Some(port));
    assert_eq!(added, Ok(port));
    let listed = |desk: &Desk| {
        let forwards = desk.peer(&id).forwards;
        assert_eq!((forwards.len(), forwards[0].local_port), (1, port));
        forwards[0].error.clone()
    };
    desk.network.set_auto(false).unwrap();
    ports_close().await;
    assert_eq!(listed(&desk), None);
    drop(TcpListener::bind(("127.0.0.1", port)).expect("closed"));
    // It comes back together with the device.
    desk.network.set_auto(true).unwrap();
    assert_eq!(listed(&desk), None);
    TcpListener::bind(("127.0.0.1", port)).expect_err("open again");
}

#[tokio::test]
async fn the_service_is_told_about_every_allowed_device() {
    let desk = Desk::new();
    let count = 100;
    let others: Vec<Other> = (3..3 + count).map(Other::new).collect();
    let scope = desk.scope();
    let mut ledger = desk.ledger.lock().unwrap();
    for other in &others {
        let key = other.controller.public_key_bytes().to_vec();
        ledger
            .upsert_trusted_device(&TrustedDeviceRecord {
                device_id: format!("{scope}{}", other.id),
                name: "Mac".into(),
                platform: DevicePlatform::MacOs,
                pubkey_pem: key,
                created_at: other.id.into(),
                last_seen_at: 1,
                revoked: false,
            })
            .unwrap();
    }
    drop(ledger);
    desk.network.set_auto(true).unwrap();
    // Their cards show a second key each.
    let cards: Vec<DeviceCard> = others.iter().map(Other::card).collect();
    desk.network.shared.introduce(&cards);
    let roster = desk.network.shared.state().target().unwrap().roster;
    let told = |card: &DeviceCard| {
        let card = card.verify().unwrap();
        card.peer_ids().any(|id| roster.contains(&id))
    };
    assert_eq!(cards.iter().filter(|card| told(card)).count(), cards.len());
}

#[tokio::test]
async fn the_card_follows_a_new_controller_key() {
    let desk = Desk::new();
    // Signing out of an account deletes the key. The app creates another one
    // when it pairs the next time.
    let new = crate::runtime::load_or_create_controller_identity(&desk.dir).unwrap();
    desk.network.refresh();
    let card = desk.network.shared.local().card.clone();
    assert_eq!(
        card.keys()[0],
        HostIdentity::from_seed([1; 32]).public_key_bytes()
    );
    assert_eq!(card.keys()[1], new.public_key_bytes());
}

#[tokio::test]
async fn the_entrances_of_another_user_of_this_mac_are_out_of_reach() {
    // Both users run the daemon. The second one finds the usual ports taken,
    // and they lead to devices that know nothing of the second one's peers.
    let desk = Desk::new();
    let state = desk.network.shared.state();
    for port in [PROXY_PORT, *FORWARD_PORTS.start(), *FORWARD_PORTS.end()] {
        assert!(state.is_entrance(port), "{port}");
    }
    assert!(!state.is_entrance(22));
}
