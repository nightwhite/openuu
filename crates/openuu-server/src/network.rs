//! Introduces devices that allow each other and forwards their ciphertext.
//!
//! The service learns who talks to whom, when and how much. It cannot read or
//! forge anything: every datagram belongs to a WireGuard session between the
//! two devices, and a device recognises the others by keys it already knows.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::{Sink, SinkExt as _, Stream, StreamExt as _};
use openuu_core::network::{
    DeviceCard, MAX_ROSTER, NetworkClientMessage, NetworkServerMessage, VerifiedCard,
};
use openuu_mesh::frame;
use openuu_mesh::model::RouteKey;
use tokio::sync::{Notify, mpsc};
use tokio::time::{Instant, interval, sleep, timeout};

const JOIN_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const PING_INTERVAL: Duration = Duration::from_secs(20);
/// A device that has not even answered two pings is gone.
pub(crate) const SILENT: Duration = Duration::from_secs(50);
/// Fits a card with four identities and a full roster.
const MAX_MESSAGE: usize = 16 * 1024;
/// More than any datagram of a tunnel that carries 1280-byte packets.
const MAX_DATAGRAM: usize = 1_500;
const MAX_DEVICES: usize = 512;
/// Datagrams waiting for one device, enough for a full window of one TCP
/// connection. TCP inside the tunnel slows down when more are dropped, so a
/// slow device neither blocks others nor fills memory.
const QUEUED_DATAGRAMS: usize = 512;
/// What one device can send, so that a file transfer leaves room for signaling.
const BYTES_PER_SECOND: f64 = 4.0 * 1024.0 * 1024.0;
const BURST_BYTES: f64 = 1024.0 * 1024.0;
/// Handling a message takes time, no matter how small it is.
const LEAST_COST: usize = 256;
/// A roster makes the service compare devices, so it costs more than its size.
const ROSTER_COST: usize = 64 * 1024;

pub(crate) struct NetworkService {
    service_key: String,
    stun: Vec<String>,
    devices: Mutex<Devices>,
}

impl NetworkService {
    pub fn new(service_key: String, stun: Vec<String>) -> Self {
        Self {
            service_key,
            stun,
            devices: Mutex::default(),
        }
    }

    fn devices(&self) -> std::sync::MutexGuard<'_, Devices> {
        self.devices
            .lock()
            .unwrap_or_else(|broken| broken.into_inner())
    }
}

/// Connected devices by the number of their connection.
///
/// Relay frames address a device by its transport key. That key is on the card
/// but proven only inside the tunnel, so anybody who has seen it can claim it.
/// Such a claim must neither push out the real device nor receive its
/// datagrams, which is why only proven identities count here.
#[derive(Default)]
struct Devices {
    connected: BTreeMap<u64, Device>,
    next_connection: u64,
}

struct Device {
    card: DeviceCard,
    route: RouteKey,
    ids: Vec<String>,
    /// Peer IDs this device allows.
    allows: HashSet<String>,
    /// The only sender. Removing the device ends its connection.
    datagrams: mpsc::Sender<Bytes>,
    peers_changed: Arc<Notify>,
}

/// What one connection holds while its device is connected.
struct Connection {
    number: u64,
    datagrams: mpsc::Receiver<Bytes>,
    peers_changed: Arc<Notify>,
}

impl Device {
    fn allows(&self, other: &Self) -> bool {
        other.ids.iter().any(|id| self.allows.contains(id))
    }

    fn is_mutual(&self, other: &Self) -> bool {
        self.allows(other) && other.allows(self)
    }
}

