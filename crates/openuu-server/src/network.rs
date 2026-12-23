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
const PING_INTERVAL: Duration = Duration::from_secs(20);
/// A device that has not even answered two pings is gone.
const SILENT: Duration = Duration::from_secs(50);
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

/// Connected devices by the key that relay frames use to address them.
#[derive(Default)]
struct Devices {
    connected: BTreeMap<[u8; 16], Device>,
    next_connection: u64,
}

struct Device {
    connection: u64,
    card: DeviceCard,
    ids: Vec<String>,
    /// Peer IDs this device allows.
    allows: HashSet<String>,
    /// The only sender. Removing the device ends its connection.
    datagrams: mpsc::Sender<Bytes>,
    peers_changed: Arc<Notify>,
}

/// What one connection holds while its device is connected.
struct Connection {
    route: [u8; 16],
    number: u64,
    datagrams: mpsc::Receiver<Bytes>,
    peers_changed: Arc<Notify>,
}

impl Device {
    fn allows(&self, other: &Self) -> bool {
        other.ids.iter().any(|id| self.allows.contains(id))
    }
}

impl Devices {
    /// The latest connection of a device wins. After a change of network the
    /// earlier one can take minutes to fail.
    fn join(&mut self, card: &VerifiedCard) -> Option<Connection> {
        let route = RouteKey::from_mesh_pubkey(&card.transport_key()).0;
        self.remove(route);
        if self.connected.len() >= MAX_DEVICES {
            return None;
        }
        let (sender, datagrams) = mpsc::channel(QUEUED_DATAGRAMS);
        let peers_changed = Arc::new(Notify::new());
        self.next_connection += 1;
        self.connected.insert(
            route,
            Device {
                connection: self.next_connection,
                card: card.card().clone(),
                ids: card.peer_ids().collect(),
                allows: HashSet::new(),
                datagrams: sender,
                peers_changed: Arc::clone(&peers_changed),
            },
        );
        Some(Connection {
            route,
            number: self.next_connection,
            datagrams,
            peers_changed,
        })
    }

    fn device(&self, route: [u8; 16], connection: u64) -> Option<&Device> {
        self.connected
            .get(&route)
            .filter(|device| device.connection == connection)
    }

    fn leave(&mut self, route: [u8; 16], connection: u64) {
        if self.device(route, connection).is_some() {
            self.remove(route);
        }
    }

    fn remove(&mut self, route: [u8; 16]) {
        self.notify_allowed(route);
        self.connected.remove(&route);
    }

    fn set_allowed(&mut self, route: [u8; 16], connection: u64, allows: HashSet<String>) {
        if self.device(route, connection).is_none() {
            return;
        }
        self.notify_allowed(route);
        if let Some(device) = self.connected.get_mut(&route) {
            device.allows = allows;
            device.peers_changed.notify_one();
        }
        self.notify_allowed(route);
    }

    /// Tell the devices that may see a change of this one to look again.
    fn notify_allowed(&self, route: [u8; 16]) {
        if let Some(device) = self.connected.get(&route) {
            for peer in self.connected.values() {
                if device.allows(peer) && peer.allows(device) {
                    peer.peers_changed.notify_one();
                }
            }
        }
    }

    /// Connected devices where both sides allow each other.
    fn peers(&self, route: [u8; 16], connection: u64) -> Option<Vec<DeviceCard>> {
        let device = self.device(route, connection)?;
        Some(
            self.connected
                .iter()
                .filter(|(other, peer)| {
                    **other != route && device.allows(peer) && peer.allows(device)
                })
                .map(|(_, peer)| peer.card.clone())
                .collect(),
        )
    }

