//! This device on the network of trusted devices.
//!
//! Paired devices that let each other in can open each other's TCP services.
//! This module decides who is let in, keeps the encrypted tunnels in line with
//! that decision and offers programs on this device a way in. The design is in
//! `docs/superpowers/specs/2026-12-24-trusted-network-design.md`.

mod access;
mod engine;
mod relay;
mod udp;

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context as _;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use openuu_core::auth::{HostIdentity, MasterIdentity, PinnedHost};
use openuu_core::ledger::{
    LedgerError, LedgerStore, NetworkAccess, NetworkDeviceRecord, NetworkForwardRecord,
};
use openuu_core::migration::CONTROLLER_SEED_FILE;
use openuu_core::network::{
    DeviceCard, FORWARD_PORTS, MAX_ROSTER, NETWORK_DOMAIN, SSH_PORT, VerifiedCard, peer_id,
    proof_transcript, transport_public, transport_secret,
};
use openuu_core::protocol::DevicePlatform;
use openuu_core::service::ServiceSettings;
use openuu_mesh::model::in_virtual_net;
use openuu_mesh::{ActivePath, MeshIp};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{Notify, watch};

use crate::runtime::load_or_create_controller_identity;
use access::{Listener, ProxyHost, Reply};
use engine::Engine;
use relay::Target;
use udp::Sockets;

pub use udp::system_addresses;

/// Where programs on this device find the proxy.
pub const PROXY_PORT: u16 = 41_080;

/// What a forward to a device asks of it.
#[derive(Clone, Copy)]
enum Needs {
    Permission,
    /// For SSH, which the other side decides whether to open.
    Pairing,
}

/// How long a change made by another process can go unnoticed.
const REFRESH: Duration = Duration::from_secs(5);
/// Home routers have been seen to forget a quiet UDP mapping after 25 s.
const OUTSIDE_REFRESH: Duration = Duration::from_secs(20);
/// The two clocks drift apart by this much only while the device sleeps.
const SLEPT: Duration = Duration::from_secs(10);

pub struct NetworkConfig {
    pub data_dir: PathBuf,
    /// What other devices call this one.
    pub name: String,
    pub proxy_port: u16,
    /// Addresses of this device, normally [`system_addresses`].
    pub addresses: fn() -> Vec<IpAddr>,
}

/// Why a command was refused. The text is the code the interface receives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum NetworkError {
    #[error("not_configured")]
    NotConfigured,
    #[error("unknown_device")]
    UnknownDevice,
    #[error("unsupported_device")]
    UnsupportedDevice,
    #[error("not_allowed")]
    NotAllowed,
    #[error("invalid_port")]
    InvalidPort,
    #[error("port_in_use")]
    PortInUse,
    #[error("port_unavailable")]
    PortUnavailable,
    #[error("storage")]
    Storage,
}

impl From<LedgerError> for NetworkError {
    fn from(_: LedgerError) -> Self {
        Self::Storage
    }
}