impl Devices {
    /// The latest connection of a device wins. After a change of network the
    /// earlier one can take minutes to fail.
    fn join(&mut self, card: &VerifiedCard) -> Option<Connection> {
        let ids: Vec<String> = card.peer_ids().collect();
        let earlier: Vec<u64> = self
            .connected
            .iter()
            .filter(|(_, device)| device.ids.iter().any(|id| ids.contains(id)))
            .map(|(number, _)| *number)
            .collect();
        for number in earlier {
            self.leave(number);
        }
        if self.connected.len() >= MAX_DEVICES {
            return None;
        }
        let (sender, datagrams) = mpsc::channel(QUEUED_DATAGRAMS);
        let peers_changed = Arc::new(Notify::new());
        self.next_connection += 1;
        self.connected.insert(
            self.next_connection,
            Device {
                card: card.card().clone(),
                route: RouteKey::from_mesh_pubkey(&card.transport_key()),
                ids,
                allows: HashSet::new(),
                datagrams: sender,
                peers_changed: Arc::clone(&peers_changed),
            },
        );
        Some(Connection {
            number: self.next_connection,
            datagrams,
            peers_changed,
        })
    }

    fn leave(&mut self, connection: u64) {
        self.notify_allowed(connection);
        self.connected.remove(&connection);
    }

    fn set_allowed(&mut self, connection: u64, allows: HashSet<String>) {
        self.notify_allowed(connection);
        if let Some(device) = self.connected.get_mut(&connection) {
            device.allows = allows;
            device.peers_changed.notify_one();
        }
        self.notify_allowed(connection);
    }

    /// The other devices where both sides allow each other.
    fn allowed(&self, connection: u64, device: &Device) -> impl Iterator<Item = &Device> {
        self.connected
            .iter()
            .filter(move |(number, peer)| **number != connection && device.is_mutual(peer))
            .map(|(_, peer)| peer)
    }

    /// Tell the devices that may see a change of this one to look again.
    fn notify_allowed(&self, connection: u64) {
        if let Some(device) = self.connected.get(&connection) {
            for peer in self.allowed(connection, device) {
                peer.peers_changed.notify_one();
            }
        }
    }

    fn peers(&self, connection: u64) -> Option<Vec<DeviceCard>> {
        let device = self.connected.get(&connection)?;
        let peers = self.allowed(connection, device);
        Some(peers.map(|peer| peer.card.clone()).collect())
    }

    /// The datagram is part of a buffer that also holds other messages. What
    /// waits for a device is therefore a copy, or it would keep all of them.
    fn forward(&self, connection: u64, target: RouteKey, datagram: &[u8]) {
        let Some(device) = self.connected.get(&connection) else {
            return;
        };
        for (number, peer) in &self.connected {
            if peer.route == target
                && *number != connection
                && device.is_mutual(peer)
                && let Ok(place) = peer.datagrams.try_reserve()
            {
                place.send(Bytes::copy_from_slice(datagram));
            }
        }
    }
}

struct Allowance {
    bytes: f64,
    since: Instant,
}

impl Allowance {
    fn new(now: Instant) -> Self {
        Self {
            bytes: BURST_BYTES,
            since: now,
        }
    }

    /// Returns how long to stop reading. The device then slows down by itself,
    /// while dropping datagrams would make it send them again.
    fn spend(&mut self, now: Instant, bytes: usize) -> Duration {
        let earned = (now - self.since).as_secs_f64() * BYTES_PER_SECOND;
        self.bytes = BURST_BYTES.min(self.bytes + earned) - bytes as f64;
        self.since = now;
        Duration::from_secs_f64((-self.bytes).max(0.0) / BYTES_PER_SECOND)
    }
}

pub(crate) async fn connect(
    State(service): State<Arc<NetworkService>>,
    upgrade: WebSocketUpgrade,
) -> Response {
    upgrade
        .max_message_size(MAX_MESSAGE)
        .max_frame_size(MAX_MESSAGE)
        .on_upgrade(move |socket| async move {
            let _ = serve(&service, socket).await;
        })
}

fn text(message: &NetworkServerMessage) -> Message {
    let json = serde_json::to_string(message).expect("plain data");
    Message::Text(json.into())
}