    fn forward(&self, route: [u8; 16], connection: u64, target: [u8; 16], datagram: Bytes) {
        if let Some(device) = self.device(route, connection)
            && let Some(peer) = self.connected.get(&target)
            && target != route
            && device.allows(peer)
            && peer.allows(device)
        {
            let _ = peer.datagrams.try_send(datagram);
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
    let (route, number) = (connection.route, connection.number);
    let (mut sink, mut stream) = socket.split();
    // Reading goes on while a slow device holds up writing, and the other way
    // round. Otherwise two full buffers would block each other for good.
    tokio::select! {
        () = receive(service, route, number, &mut stream) => {}
        _ = deliver(service, &mut connection, &mut sink) => {}
    }
    service.devices().leave(route, number);
    Some(())
}

/// Runs until the device stops accepting data or connects anew.
async fn deliver(
    service: &NetworkService,
    connection: &mut Connection,
    sink: &mut (impl Sink<Message> + Unpin),
) -> Option<()> {
    // The first list goes out even if it is empty. It tells the device that it
    // has been let in.
    let mut known = None;
    let mut ping = interval(PING_INTERVAL);
    loop {
        let message = tokio::select! {
            datagram = connection.datagrams.recv() => Message::Binary(datagram?),
            () = connection.peers_changed.notified() => {
                let peers = service
                    .devices()
                    .peers(connection.route, connection.number)?;
                if known.as_ref() == Some(&peers) {
                    continue;
                }
                known = Some(peers.clone());
                text(&NetworkServerMessage::Peers { cards: peers })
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
    route: [u8; 16],
    number: u64,
    stream: &mut (impl Stream<Item = Result<Message, axum::Error>> + Unpin),
) {
    let mut allowance = Allowance::new(Instant::now());
    while let Ok(Some(Ok(message))) = timeout(SILENT, stream.next()).await {
        let cost = match &message {
            Message::Binary(bytes) => bytes.len(),
            _ => ROSTER_COST,
        };
        let pause = allowance.spend(Instant::now(), cost);
        // Even an empty sleep takes a millisecond, too long for each datagram.
        if !pause.is_zero() {
            sleep(pause).await;
        }
        match message {
            Message::Binary(bytes) => {
                if let Some((RouteKey(target), datagram)) = frame::decode(&bytes)
                    && datagram.len() <= MAX_DATAGRAM
                {
                    let datagram = bytes.slice(frame::FRAME_HEADER_LEN..);
                    service.devices().forward(route, number, target, datagram);
                }
            }
            Message::Text(message) => match serde_json::from_str(&message) {
                Ok(NetworkClientMessage::Roster { peers }) if peers.len() <= MAX_ROSTER => {
                    let allowed = peers.into_iter().collect();
                    service.devices().set_allowed(route, number, allowed);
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

    fn names(devices: &Devices, of: &Connection) -> Vec<String> {
        let mut names: Vec<_> = devices
            .peers(of.route, of.number)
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

        devices.set_allowed(to_a.route, to_a.number, ids(&[&b]));
        // C wants everybody and knows every key the service knows.
        devices.set_allowed(to_c.route, to_c.number, ids(&[&a, &b, &c]));
        assert!(told(&to_a) && told(&to_c) && !told(&to_b));
        for connection in [&to_a, &to_b, &to_c] {
            assert!(names(&devices, connection).is_empty());
        }
        devices.forward(to_a.route, to_a.number, to_b.route, hello.clone());
        devices.forward(to_c.route, to_c.number, to_a.route, hello.clone());
        assert!(to_b.datagrams.try_recv().is_err());
        assert!(to_a.datagrams.try_recv().is_err());

        devices.set_allowed(to_b.route, to_b.number, ids(&[&a]));
        assert!(told(&to_a) && told(&to_b) && !told(&to_c));
        assert_eq!(names(&devices, &to_a), ["Mac 2"]);
        assert_eq!(names(&devices, &to_b), ["Mac 1"]);
        assert!(names(&devices, &to_c).is_empty());
        devices.forward(to_a.route, to_a.number, to_b.route, hello.clone());
        assert_eq!(to_b.datagrams.try_recv().unwrap(), hello);

        // Either side can end it alone.
        devices.set_allowed(to_a.route, to_a.number, HashSet::new());
        assert!(told(&to_b));
        assert!(names(&devices, &to_b).is_empty());
        devices.forward(to_b.route, to_b.number, to_a.route, hello);
        assert!(to_a.datagrams.try_recv().is_err());
    }

    #[test]
    fn a_new_connection_replaces_the_old_one_of_the_same_device() {
        let mut devices = Devices::default();
        let (a, b) = (card(1), card(2));
        let to_a = devices.join(&a).unwrap();
        let mut old = devices.join(&b).unwrap();
        devices.set_allowed(to_a.route, to_a.number, ids(&[&b]));
        devices.set_allowed(old.route, old.number, ids(&[&a]));
        while told(&to_a) {}

        let new = devices.join(&b).unwrap();
        assert!(told(&to_a));
        assert!(names(&devices, &to_a).is_empty());
        assert!(matches!(
            old.datagrams.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
        // Nothing the old connection still does affects the new one.
        devices.set_allowed(old.route, old.number, ids(&[&a]));
        devices.leave(old.route, old.number);
        assert!(devices.peers(old.route, old.number).is_none());
        assert!(names(&devices, &new).is_empty());

        devices.set_allowed(new.route, new.number, ids(&[&a]));
        assert_eq!(names(&devices, &to_a), ["Mac 2"]);
        while told(&to_a) {}
        devices.leave(new.route, new.number);
        assert!(told(&to_a));
        assert!(names(&devices, &to_a).is_empty());
    }

    #[test]
    fn a_device_that_does_not_read_costs_bounded_memory() {
        let mut devices = Devices::default();
        let (a, b) = (card(1), card(2));
        let to_a = devices.join(&a).unwrap();
        let mut to_b = devices.join(&b).unwrap();
        devices.set_allowed(to_a.route, to_a.number, ids(&[&b]));
        devices.set_allowed(to_b.route, to_b.number, ids(&[&a]));
        for _ in 0..QUEUED_DATAGRAMS * 2 {
            devices.forward(
                to_a.route,
                to_a.number,
                to_b.route,
                Bytes::from_static(b"x"),
            );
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
