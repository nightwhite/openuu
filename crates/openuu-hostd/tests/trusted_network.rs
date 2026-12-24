//! Two devices with a real service between them, all on the loopback address.
//!
//! Path selection, idle times and changes of network are tested with a
//! controlled clock in `openuu-mesh`. Here it matters that programs, sockets,
//! the relay and the rules work together.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::future::join_all;
use openuu_core::auth::{HostIdentity, MasterIdentity};
use openuu_core::ledger::{LedgerStore, TrustedDeviceRecord};
use openuu_core::protocol::DevicePlatform;
use openuu_core::service::{PairedHost, ServiceSettings, private_host_id};
use openuu_hostd::network::{
    NetworkConfig, NetworkError, NetworkService, PeerState, PeerStatus, RelayStatus,
};
use openuu_mesh::ActivePath;
use openuu_server::testsupport::TestDatabase;
use openuu_server::{AppState, SignalConfig, build_private_router};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};

const SERVICE_KEY: &str = "0123456789abcdef0123456789abcdef";
const SHORT: Duration = Duration::from_secs(5);

struct Service {
    address: SocketAddr,
    database: TestDatabase,
    /// Connections outlive the listener, but not their runtime.
    runtime: Option<Runtime>,
}

impl Service {
    async fn start() -> Self {
        let mut service = Self {
            address: "127.0.0.1:0".parse().unwrap(),
            database: TestDatabase::new().await,
            runtime: None,
        };
        service.run().await;
        service
    }

    async fn run(&mut self) {
        let config = SignalConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            stun_urls: vec![],
            turn_urls: vec![],
            turn_shared_secret: None,
            turn_ttl_secs: 3600,
            database_url: self.database.database_url().into(),
            webauthn: Default::default(),
            allow_legacy_mode: true,
            trust_proxy_headers: false,
        };
        let runtime = Runtime::new().unwrap();
        let address = self.address;
        let started = runtime.spawn(async move {
            let listener = TcpListener::bind(address).await.unwrap();
            let address = listener.local_addr().unwrap();
            let state = AppState::new(config).await.unwrap();
            let router = build_private_router(state, SERVICE_KEY.into());
            let service = router.into_make_service_with_connect_info::<SocketAddr>();
            tokio::spawn(async move { axum::serve(listener, service).await });
            address
        });
        self.address = started.await.unwrap();
        self.runtime = Some(runtime);
    }

    /// Make the device that owns `dir` use this service and share itself.
    fn configure(&self, dir: &Path) {
        ServiceSettings::update(dir, |_| {
            let url = format!("http://{}", self.address);
            let mut settings = ServiceSettings::new(&url, SERVICE_KEY)?;
            settings.sharing = true;
            Ok(settings)
        })
        .unwrap();
    }

    fn stop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Device {
    dir: PathBuf,
    host: HostIdentity,
    controller: MasterIdentity,
    ledger: Arc<Mutex<LedgerStore>>,
    network: NetworkService,
}

impl Drop for Device {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn loopback() -> Vec<IpAddr> {
    vec![Ipv4Addr::LOCALHOST.into()]
}

impl Device {
    fn new(service: &Service, id: u8, addresses: fn() -> Vec<IpAddr>) -> Self {
        let dir = std::env::temp_dir().join(format!("openuu-trusted-{:x}", rand::random::<u64>()));
        service.configure(&dir);
        let host = HostIdentity::from_seed([id; 32]);
        let ledger = Arc::new(Mutex::new(LedgerStore::open_in_memory().unwrap()));
        let network = NetworkService::start(
            NetworkConfig {
                data_dir: dir.clone(),
                name: format!("Mac {id}"),
                proxy_port: 0,
                addresses,
            },
            &host,
            MasterIdentity::from_seed([id + 100; 32]),
            Arc::clone(&ledger),
        )
        .unwrap();
        Self {
            dir,
            host,
            controller: MasterIdentity::from_seed([id + 100; 32]),
            ledger,
            network,
        }
    }

    /// What pairing leaves behind when this device may control `target`.
    fn pair_with(&self, target: &Device) {
        self.may_control(target.host.public_key_bytes());
        let record = self.as_controller();
        let mut ledger = target.ledger.lock().unwrap();
        ledger.upsert_trusted_device(&record).unwrap();
        drop(ledger);
        target.network.refresh();
    }