async fn serve(service: &NetworkService, mut socket: WebSocket) -> Option<()> {
    let nonce: [u8; 32] = rand::random();
    let challenge = NetworkServerMessage::Challenge {
        nonce: STANDARD.encode(nonce),
        stun: service.stun.clone(),
    };
    socket.send(text(&challenge)).await.ok()?;
    let card = timeout(JOIN_TIMEOUT, joined(service, &nonce, &mut socket))
        .await
        .ok()??;
    let mut connection = service.devices().join(&card)?;
    let number = connection.number;
    let (mut sink, mut stream) = socket.split();
    // Reading goes on while a slow device holds up writing, and the other way
    // round. Otherwise two full buffers would block each other for good.
    tokio::select! {
        () = receive(service, number, &mut stream) => {}
        _ = deliver(service, &mut connection, &mut sink) => {}
    }
    service.devices().leave(number);
    Some(())
}

/// Runs until the device stops accepting data or connects anew.
async fn deliver(
    service: &NetworkService,
    connection: &mut Connection,
    sink: &mut (impl Sink<Message> + Unpin),
) -> Option<()> {
    let mut ping = interval(PING_INTERVAL);
    loop {
        let message = tokio::select! {
            datagram = connection.datagrams.recv() => Message::Binary(datagram?),
            // This also answers every roster, even if nobody is there or the
            // list is the same as before. The device has ended everything with
            // those it took off its roster for a moment.
            () = connection.peers_changed.notified() => {
                let cards = service.devices().peers(connection.number)?;
                text(&NetworkServerMessage::Peers { cards })
            }
            _ = ping.tick() => Message::Ping(Bytes::new()),
        };
        sink.send(message).await.ok()?;
    }
}

/// Read the answer to the challenge. Holding the service key is not enough,
/// the device has to prove every identity on its card.
async fn joined(
    service: &NetworkService,
    nonce: &[u8; 32],
    socket: &mut WebSocket,
) -> Option<VerifiedCard> {
    loop {
        match socket.recv().await?.ok()? {
            Message::Text(message) => {
                let Ok(NetworkClientMessage::Join { card, proofs }) =
                    serde_json::from_str(&message)
                else {
                    return None;
                };
                let card = card.verify().ok()?;
                return card
                    .verify_proofs(&service.service_key, nonce, &proofs)
                    .then_some(card);
            }
            Message::Ping(_) | Message::Pong(_) => {}
            _ => return None,
        }
    }
}