impl From<&io::Error> for NetworkError {
    fn from(error: &io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::AddrInUse => Self::PortInUse,
            _ => Self::PortUnavailable,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayStatus {
    /// Nobody is allowed, so there is nothing to connect for.
    #[default]
    Off,
    Connecting,
    Connected,
    /// The service has no network endpoint, or a proxy in front of it does not
    /// pass WebSockets.
    Unsupported,
    Unauthorized,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerState {
    /// This device does not let the other one in.
    NotAllowed,
    /// The other device is not there, or does not let this one in.
    Waiting,
    Connecting,
    Online,
    /// Its address or key is already in use by another device.
    Conflict,
    /// Phones and tablets cannot take part yet.
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardStatus {
    pub local_port: u16,
    pub remote_port: u16,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerStatus {
    pub peer_id: String,
    pub name: String,
    pub platform: DevicePlatform,
    /// Set if this device may control the other one.
    pub host_id: Option<String>,
    /// Set if the other device may control this one.
    pub device_id: Option<String>,
    pub fingerprint: Option<String>,
    pub allowed: bool,
    pub ports: Option<Vec<u16>>,
    pub state: PeerState,
    pub path: Option<ActivePath>,
    pub rtt_ms: Option<u64>,
    pub hostname: Option<String>,
    pub address: Option<Ipv4Addr>,
    pub forwards: Vec<ForwardStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkStatus {
    pub relay: RelayStatus,
    pub sharing: bool,
    pub auto_allow: bool,
    /// Whether paired Macs may reach this one's SSH server.
    #[serde(default)]
    pub ssh: bool,
    pub address: Ipv4Addr,
    pub proxy: Option<SocketAddr>,
    pub proxy_error: Option<String>,
    pub peers: Vec<PeerStatus>,
}

/// Keeps this device on the network until it is dropped.
pub struct NetworkService {
    shared: Arc<Shared>,
    _tasks: Vec<Task>,
}

impl NetworkService {
    pub fn start(
        config: NetworkConfig,
        host: &HostIdentity,
        controller: MasterIdentity,
        ledger: Arc<Mutex<LedgerStore>>,
    ) -> anyhow::Result<Self> {
        let local = LocalDevice::new(host, controller, &config.name)?;
        let address = MeshIp::new(local.card.address()).context("own address")?;
        let (engine, requests) = Engine::new(transport_secret(&host.seed_bytes()), address);
        let (targets, wanted) = watch::channel(None);
        let shared = Arc::new(Shared {
            config,
            local: Mutex::new(Arc::new(local)),
            ledger,
            engine,
            targets,
            reconnect: Notify::new(),
            state: Mutex::default(),
        });
        shared.refresh();
        let engine = Arc::clone(&shared.engine);
        let tasks = vec![
            Task::spawn(async move { engine.run_timer().await }),
            Task::spawn(relay::run(Arc::clone(&shared), wanted)),
            Task::spawn(access::serve_requests(Arc::clone(&shared), requests)),
            Task::spawn(keep_current(Arc::clone(&shared))),
        ];
        Ok(Self {
            shared,
            _tasks: tasks,
        })
    }

    /// Take over changed settings and pairings now. When this returns, nothing
    /// that they no longer permit is possible.
    pub fn refresh(&self) {
        self.shared.refresh();
    }

    pub fn status(&self) -> NetworkStatus {
        self.shared.status()
    }

    /// Let a device reach this one, on `ports` or on all of them. An empty list
    /// opens nothing here but still lets this device reach the other one.
    pub fn allow(&self, peer_id: &str, ports: Option<Vec<u16>>) -> Result<(), NetworkError> {
        if ports.as_ref().is_some_and(|ports| ports.contains(&0)) {
            return Err(NetworkError::InvalidPort);
        }
        self.shared
            .decide(peer_id, NetworkAccess::Allowed, ports.as_deref())
    }

    /// Keep a device out, whatever the switch says. Its connections have ended
    /// when this returns.
    pub fn revoke(&self, peer_id: &str) -> Result<(), NetworkError> {
        self.shared.decide(peer_id, NetworkAccess::Revoked, None)
    }

    /// The switch that lets all paired devices in, including future ones.
    pub fn set_auto(&self, enabled: bool) -> Result<(), NetworkError> {
        let mut state = self.shared.current();
        let scope = state.scope()?;
        self.shared
            .ledger()
            .set_network_allows_all(&scope, enabled)?;
        self.shared.reload(&mut state);
        Ok(())
    }

    /// Reserve a loopback port that always leads to `remote_port` of a device.
    pub fn add_forward(
        &self,
        peer_id: &str,
        remote_port: u16,
        local_port: Option<u16>,
    ) -> Result<u16, NetworkError> {
        self.shared
            .add_forward(peer_id, remote_port, local_port, Needs::Permission)
    }

    /// Whether every paired Mac may reach this one's SSH server, and nothing else of it.
    pub fn set_ssh(&self, enabled: bool) -> Result<(), NetworkError> {
        let mut state = self.shared.current();
        let scope = state.scope()?;
        self.shared
            .ledger()
            .set_network_allows_ssh(&scope, enabled)?;
        self.shared.reload(&mut state);
        Ok(())
    }

    /// Let this Mac reach the SSH server of a paired Mac that was removed here. The other one
    /// gets no way in here by it.
    pub fn approve_ssh(&self, peer_id: &str) -> Result<(), NetworkError> {
        let mut state = self.shared.current();
        let scope = state.scope()?;
        let device = state.device(peer_id)?;
        if !device.supported || device.host_key.is_none() {
            return Err(NetworkError::UnsupportedDevice);
        }
        self.shared
            .ledger()
            .approve_network_ssh_out(&scope, peer_id)?;
        self.shared.reload(&mut state);
        Ok(())
    }

    /// Reserve a loopback port that leads to the SSH server of a paired device.
    /// This asks for nothing to be opened here, so it needs no permission for the device.
    pub fn add_ssh_forward(&self, peer_id: &str) -> Result<u16, NetworkError> {
        self.shared
            .add_forward(peer_id, SSH_PORT, None, Needs::Pairing)
    }

    pub fn remove_forward(&self, local_port: u16) -> Result<bool, NetworkError> {
        let mut state = self.shared.current();
        let scope = state.scope()?;
        let removed = self
            .shared
            .ledger()
            .remove_network_forward(&scope, local_port)?;
        self.shared.reload(&mut state);
        Ok(removed)
    }
}

impl Drop for NetworkService {
    fn drop(&mut self) {
        self.shared.stop();
    }
}

/// Ends with its owner.
struct Task(tokio::task::AbortHandle);

impl Task {
    fn spawn(future: impl Future<Output = ()> + Send + 'static) -> Self {
        Self(tokio::spawn(future).abort_handle())
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct LocalDevice {
    host: HostIdentity,
    controller: MasterIdentity,
    card: VerifiedCard,
}

impl LocalDevice {
    /// Pairing taught some devices the host key and others the controller key,
    /// so the card carries both. The host key comes first because it decides
    /// the address.
    fn new(host: &HostIdentity, controller: MasterIdentity, name: &str) -> anyhow::Result<Self> {
        let host = HostIdentity::from_seed(host.seed_bytes());
        let platform = if cfg!(windows) {
            DevicePlatform::Windows
        } else {
            DevicePlatform::MacOs
        };
        let card = DeviceCard::issue(
            name,
            platform,
            transport_public(&transport_secret(&host.seed_bytes())),
            &[
                (host.public_key_bytes().to_vec(), &|m| host.sign_raw(m)),
                (controller.public_key_bytes().to_vec(), &|m| {
                    controller.sign(m)
                }),
            ],
        )
        .verify()?;
        Ok(Self {
            host,
            controller,
            card,
        })
    }

    fn prove(&self, service_key: &str, nonce: &[u8; 32]) -> Vec<String> {
        let message = proof_transcript(service_key, nonce, &self.card.transport_key());
        vec![
            STANDARD.encode(self.host.sign_raw(&message)),
            STANDARD.encode(self.controller.sign(&message)),
        ]
    }
}

/// Locks are taken in this order: state, then any one of the others.
struct Shared {
    config: NetworkConfig,
    local: Mutex<Arc<LocalDevice>>,
    ledger: Arc<Mutex<LedgerStore>>,
    engine: Arc<Engine>,
    targets: watch::Sender<Option<Target>>,
    /// The current connection to the service is no longer worth keeping.
    reconnect: Notify,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    stopped: bool,
    service: Option<Service>,
    devices: Vec<Device>,
    /// Devices that have shown their card, by peer ID.
    peers: BTreeMap<String, Peer>,
    proxy: Option<io::Result<Listener>>,
    forwards: BTreeMap<u16, Forward>,
    relay: RelayStatus,
    /// The address of this device that the relay connection uses.
    relay_address: Option<IpAddr>,
    sockets: Sockets,
    stun_servers: Vec<SocketAddr>,
    asked_outside: Option<Instant>,
    /// When the controller key was last written, as far as the card knows.
    controller_written: Option<SystemTime>,
}

struct Service {
    settings: ServiceSettings,
    scope: String,
    auto_allow: bool,
    /// Every paired Mac may reach the SSH server here.
    ssh: bool,
}

/// What the settings file and the ledger say.
struct Records {
    service: Service,
    devices: Vec<Device>,
    forwards: Vec<NetworkForwardRecord>,
}

/// A paired device.
struct Device {
    record: NetworkDeviceRecord,
    name: String,
    platform: DevicePlatform,
    host_id: Option<String>,
    host_key: Option<Vec<u8>>,
    controller_key: Option<Vec<u8>>,
    device_id: Option<String>,
    supported: bool,
    /// What the owner decided: it may reach the ports of its record here.
    permitted: bool,
    /// There is a tunnel to it: it is permitted, or one side reaches the other over SSH.
    allowed: bool,
}

impl Device {
    fn shows(&self, card: &VerifiedCard) -> bool {
        card.keys().iter().any(|key| self.record.keys.contains(key))
    }

    /// The keys to tell the service about, keys of a current pairing first.
    /// Those are on the card the device shows now; keys from before an account
    /// change only take a place.
    fn roster_keys(&self) -> Vec<&[u8]> {
        let mut keys: Vec<&[u8]> = Vec::new();
        for key in self.host_key.iter().chain(self.controller_key.iter()) {
            if !keys.contains(&key.as_slice()) {
                keys.push(key.as_slice());
            }
        }
        for key in &self.record.keys {
            if !keys.contains(&key.as_slice()) {
                keys.push(key.as_slice());
            }
        }
        keys
    }
}

struct Peer {
    card: VerifiedCard,
    /// The service can reach it now.
    relayed: bool,
    /// It has a tunnel. Otherwise its address or key belongs to another one.
    open: bool,
}

struct Forward {
    record: NetworkForwardRecord,
    /// `None` while the device is not allowed. The port then stays closed.
    listener: Option<io::Result<Listener>>,
}

impl State {
    fn scope(&self) -> Result<String, NetworkError> {
        self.service
            .as_ref()
            .map(|service| service.scope.clone())
            .ok_or(NetworkError::NotConfigured)
    }

    fn device(&self, peer_id: &str) -> Result<&Device, NetworkError> {
        self.devices
            .iter()
            .find(|device| device.record.peer_id == peer_id)
            .ok_or(NetworkError::UnknownDevice)
    }

    fn allowed_devices(&self) -> impl Iterator<Item = &Device> {
        self.devices.iter().filter(|device| device.allowed)
    }

    /// The tunnel of a device, if there is one.
    fn transport_key(&self, peer_id: &str) -> Option<[u8; 32]> {
        self.peers
            .get(peer_id)
            .filter(|peer| peer.open)
            .map(|peer| peer.card.transport_key())
    }

    /// Whether the device behind a tunnel may open a port here.
    fn admits(&self, key: &[u8; 32], port: u16) -> bool {
        let Some(service) = &self.service else {
            return false;
        };
        service.settings.sharing
            // One device must not become a way to a third one that never let
            // the caller in.
            && !self.is_entrance(port)
            && self.allowed_devices().any(|device| {
                let ports = device.record.ports.as_ref();
                let removed = device.record.access == NetworkAccess::Revoked;
                (device.permitted && ports.is_none_or(|ports| ports.contains(&port))
                    || service.ssh && !removed && port == SSH_PORT)
                    && self.transport_key(&device.record.peer_id) == Some(*key)
            })
    }

    /// Whether a port leads to other devices. Another user of this Mac may run
    /// the daemon too, so the usual ports count even if they are not open here.
    fn is_entrance(&self, port: u16) -> bool {
        if port == PROXY_PORT || FORWARD_PORTS.contains(&port) {
            return true;
        }
        let forwards = self.forwards.values().map(|forward| &forward.listener);
        std::iter::once(&self.proxy)
            .chain(forwards)
            .flatten()
            .flatten()
            .any(|listener| listener.address.port() == port)
    }

    fn target(&self) -> Option<Target> {
        let service = self.service.as_ref()?;
        // A turn at a time, so that a device with many old keys cannot crowd
        // other devices off the list. Every device gets its pairing key first.
        let candidates: Vec<Vec<&[u8]>> = self.allowed_devices().map(Device::roster_keys).collect();
        let rounds = candidates.iter().map(Vec::len).max().unwrap_or(0);
        let mut seen = std::collections::HashSet::new();
        let mut roster: Vec<String> = Vec::new();
        'turns: for round in 0..rounds {
            for keys in &candidates {
                if let Some(key) = keys.get(round) {
                    let id = peer_id(key);
                    if seen.insert(id.clone()) {
                        roster.push(id);
                        if roster.len() == MAX_ROSTER {
                            break 'turns;
                        }
                    }
                }
            }
        }
        (!roster.is_empty()).then(|| Target {
            signal_url: service.settings.signal_url.clone(),
            service_key: service.settings.service_key.clone(),
            roster,
        })
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn ledger(&self) -> MutexGuard<'_, LedgerStore> {
        self.ledger.lock().unwrap()
    }

    fn local(&self) -> Arc<LocalDevice> {
        Arc::clone(&self.local.lock().unwrap())
    }

    /// The state after taking over all changes.
    fn current(self: &Arc<Self>) -> MutexGuard<'_, State> {
        let mut state = self.state();
        self.reload(&mut state);
        state
    }

    fn refresh(self: &Arc<Self>) {
        drop(self.current());
    }

    fn stop(&self) {
        let mut state = self.state();
        for id in state.peers.keys().cloned().collect::<Vec<_>>() {
            self.disconnect(&mut state, &id);
        }
        *state = State {
            stopped: true,
            ..State::default()
        };
    }

    /// Bring everything in line with the settings, pairings and decisions.
    /// Whatever cannot be read counts as not permitted.
    fn reload(self: &Arc<Self>, state: &mut State) {
        if state.stopped {
            return;
        }
        self.follow_controller_key(state);
        let mut forwards = Vec::new();
        state.service = None;
        state.devices.clear();
        if let Ok(Some(records)) = self.read() {
            state.service = Some(records.service);
            state.devices = records.devices;
            forwards = records.forwards;
        }
        let gone: Vec<String> = state
            .peers
            .keys()
            .filter(|id| !state.allowed_devices().any(|d| d.record.peer_id == **id))
            .cloned()
            .collect();
        for id in gone {
            self.disconnect(state, &id);
        }
        self.connect(state);
        self.update_entrances(state, forwards);
        self.engine
            .drive(|network, _| network.restrict_inbound(|key, port| state.admits(key, port)));
        let target = state.target();
        self.update_sockets(state, target.is_some());
        self.targets.send_if_modified(|current| {
            let changed = *current != target;
            *current = target;
            changed
        });
    }

    /// Signing out of an account deletes the controller key, and the app makes
    /// a new one for its next pairing. The device it pairs with knows this one
    /// only by that key, so the card has to show it.
    fn follow_controller_key(&self, state: &mut State) {
        let file = self.config.data_dir.join(CONTROLLER_SEED_FILE);
        let written = file.metadata().and_then(|file| file.modified()).ok();
        if written == state.controller_written {
            return;
        }
        state.controller_written = written;
        let local = self.local();
        if written.is_some()
            && let Ok(controller) = load_or_create_controller_identity(&self.config.data_dir)
            && controller.public_key_bytes() != local.controller.public_key_bytes()
            && let Ok(changed) = LocalDevice::new(&local.host, controller, &self.config.name)
        {
            *self.local.lock().unwrap() = Arc::new(changed);
            self.reconnect.notify_one();
        }
    }

    fn read(&self) -> Result<Option<Records>, NetworkError> {
        let settings = ServiceSettings::load(&self.config.data_dir);
        let Some(settings) = settings.map_err(|_| NetworkError::Storage)? else {
            return Ok(None);
        };
        let local = self.local();
        let own = local.card.keys();
        let hosts: Vec<_> = settings
            .hosts
            .iter()
            .filter_map(|host| Some((STANDARD.decode(&host.host_pubkey_b64).ok()?, host)))
            .filter(|(key, _)| !own.contains(key))
            .collect();
        let host_keys: Vec<Vec<u8>> = hosts.iter().map(|(key, _)| key.clone()).collect();
        let scope = settings.trust_prefix();

        let mut ledger = self.ledger();
        // The account mode has its own devices and its own rules.
        if ledger.get_host_account_binding()?.is_some() {
            return Ok(None);
        }
        let records = ledger.sync_network_devices(&scope, &host_keys)?;
        let controllers = ledger.list_trusted_devices()?;
        let auto_allow = ledger.network_allows_all(&scope)?;
        // The switch opens nothing while sharing is off.
        let ssh = ledger.network_allows_ssh(&scope)?;
        let ssh_in = ssh && settings.sharing;
        let forwards = ledger.list_network_forwards(&scope)?;
        drop(ledger);

        let mut devices = Vec::new();
        for record in records {
            let host = hosts.iter().find(|(key, _)| record.keys.contains(key));
            let controller = controllers.iter().find_map(|device| {
                let id = device.device_id.strip_prefix(&scope)?;
                (!device.revoked && record.keys.contains(&device.pubkey_pem))
                    .then_some((id, device))
            });
            let controller_key = controller.map(|(_, device)| device.pubkey_pem.clone());
            let (name, platform) = match (host, controller) {
                (Some((_, host)), None) => (&host.host_name, DevicePlatform::MacOs),
                (Some((_, host)), Some((_, device))) => (&host.host_name, device.platform),
                (None, Some((_, device))) => (&device.name, device.platform),
                // A revoked pairing. Its entry only keeps the decision.
                (None, None) => continue,
            };
            if record.keys.iter().any(|key| own.contains(key)) {
                continue;
            }
            let supported = matches!(platform, DevicePlatform::MacOs | DevicePlatform::Windows);
            let permitted = match record.access {
                NetworkAccess::Allowed => true,
                NetworkAccess::Automatic => auto_allow,
                NetworkAccess::Revoked => false,
            };
            let reaching = forwards.iter().any(|to| {
                to.peer_id == record.peer_id
                    && to.remote_port == SSH_PORT
                    && FORWARD_PORTS.contains(&to.local_port)
            });
            let revoked = record.access == NetworkAccess::Revoked;
            devices.push(Device {
                name: name.clone(),
                platform,
                host_id: host.map(|(_, host)| host.host_id.clone()),
                host_key: host.map(|(key, _)| key.clone()),
                controller_key,
                device_id: controller.map(|(id, _)| id.to_owned()),
                supported,
                permitted: supported && permitted,
                allowed: supported
                    && (!revoked && (permitted || ssh_in || reaching)
                        || record.ssh_out && reaching),
                record,
            });
        }
        Ok(Some(Records {
            service: Service {
                settings,
                scope,
                auto_allow,
                ssh,
            },
            devices,
            forwards,
        }))
    }

    /// Give every device that has shown its card a tunnel.
    fn connect(&self, state: &mut State) {
        self.engine.drive(|network, now| {
            for peer in state.peers.values_mut() {
                let key = peer.card.transport_key();
                if !peer.open
                    && let Some(address) = MeshIp::new(peer.card.address())
                {
                    peer.open = network.add_peer(now, key, address).is_ok();
                }
                if peer.open {
                    network.set_relayed(now, &key, peer.relayed);
                }
            }
        });
    }

    /// End everything with a device. Its connections are dead on return.
    fn disconnect(&self, state: &mut State, peer_id: &str) {
        if let Some(peer) = state.peers.remove(peer_id)
            && peer.open
        {
            let key = peer.card.transport_key();
            self.engine
                .drive(|network, now| network.remove_peer(now, &key));
        }
    }

    fn update_entrances(self: &Arc<Self>, state: &mut State, wanted: Vec<NetworkForwardRecord>) {
        if !state.devices.iter().any(|device| device.permitted) {
            state.proxy = None;
        } else if !matches!(state.proxy, Some(Ok(_))) {
            let shared = Arc::clone(self);
            state.proxy = Some(Listener::open(self.config.proxy_port, move |stream| {
                access::serve_proxy(Arc::clone(&shared), stream)
            }));
        }
        let mut open = std::mem::take(&mut state.forwards);
        // A listener looks up where its port leads, so it stays while the port has a record: one
        // opened again in the same pass would find the port still held.
        open.retain(|port, _| wanted.iter().any(|record| record.local_port == *port));
        for record in wanted {
            // A record from before ports were restricted, or written into the
            // database by hand, must not become an entrance nobody protects.
            if !FORWARD_PORTS.contains(&record.local_port) {
                continue;
            }
            // A device that is only there for SSH is reached on that port alone.
            let allowed = state.allowed_devices().any(|device| {
                device.record.peer_id == record.peer_id
                    && (device.permitted || record.remote_port == SSH_PORT)
            });
            let listener = open
                .remove(&record.local_port)
                .and_then(|forward| forward.listener)
                // The port may have become free since the last attempt.
                .filter(io::Result::is_ok)
                .filter(|_| allowed)
                .or_else(|| allowed.then(|| self.open_forward(record.local_port)));
            state
                .forwards
                .insert(record.local_port, Forward { record, listener });
        }
    }

    fn open_forward(self: &Arc<Self>, local_port: u16) -> io::Result<Listener> {
        let shared = Arc::clone(self);
        Listener::open(local_port, move |stream| {
            access::serve_forward(Arc::clone(&shared), stream)
        })
    }

    fn update_sockets(self: &Arc<Self>, state: &mut State, active: bool) {
        let addresses = if active {
            (self.config.addresses)()
        } else {
            Vec::new()
        };
        if state.sockets.update(self, &addresses) {
            state.asked_outside = None;
            // The connection to the service would take minutes to notice that
            // its network is gone. Without a connection, a new address is the
            // moment to try again.
            let gone = |address: IpAddr| !address.is_loopback() && !addresses.contains(&address);
            if active && state.relay_address.is_none_or(gone) {
                state.relay_address = None;
                self.reconnect.notify_one();
            }
        }
        self.ask_outside(state);
    }

    /// Peers need to know how the router presents this device, but only as long
    /// as one of them has no direct path.
    fn ask_outside(&self, state: &mut State) {
        let recently = |at: Instant| at.elapsed() < OUTSIDE_REFRESH;
        if state.stun_servers.is_empty() || state.asked_outside.is_some_and(recently) {
            return;
        }
        let searching = self.engine.drive(|network, _| {
            state.peers.values().any(|peer| {
                let reachable = network.reachability(&peer.card.transport_key());
                peer.open
                    && peer.relayed
                    && reachable.is_none_or(|by| by.path != ActivePath::Direct)
            })
        });
        if searching {
            state.asked_outside = Some(Instant::now());
            state.sockets.ask(&state.stun_servers);
        }
    }

    fn outside_address(&self, local: SocketAddr, datagram: &[u8]) {
        self.state().sockets.answered(&self.engine, local, datagram);
    }

    fn set_stun_servers(&self, servers: Vec<SocketAddr>) {
        let mut state = self.state();
        if state.stun_servers != servers {
            state.stun_servers = servers;
            state.asked_outside = None;
            self.ask_outside(&mut state);
        }
    }

    /// The device has slept, so routers and the service have forgotten it.
    fn woke_up(&self) {
        self.engine
            .drive(|network, now| network.network_changed(now));
        self.state().asked_outside = None;
        self.reconnect.notify_one();
    }

    /// A refusal stays visible while the next attempt is running.
    fn relay_starts(&self) {
        let mut state = self.state();
        if state.relay == RelayStatus::Off {
            state.relay = RelayStatus::Connecting;
        }
    }

    fn set_relay_address(&self, address: Option<IpAddr>) {
        self.state().relay_address = address;
    }

    fn relay_ended(&self, status: RelayStatus) {
        let mut state = self.state();
        state.relay = status;
        state.relay_address = None;
        for peer in state.peers.values_mut() {
            peer.relayed = false;
        }
        self.connect(&mut state);
    }

    /// The service lists devices that are there and let this one in. It is not
    /// trusted: only a card signed by a key from an own pairing counts.
    fn introduce(self: &Arc<Self>, cards: &[DeviceCard]) {
        let mut state = self.state();
        if state.stopped {
            return;
        }
        state.relay = RelayStatus::Connected;
        let mut news = false;
        let mut present = Vec::new();
        for card in cards.iter().take(MAX_ROSTER) {
            // Lists mostly repeat what is known. Checking signatures is slow.
            let mut known = state.peers.values().map(|peer| &peer.card);
            let known = known.find(|known| known.card() == card).cloned();
            let Some(card) = known.or_else(|| card.verify().ok()) else {
                continue;
            };
            // Every computer has one key for controlling and one for being
            // controlled. A card that hides one could belong to a device whose
            // pairing by the other key was revoked.
            if card.keys().len() < 2 {
                continue;
            }
            let shown: Vec<&Device> = state.devices.iter().filter(|d| d.shows(&card)).collect();
            let recorded = match shown[..] {
                [] => continue,
                [device] => {
                    let keys = &device.record.keys;
                    device.record.hostname.is_some()
                        && card.keys().iter().all(|key| keys.contains(key))
                }
                _ => false,
            };
            if !recorded {
                news = true;
                let Ok(scope) = state.scope() else { continue };
                let name = &card.card().name;
                // One of the keys may have been revoked. Without a record of
                // that, the device stays out.
                if self
                    .ledger()
                    .record_network_card(&scope, card.keys(), name)
                    .is_err()
                {
                    continue;
                }
            }
            present.push(card);
        }
        if news {
            self.reload(&mut state);
        }
        for peer in state.peers.values_mut() {
            peer.relayed = false;
        }
        for card in present {
            let Some(id) = state
                .allowed_devices()
                .find(|device| device.shows(&card))
                .map(|device| device.record.peer_id.clone())
            else {
                continue;
            };
            let same_tunnel = state.peers.get(&id).is_some_and(|peer| {
                peer.card.transport_key() == card.transport_key()
                    && peer.card.address() == card.address()
            });
            if !same_tunnel {
                self.disconnect(&mut state, &id);
            }
            let open = state.peers.get(&id).is_some_and(|peer| peer.open);
            let peer = Peer {
                card,
                relayed: true,
                open,
            };
            state.peers.insert(id, peer);
        }
        self.connect(&mut state);
        self.ask_outside(&mut state);
    }

    fn decide(
        self: &Arc<Self>,
        peer_id: &str,
        access: NetworkAccess,
        ports: Option<&[u16]>,
    ) -> Result<(), NetworkError> {
        let mut state = self.current();
        let scope = state.scope()?;
        if !state.device(peer_id)?.supported {
            return Err(NetworkError::UnsupportedDevice);
        }
        self.ledger()
            .set_network_access(&scope, peer_id, access, ports)?;
        self.reload(&mut state);
        Ok(())
    }

    fn add_forward(
        self: &Arc<Self>,
        peer_id: &str,
        remote_port: u16,
        local_port: Option<u16>,
        needs: Needs,
    ) -> Result<u16, NetworkError> {
        // Only the reserved range of entrances may be named, because those
        // ports are the ones another daemon on this Mac refuses to open for a
        // device of its own.
        if remote_port == 0 || local_port.is_some_and(|port| !FORWARD_PORTS.contains(&port)) {
            return Err(NetworkError::InvalidPort);
        }
        let mut state = self.current();
        let scope = state.scope()?;
        let device = state.device(peer_id)?;
        if !device.supported {
            return Err(NetworkError::UnsupportedDevice);
        }
        let enough = match needs {
            Needs::Permission => device.permitted,
            Needs::Pairing => {
                device.record.access != NetworkAccess::Revoked || device.record.ssh_out
            }
        };
        if !enough {
            return Err(NetworkError::NotAllowed);
        }
        for Forward { record, listener } in state.forwards.values() {
            if record.peer_id == peer_id
                && record.remote_port == remote_port
                && local_port.is_none_or(|port| port == record.local_port)
            {
                // Another program may hold the port, which would take the connections.
                return match listener {
                    Some(Err(error)) => Err(NetworkError::from(error)),
                    _ => Ok(record.local_port),
                };
            }
        }
        let mut ledger = self.ledger();
        let candidates = match local_port {
            Some(port) => port..=port,
            None => FORWARD_PORTS,
        };
        let mut failure = NetworkError::PortInUse;
        for local_port in candidates {
            if ledger.network_port_taken(local_port)? {
                continue;
            }
            match self.open_forward(local_port) {
                Ok(listener) => {
                    let record = NetworkForwardRecord {
                        local_port,
                        peer_id: peer_id.to_owned(),
                        remote_port,
                    };
                    ledger.add_network_forward(&scope, &record)?;
                    drop(ledger);
                    let forward = Forward {
                        record,
                        listener: Some(Ok(listener)),
                    };
                    state.forwards.insert(local_port, forward);
                    // The device may only now have a reason for a tunnel.
                    self.reload(&mut state);
                    return Ok(local_port);
                }
                Err(error) => failure = NetworkError::from(&error),
            }
        }
        Err(failure)
    }

    /// The tunnel of a device, unless it is known not to be there. Without the
    /// service nobody knows, so then it is worth a try.
    fn way_to(&self, state: &State, peer_id: &str) -> Option<[u8; 32]> {
        let key = state.transport_key(peer_id)?;
        let hopeful = state.relay == RelayStatus::Connecting
            || state.peers.get(peer_id).is_some_and(|peer| peer.relayed)
            || self
                .engine
                .drive(|network, _| network.reachability(&key).is_some());
        hopeful.then_some(key)
    }

    /// Where a fixed port leads right now.
    fn forward_target(&self, local_port: u16) -> Option<([u8; 32], u16)> {
        let state = self.state();
        let record = &state.forwards.get(&local_port)?.record;
        Some((self.way_to(&state, &record.peer_id)?, record.remote_port))
    }

    fn admits(&self, key: &[u8; 32], port: u16) -> bool {
        self.state().admits(key, port)
    }

    /// Find the device a program asks the proxy for.
    fn resolve(&self, host: &ProxyHost) -> Result<[u8; 32], Reply> {
        let state = self.state();
        let id = match host {
            ProxyHost::Name(name) => {
                let name = name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase();
                let label = name
                    .strip_suffix(NETWORK_DOMAIN)
                    .and_then(|name| name.strip_suffix('.'))
                    .ok_or(Reply::NotAllowed)?;
                let mut devices = state.devices.iter().map(|device| &device.record);
                devices
                    .find(|record| record.hostname.as_deref() == Some(label))
                    .map(|record| &record.peer_id)
            }
            ProxyHost::Address(IpAddr::V4(address)) if in_virtual_net(*address) => {
                let mut peers = state.peers.iter();
                peers
                    .find(|(_, peer)| peer.card.address() == *address)
                    .map(|(id, _)| id)
            }
            // This is not a way to the internet.
            ProxyHost::Address(_) => return Err(Reply::NotAllowed),
        };
        // A device that is only there for SSH is not a way in through here.
        let permitted = |id: &&String| {
            let mut devices = state.devices.iter();
            devices.any(|device| device.permitted && device.record.peer_id == **id)
        };
        id.filter(permitted)
            .and_then(|id| self.way_to(&state, id))
            .ok_or(Reply::Unreachable)
    }

    fn status(&self) -> NetworkStatus {
        let state = self.state();
        let reachable: HashMap<&String, _> = self.engine.drive(|network, _| {
            let open = state.peers.iter().filter(|(_, peer)| peer.open);
            open.filter_map(|(id, peer)| {
                Some((id, network.reachability(&peer.card.transport_key())?))
            })
            .collect()
        });
        let peers = state.devices.iter().map(|device| {
            let id = &device.record.peer_id;
            let peer = state.peers.get(id);
            let reached = reachable.get(id);
            let host_key = peer
                .map(|peer| &peer.card.keys()[0])
                .or(device.host_key.as_ref());
            let forwards = state.forwards.values();
            PeerStatus {
                peer_id: id.clone(),
                name: peer
                    .map_or(&device.name, |peer| &peer.card.card().name)
                    .clone(),
                platform: peer.map_or(device.platform, |peer| peer.card.card().platform),
                host_id: device.host_id.clone(),
                device_id: device.device_id.clone(),
                fingerprint: host_key
                    .and_then(|key| key.as_slice().try_into().ok())
                    .map(|key| PinnedHost::from_pubkey(key).fingerprint),
                allowed: device.permitted,
                ports: device.record.ports.clone(),
                state: match peer {
                    _ if !device.supported => PeerState::Unsupported,
                    _ if !device.allowed => PeerState::NotAllowed,
                    Some(peer) if !peer.open => PeerState::Conflict,
                    Some(_) if reached.is_some() => PeerState::Online,
                    Some(peer) if peer.relayed => PeerState::Connecting,
                    _ => PeerState::Waiting,
                },
                path: reached.map(|by| by.path),
                rtt_ms: reached.map(|by| by.rtt.as_millis() as u64),
                hostname: device
                    .record
                    .hostname
                    .as_ref()
                    .map(|label| format!("{label}.{NETWORK_DOMAIN}")),
                address: peer.map(|peer| peer.card.address()),
                forwards: forwards
                    .filter(|forward| forward.record.peer_id == *id)
                    .map(|forward| ForwardStatus {
                        local_port: forward.record.local_port,
                        remote_port: forward.record.remote_port,
                        error: forward.listener.as_ref().and_then(error_code),
                    })
                    .collect(),
            }
        });
        let service = state.service.as_ref();
        let proxy = state.proxy.as_ref();
        NetworkStatus {
            relay: state.relay,
            sharing: service.is_some_and(|service| service.settings.sharing),
            auto_allow: service.is_some_and(|service| service.auto_allow),
            ssh: service.is_some_and(|service| service.ssh),
            address: self.local().card.address(),
            proxy: proxy.and_then(|proxy| Some(proxy.as_ref().ok()?.address)),
            proxy_error: proxy.and_then(error_code),
            peers: peers.collect(),
        }
    }
}

fn error_code(listener: &io::Result<Listener>) -> Option<String> {
    let error = listener.as_ref().err()?;
    Some(NetworkError::from(error).to_string())
}

/// Notice what nobody reports: files other processes write, other networks,
/// and sleep.
async fn keep_current(shared: Arc<Shared>) {
    loop {
        let (wall, awake) = (SystemTime::now(), Instant::now());
        tokio::time::sleep(REFRESH).await;
        let passed = wall.elapsed().unwrap_or_default();
        if passed.saturating_sub(awake.elapsed()) > SLEPT {
            shared.woke_up();
        }
        shared.refresh();
    }
}

#[cfg(test)]
mod tests;