    fn may_control(&self, host_key: [u8; 32]) {
        ServiceSettings::update(&self.dir, |settings| {
            let mut settings = settings.unwrap();
            settings.hosts.push(PairedHost {
                host_id: private_host_id(&host_key),
                host_name: "Mac".into(),
                host_pubkey_b64: STANDARD.encode(host_key),
                fingerprint: String::new(),
                signal_url: settings.signal_url.clone(),
                device_id: "controller".into(),
            });
            Ok(settings)
        })
        .unwrap();
        self.network.refresh();
    }

    /// How the ledger of another device remembers that this one may control it.
    fn as_controller(&self) -> TrustedDeviceRecord {
        let settings = ServiceSettings::load(&self.dir).unwrap().unwrap();
        TrustedDeviceRecord {
            device_id: format!("{}controller", settings.trust_prefix()),
            name: "Mac".into(),
            platform: DevicePlatform::MacOs,
            pubkey_pem: self.controller.public_key_bytes().to_vec(),
            created_at: 1,
            last_seen_at: 1,
            revoked: false,
        }
    }

    fn peer(&self) -> PeerStatus {
        let mut peers = self.network.status().peers;
        assert_eq!(peers.len(), 1);
        peers.remove(0)
    }

    fn set_sharing(&self, sharing: bool) {
        ServiceSettings::update(&self.dir, |settings| {
            Ok(ServiceSettings {
                sharing,
                ..settings.unwrap()
            })
        })
        .unwrap();
        self.network.refresh();
    }

    /// Open a connection the way a browser or ssh does with a SOCKS5 proxy.
    async fn open(&self, host: &str, port: u16) -> io::Result<TcpStream> {
        let proxy = self.network.status().proxy.expect("the proxy is running");
        let mut stream = TcpStream::connect(proxy).await?;
        let request = [
            &[5, 1, 0, 5, 1, 0, 3, host.len() as u8][..],
            host.as_bytes(),
            &port.to_be_bytes(),
        ];
        stream.write_all(&request.concat()).await?;
        let mut answer = [0; 12];
        stream.read_exact(&mut answer).await?;
        assert_eq!(answer[..3], [5, 0, 5]);
        match answer[3] {
            0 => Ok(stream),
            5 => Err(io::ErrorKind::ConnectionRefused.into()),
            code => Err(io::Error::other(format!("reply {code}"))),
        }
    }

    async fn open_peer(&self, port: u16) -> io::Result<TcpStream> {
        let hostname = self.peer().hostname.expect("known once it has shown up");
        self.open(&hostname, port).await
    }
}

/// A program that greets with its name, then returns what it receives.
struct Echo {
    port: u16,
    task: JoinHandle<()>,
}

impl Drop for Echo {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Echo {
    async fn start(name: &'static [u8; 4]) -> Self {
        let mut refused = Vec::new();
        let (listener, port) = loop {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            // Linux also hands out ports that belong to the entrances of
            // devices. Those are closed to others.
            if !(42_001..=42_999).contains(&port) {
                break (listener, port);
            }
            refused.push(listener);
        };
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    stream.write_all(name).await?;
                    let (mut reader, mut writer) = stream.split();
                    tokio::io::copy(&mut reader, &mut writer).await?;
                    writer.shutdown().await
                });
            }
        });
        Self { port, task }
    }
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + 2 * SHORT;
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        sleep(Duration::from_millis(10)).await;
    }
}