async fn receive(
    service: &NetworkService,
    number: u64,
    stream: &mut (impl Stream<Item = Result<Message, axum::Error>> + Unpin),
) {
    let mut allowance = Allowance::new(Instant::now());
    while let Ok(Some(Ok(message))) = timeout(SILENT, stream.next()).await {
        let cost = match &message {
            Message::Binary(bytes) => bytes.len().max(LEAST_COST),
            _ => ROSTER_COST,
        };
        let pause = allowance.spend(Instant::now(), cost);
        // Even an empty sleep takes a millisecond, too long for each datagram.
        if !pause.is_zero() {
            sleep(pause).await;
        }
        match message {
            Message::Binary(bytes) => {
                if let Some((target, datagram)) = frame::decode(&bytes)
                    && datagram.len() <= MAX_DATAGRAM
                {
                    service.devices().forward(number, target, datagram);
                }
            }
            Message::Text(message) => match serde_json::from_str(&message) {
                Ok(NetworkClientMessage::Roster { peers }) if peers.len() <= MAX_ROSTER => {
                    let allowed = peers.into_iter().collect();
                    service.devices().set_allowed(number, allowed);
                }
                _ => return,
            },
            Message::Close(_) => return,
            Message::Ping(_) | Message::Pong(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openuu_core::auth::HostIdentity;
    use openuu_core::network::peer_id;
    use openuu_core::protocol::DevicePlatform;

    fn card(id: u8) -> VerifiedCard {
        let host = HostIdentity::from_seed([id; 32]);
        DeviceCard::issue(
            &format!("Mac {id}"),
            DevicePlatform::MacOs,
            [id; 32],
            &[(host.public_key_bytes().to_vec(), &|m| host.sign_raw(m))],
        )
        .verify()
        .unwrap()
    }

    fn ids(cards: &[&VerifiedCard]) -> HashSet<String> {
        cards.iter().map(|card| peer_id(&card.keys()[0])).collect()
    }

    fn route(card: &VerifiedCard) -> RouteKey {
        RouteKey::from_mesh_pubkey(&card.transport_key())
    }

    fn names(devices: &Devices, of: &Connection) -> Vec<String> {
        let mut names: Vec<_> = devices
            .peers(of.number)
            .unwrap()
            .into_iter()
            .map(|card| card.name)
            .collect();
        names.sort();
        names
    }

    fn told(connection: &Connection) -> bool {
        use futures_util::FutureExt as _;
        connection.peers_changed.notified().now_or_never().is_some()
    }

    #[test]
    fn only_devices_that_allow_each_other_learn_of_each_other() {
        let mut devices = Devices::default();
        let (a, b, c) = (card(1), card(2), card(3));
        let [mut to_a, mut to_b, to_c] =
            [&a, &b, &c].map(|card| devices.join(card).expect("free slot"));
        let hello = Bytes::from_static(b"hello");

        devices.set_allowed(to_a.number, ids(&[&b]));
        // C wants everybody and knows every key the service knows.
        devices.set_allowed(to_c.number, ids(&[&a, &b, &c]));
        assert!(told(&to_a) && told(&to_c) && !told(&to_b));
        for connection in [&to_a, &to_b, &to_c] {
            assert!(names(&devices, connection).is_empty());
        }
        devices.forward(to_a.number, route(&b), &hello);
        devices.forward(to_c.number, route(&a), &hello);
        assert!(to_b.datagrams.try_recv().is_err());
        assert!(to_a.datagrams.try_recv().is_err());

        devices.set_allowed(to_b.number, ids(&[&a]));
        assert!(told(&to_a) && told(&to_b) && !told(&to_c));
        assert_eq!(names(&devices, &to_a), ["Mac 2"]);
        assert_eq!(names(&devices, &to_b), ["Mac 1"]);
        assert!(names(&devices, &to_c).is_empty());
        devices.forward(to_a.number, route(&b), &hello);
        assert_eq!(to_b.datagrams.try_recv().unwrap(), hello);

        // Either side can end it alone.
        devices.set_allowed(to_a.number, HashSet::new());
        assert!(told(&to_b));
        assert!(names(&devices, &to_b).is_empty());
        devices.forward(to_b.number, route(&a), &hello);
        assert!(to_a.datagrams.try_recv().is_err());
    }

    #[test]
    fn a_new_connection_replaces_the_old_one_of_the_same_device() {
        let mut devices = Devices::default();
        let (a, b) = (card(1), card(2));
        let to_a = devices.join(&a).unwrap();
        let mut old = devices.join(&b).unwrap();
        devices.set_allowed(to_a.number, ids(&[&b]));
        devices.set_allowed(old.number, ids(&[&a]));
        while told(&to_a) {}

        let new = devices.join(&b).unwrap();
        assert!(told(&to_a));
        assert!(names(&devices, &to_a).is_empty());
        assert!(matches!(
            old.datagrams.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
        // Nothing the old connection still does affects the new one.
        devices.set_allowed(old.number, ids(&[&a]));
        devices.leave(old.number);
        assert!(devices.peers(old.number).is_none());
        assert!(names(&devices, &new).is_empty());

        devices.set_allowed(new.number, ids(&[&a]));
        assert_eq!(names(&devices, &to_a), ["Mac 2"]);
        while told(&to_a) {}
        devices.leave(new.number);
        assert!(told(&to_a));
        assert!(names(&devices, &to_a).is_empty());
    }

    #[test]
    fn a_copied_transport_key_does_not_disturb_its_owner() {
        // A device that was revoked still knows the card of the other one.
        let (a, b) = (card(1), card(2));
        let copy = {
            let host = HostIdentity::from_seed([9; 32]);
            let keys: [openuu_core::network::IdentitySigner<'_>; 1] =
                [(host.public_key_bytes().to_vec(), &|m| host.sign_raw(m))];
            DeviceCard::issue("Copy", DevicePlatform::MacOs, b.transport_key(), &keys)
                .verify()
                .unwrap()
        };
        for copy_first in [false, true] {
            let mut devices = Devices::default();
            let to_a = devices.join(&a).unwrap();
            devices.set_allowed(to_a.number, ids(&[&b]));
            let mut to_copy = copy_first.then(|| devices.join(&copy).unwrap());
            let mut to_b = devices.join(&b).unwrap();
            devices.set_allowed(to_b.number, ids(&[&a]));
            if !copy_first {
                to_copy = devices.join(&copy);
            }
            let mut to_copy = to_copy.expect("a place of its own");
            devices.set_allowed(to_copy.number, ids(&[&a, &b]));

            assert_eq!(names(&devices, &to_a), ["Mac 2"]);
            assert_eq!(names(&devices, &to_b), ["Mac 1"]);
            let hello = Bytes::from_static(b"hello");
            devices.forward(to_a.number, route(&b), &hello);
            assert_eq!(to_b.datagrams.try_recv().ok(), Some(hello));
            assert!(to_copy.datagrams.try_recv().is_err());
        }
    }

    #[test]
    fn a_waiting_datagram_does_not_hold_the_buffer_it_arrived_in() {
        let mut devices = Devices::default();
        let (a, b) = (card(1), card(2));
        let to_a = devices.join(&a).unwrap();
        let mut to_b = devices.join(&b).unwrap();
        devices.set_allowed(to_a.number, ids(&[&b]));
        devices.set_allowed(to_b.number, ids(&[&a]));
        // The WebSocket library cuts messages out of one large buffer. Tiny
        // datagrams that wait for a slow device could keep many of those.
        let buffer = Bytes::from(vec![7; 64 * 1024]);
        devices.forward(to_a.number, route(&b), &buffer.slice(..100));
        assert!(buffer.is_unique(), "64 KiB wait instead of 100 bytes");
        assert_eq!(to_b.datagrams.try_recv().unwrap(), [7; 100][..]);
    }

    #[test]
    fn a_device_that_does_not_read_costs_bounded_memory() {
        let mut devices = Devices::default();
        let (a, b) = (card(1), card(2));
        let to_a = devices.join(&a).unwrap();
        let mut to_b = devices.join(&b).unwrap();
        devices.set_allowed(to_a.number, ids(&[&b]));
        devices.set_allowed(to_b.number, ids(&[&a]));
        for _ in 0..QUEUED_DATAGRAMS * 2 {
            devices.forward(to_a.number, route(&b), &Bytes::from_static(b"x"));
        }
        let mut waiting = 0;
        while to_b.datagrams.try_recv().is_ok() {
            waiting += 1;
        }
        assert_eq!(waiting, QUEUED_DATAGRAMS);
    }

    #[test]
    fn the_allowance_limits_the_average_rate_whatever_the_packet_size() {
        for size in [60, 1_400] {
            let start = Instant::now();
            let mut now = start;
            let mut allowance = Allowance::new(start);
            let mut sent = 0.0;
            while now < start + Duration::from_secs(10) {
                now += allowance.spend(now, size);
                sent += size as f64;
            }
            let expected = 10.0 * BYTES_PER_SECOND + BURST_BYTES;
            assert!((sent - expected).abs() < expected / 100.0, "{size}: {sent}");
        }
    }
}