/// Every device in this file has its own keys. A service lets the same device
/// connect only once.
fn next_id() -> u8 {
    static NEXT: AtomicU8 = AtomicU8::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Two paired devices that let each other in and are connected.
async fn pair(service: &Service, addresses: fn() -> Vec<IpAddr>, path: ActivePath) -> [Device; 2] {
    let devices = [next_id(), next_id()].map(|id| Device::new(service, id, addresses));
    devices[0].pair_with(&devices[1]);
    devices[0].network.set_auto(true).unwrap();
    let other = devices[1].peer().peer_id;
    devices[1].network.allow(&other, None).unwrap();
    until("connected on the expected path", || {
        devices.iter().all(|device| {
            let peer = device.peer();
            peer.state == PeerState::Online && peer.path == Some(path)
        })
    })
    .await;
    devices
}

/// Check the greeting, then send a lot and close only this direction.
async fn exchange(mut stream: TcpStream, name: &[u8; 4]) {
    let mut greeting = [0; 4];
    stream.read_exact(&mut greeting).await.unwrap();
    assert_eq!(&greeting, name);
    let sent: Vec<u8> = (0..1_000_000u32).map(|i| (i * 31 % 251) as u8).collect();
    let (mut reader, mut writer) = stream.split();
    let mut received = Vec::new();
    let write = async {
        writer.write_all(&sent).await.unwrap();
        writer.shutdown().await.unwrap();
    };
    let ((), read) = tokio::join!(write, reader.read_to_end(&mut received));
    read.unwrap();
    assert!(received == sent, "{} bytes returned", received.len());
}

#[tokio::test(flavor = "multi_thread")]
async fn both_devices_open_services_of_the_other_one_directly_or_through_the_relay() {
    let service = Service::start().await;
    for (addresses, path) in [
        (loopback as fn() -> Vec<IpAddr>, ActivePath::Direct),
        (Vec::new, ActivePath::Relay),
    ] {
        let devices = pair(&service, addresses, path).await;
        let programs = [Echo::start(b"on A").await, Echo::start(b"on B").await];
        let names = [b"on A", b"on B"];
        for (from, to) in [(0, 1), (1, 0)] {
            let (device, port) = (&devices[from], programs[to].port);
            // By name through the proxy, and through a fixed port.
            exchange(device.open_peer(port).await.unwrap(), names[to]).await;
            let id = device.peer().peer_id;
            let fixed = device.network.add_forward(&id, port, None).unwrap();
            let stream = TcpStream::connect(("127.0.0.1", fixed)).await.unwrap();
            exchange(stream, names[to]).await;

            // A closed port looks closed.
            let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = closed.local_addr().unwrap().port();
            drop(closed);
            let refused = device.open_peer(port).await.unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::ConnectionRefused);
        }
        for device in &devices {
            let status = device.network.status();
            assert_eq!(status.relay, RelayStatus::Connected);
            assert_eq!(status.peers[0].path, Some(path));
            assert!(status.peers[0].rtt_ms.is_some());
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn revoking_ends_open_connections_and_keeps_the_device_out() {
    type Revoke = fn(&Device);
    let ways: [Revoke; 3] = [
        |device| device.network.revoke(&device.peer().peer_id).unwrap(),
        // Revoking the pairing includes the network.
        |device| {
            let mut ledger = device.ledger.lock().unwrap();
            let id = ledger.list_trusted_devices().unwrap()[0].device_id.clone();
            ledger.revoke_device(&id).unwrap();
            drop(ledger);
            device.network.refresh();
        },
        // So does leaving the service.
        |device| {
            std::fs::remove_file(device.dir.join("service.json")).unwrap();
            device.network.refresh();
        },
    ];
    let service = &Service::start().await;
    join_all(ways.map(|revoke| async move {
        let [a, b] = pair(service, loopback, ActivePath::Direct).await;
        let [on_a, on_b] = [Echo::start(b"on A").await, Echo::start(b"on B").await];
        let mut greeting = [0; 4];
        let mut inbound = a.open_peer(on_b.port).await.unwrap();
        inbound.read_exact(&mut greeting).await.unwrap();
        let mut outbound = b.open_peer(on_a.port).await.unwrap();
        outbound.read_exact(&mut greeting).await.unwrap();

        revoke(&b);
        // Both kinds end with an error, not as if everything had arrived.
        for stream in [&mut inbound, &mut outbound] {
            let ended = timeout(Duration::from_secs(1), stream.read(&mut greeting));
            assert!(ended.await.expect("ends at once").is_err());
        }
        until("A sees that B is gone", || {
            a.peer().state == PeerState::Waiting
        })
        .await;
        // From then on nobody has to wait for an answer that never comes.
        let failed = timeout(Duration::from_secs(1), a.open_peer(on_b.port));
        let failed = failed.await.expect("fails at once").unwrap_err();
        assert_eq!(failed.to_string(), "reply 4");
    }))
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rules_apply_to_open_connections_and_only_to_incoming_ones() {
    let service = Service::start().await;
    let [a, b] = pair(&service, loopback, ActivePath::Direct).await;
    let on_a = Echo::start(b"on A").await;
    let [open, closed] = [Echo::start(b"on B").await, Echo::start(b"on B").await];
    let refused = |result: io::Result<TcpStream>| {
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::ConnectionRefused);
    };
    let mut greeting = [0; 4];
    let mut stream = a.open_peer(closed.port).await.unwrap();
    stream.read_exact(&mut greeting).await.unwrap();
    let id = b.peer().peer_id;
    b.network.allow(&id, Some(vec![open.port])).unwrap();
    let ended = timeout(Duration::from_secs(1), stream.read(&mut greeting));
    assert!(ended.await.expect("ends at once").is_err());
    refused(a.open_peer(closed.port).await);
    exchange(a.open_peer(open.port).await.unwrap(), b"on B").await;

    // Pausing all access to this device leaves its own access alone.
    b.set_sharing(false);
    refused(a.open_peer(open.port).await);
    exchange(b.open_peer(on_a.port).await.unwrap(), b"on A").await;
    b.set_sharing(true);
    exchange(a.open_peer(open.port).await.unwrap(), b"on B").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_is_neither_a_way_to_third_ones_nor_to_the_internet() {
    let service = Service::start().await;
    let [a, b] = pair(&service, loopback, ActivePath::Direct).await;
    let on_a = Echo::start(b"on A").await;
    let id = b.peer().peer_id;
    let fixed = b.network.add_forward(&id, on_a.port, None).unwrap();
    let proxy = b.network.status().proxy.unwrap().port();
    for port in [fixed, proxy] {
        let refused = a.open_peer(port).await.unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::ConnectionRefused);
    }
    for host in ["example.com", "openuu.internal", "127.0.0.1", "localhost"] {
        let refused = a.open(host, on_a.port).await.unwrap_err();
        assert_eq!(refused.to_string(), "reply 2", "{host}");
    }
    let unknown = a.open("nobody.openuu.internal", 80).await.unwrap_err();
    assert_eq!(unknown.to_string(), "reply 4");
}

#[tokio::test(flavor = "multi_thread")]
async fn another_users_forward_cannot_be_reached_through_this_user() {
    let service = Service::start().await;
    // Two users of one Mac, each with a background service of their own and a
    // device only that service trusts.
    let [_u1, mine] = pair(&service, loopback, ActivePath::Direct).await;
    let [u2, _theirs] = pair(&service, loopback, ActivePath::Direct).await;
    let on_theirs = Echo::start(b"thei").await;
    let u2_peer = u2.peer().peer_id;

    // Their fixed port from the reserved range is refused by this user's
    // service, even though this user's service did not open it.
    let reserved = u2
        .network
        .add_forward(&u2_peer, on_theirs.port, None)
        .unwrap();
    assert_eq!(
        mine.open_peer(reserved).await.unwrap_err().kind(),
        io::ErrorKind::ConnectionRefused
    );

    // An older version also took a local port outside the reserved range,
    // which this user's service then mistook for an ordinary local service.
    let outside = free_local_port().await;
    let requested = u2
        .network
        .add_forward(&u2_peer, on_theirs.port, Some(outside));
    assert_eq!(requested, Err(NetworkError::InvalidPort), "{requested:?}");

    // Even a record left in the database from before the rule opens nothing.
    let legacy = free_local_port().await;
    let scope = ServiceSettings::load(&u2.dir)
        .unwrap()
        .unwrap()
        .trust_prefix();
    u2.ledger
        .lock()
        .unwrap()
        .add_network_forward(
            &scope,
            &openuu_core::ledger::NetworkForwardRecord {
                local_port: legacy,
                peer_id: u2_peer,
                remote_port: on_theirs.port,
            },
        )
        .unwrap();
    u2.network.refresh();
    let refused = mine.open_peer(legacy).await.unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::ConnectionRefused);
    let listed: Vec<u16> = u2.network.status().peers[0]
        .forwards
        .iter()
        .map(|forward| forward.local_port)
        .collect();
    assert_eq!(listed, [reserved]);
    let free = TcpListener::bind(("127.0.0.1", legacy)).await;
    assert!(free.is_ok(), "legacy forward is still listening");
}

async fn free_local_port() -> u16 {
    loop {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        if !(42_001..=42_999).contains(&port) {
            return port;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_service_is_found_again_without_losing_connections() {
    let mut service = Service::start().await;
    let direct = pair(&service, loopback, ActivePath::Direct).await;
    let relayed = pair(&service, Vec::new, ActivePath::Relay).await;
    let on_b = Echo::start(b"on B").await;
    let mut greeting = [0; 4];
    let mut streams = Vec::new();
    for [a, _] in [&direct, &relayed] {
        let mut stream = a.open_peer(on_b.port).await.unwrap();
        stream.read_exact(&mut greeting).await.unwrap();
        streams.push(stream);
    }

    service.stop();
    until("everyone notices", || {
        let devices = direct.iter().chain(&relayed);
        devices
            .map(|device| device.network.status().relay)
            .all(|relay| relay == RelayStatus::Connecting)
    })
    .await;
    // The direct path does not need the service.
    streams[0].write_all(b"1234").await.unwrap();
    streams[0].read_exact(&mut greeting).await.unwrap();
    assert_eq!(direct[0].peer().state, PeerState::Online);
    assert_eq!(relayed[0].peer().state, PeerState::Waiting);
    streams[1].write_all(b"5678").await.unwrap();

    service.run().await;
    let answer = timeout(2 * SHORT, streams[1].read_exact(&mut greeting));
    answer.await.expect("continues").unwrap();
    assert_eq!(&greeting, b"5678");
    for [a, _] in [direct, relayed] {
        exchange(a.open_peer(on_b.port).await.unwrap(), b"on B").await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_is_revoked_and_allowed_again_comes_back() {
    let service = Service::start().await;
    let [a, b] = pair(&service, loopback, ActivePath::Direct).await;
    let on_b = Echo::start(b"on B").await;
    let id = b.peer().peer_id;
    b.network.revoke(&id).unwrap();
    b.network.allow(&id, None).unwrap();
    until("B is connected again", || {
        b.peer().state == PeerState::Online
    })
    .await;
    exchange(a.open_peer(on_b.port).await.unwrap(), b"on B").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn another_service_is_used_without_delay() {
    let services = [Service::start().await, Service::start().await];
    let device = Device::new(&services[0], next_id(), Vec::new);
    for index in [0, 1, 0, 1, 0] {
        services[index].configure(&device.dir);
        device.may_control([9; 32]);
        device.network.set_auto(true).unwrap();
        let started = Instant::now();
        until("connected", || {
            device.network.status().relay == RelayStatus::Connected
        })
        .await;
        let waited = started.elapsed();
        assert!(waited < Duration::from_millis(900), "{waited:?}");
    }
}

/// The program itself. Only the bridge to the screen is replaced, by one that
/// does nothing.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_daemon_takes_part_from_its_start() {
    use openuu_hostd::runtime::load_or_create_host_identity;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, BufReader};
    use tokio::net::UnixStream;

    async fn ask(dir: &Path, request: Value) -> Value {
        let mut socket = loop {
            match UnixStream::connect(dir.join("hostd.sock")).await {
                Ok(socket) => break socket,
                Err(_) => sleep(Duration::from_millis(20)).await,
            }
        };
        let line = format!("{request}\n");
        socket.write_all(line.as_bytes()).await.unwrap();
        let mut reply = String::new();
        BufReader::new(socket).read_line(&mut reply).await.unwrap();
        serde_json::from_str(&reply).unwrap()
    }

    let service = Service::start().await;
    let device = Device::new(&service, next_id(), Vec::new);
    device.network.set_auto(true).unwrap();
    let dir = std::env::temp_dir().join(format!("ou-hostd-{:x}", rand::random::<u32>()));
    service.configure(&dir);
    let identity = load_or_create_host_identity(&dir).unwrap();
    device.may_control(identity.public_key_bytes());
    LedgerStore::open(&dir.join("openuu.sqlite"))
        .unwrap()
        .upsert_trusted_device(&device.as_controller())
        .unwrap();
    let mut daemon = tokio::process::Command::new(env!("CARGO_BIN_EXE_openuu-hostd"))
        .env_clear()
        .env("HOME", &dir)
        .env("OPENUU_DATA_DIR", &dir)
        .env("OPENUU_BRIDGE_BIN", "/usr/bin/false")
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let set_auto = json!({"op": "network_set_auto", "enabled": true});
    let reply = timeout(2 * SHORT, ask(&dir, set_auto)).await;
    assert_eq!(reply.expect("the daemon answers"), json!({"ok": true}));
    until("the daemon is online", || {
        device.peer().state == PeerState::Online
    })
    .await;
    let echo = Echo::start(b"echo").await;
    exchange(device.open_peer(echo.port).await.unwrap(), b"echo").await;
    let status = ask(&dir, json!({"op": "network_status"})).await;
    assert_eq!(status["network"]["relay"], "connected");
    assert_eq!(status["network"]["peers"][0]["state"], "online");

    daemon.kill().await.unwrap();
    until("the daemon is gone", || {
        device.peer().state == PeerState::Waiting
    })
    .await;
    std::fs::remove_dir_all(dir).unwrap();
}
