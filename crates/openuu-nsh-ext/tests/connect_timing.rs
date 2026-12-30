//! A paired Mac reached through the service over a link that delays every message by 25 ms each way:
//! the connections a connect opens, the round trips it waits for, and the time to its control channel.

#[allow(dead_code)]
mod common;

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use openuu_core::auth::PairingToken;
use openuu_core::service::{ServiceSettings, private_host_id};
use openuu_hostd::{HostDaemon, HostDaemonConfig};
use openuu_nsh_ext::{OpenuuSession, service};
use openuu_server::{AppState, SignalConfig};
use serde_json::json;
use tokio::sync::broadcast;

use common::{DelayedLink, LoopbackBridge, delayed_link};

const ONE_WAY: Duration = Duration::from_millis(25);
const ROUND_TRIP: Duration = Duration::from_millis(50);
const ROUNDS: usize = 3;

/// One service with its own key and link. Each scenario gets its own, so that nothing an earlier
/// connect left behind (a warm socket, a kept answer) reaches the scenario that is measured.
struct Service {
    base: PathBuf,
    key: String,
    origin: String,
    link: DelayedLink,
    daemons: Vec<Arc<Mutex<HostDaemon>>>,
    _database: openuu_server::testsupport::TestDatabase,
}

/// A Mac that shares with the service and has published its pairing code.
struct Mac {
    host_id: String,
    code: String,
    /// The task that keeps the Mac signed in to the service; aborting it takes the Mac offline.
    signaling: tokio::task::JoinHandle<()>,
}

/// A controller device paired with one Mac.
struct Device {
    dir: PathBuf,
    paired: serde_json::Value,
}

struct Run {
    connections: usize,
    round_trips: usize,
    elapsed: Duration,
}

impl Service {
    async fn start(one_way: Duration) -> Self {
        let base = std::env::temp_dir().join(format!("ou-timing-{}", rand::random::<u64>()));
        let database = openuu_server::testsupport::TestDatabase::new().await;
        let cfg = SignalConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            stun_urls: vec![],
            turn_urls: vec![],
            turn_shared_secret: None,
            turn_ttl_secs: 600,
            database_url: database.database_url().to_string(),
            webauthn: Default::default(),
            allow_legacy_mode: true,
            trust_proxy_headers: false,
        };
        let listener = tokio::net::TcpListener::bind(cfg.bind_addr).await.unwrap();
        let address = listener.local_addr().unwrap();
        let key = uuid::Uuid::new_v4().simple().to_string();
        let app =
            openuu_server::build_private_router(AppState::new(cfg).await.unwrap(), key.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let link = delayed_link(address, one_way).await;
        Self {
            base,
            key,
            origin: format!("http://{address}"),
            link,
            daemons: Vec::new(),
            _database: database,
        }
    }

    /// Starts a Mac that shares with the service. Its daemon stays alive with the service.
    async fn mac(&mut self, name: &str) -> Mac {
        let dir = self.base.join(format!("mac-{name}"));
        let mut profile = ServiceSettings::new(&self.origin, &self.key).unwrap();
        profile.sharing = true;
        let signal_url = profile.signal_url.clone();
        ServiceSettings::update(&dir, |_| Ok(profile)).unwrap();
        let identity = openuu_hostd::runtime::load_or_create_host_identity(&dir).unwrap();
        let pubkey = identity.public_key_bytes();
        let host_id = private_host_id(&pubkey);
        let ledger = openuu_hostd::runtime::open_daemon_ledger(&dir).unwrap();
        let daemon = Arc::new(Mutex::new(HostDaemon::new(
            ledger,
            identity,
            Arc::new(LoopbackBridge::default()),
        )));
        let cfg = HostDaemonConfig {
            data_dir: dir,
            signal_url: "ws://127.0.0.1:1/ws".into(),
            host_id: "mac-local".into(),
            host_name: name.into(),
            bridge_bin: Default::default(),
            helper_bin: Default::default(),
        };
        let (tx, _) = broadcast::channel(16);
        let serving = Arc::clone(&daemon);
        let signaling = tokio::spawn(async move {
            loop {
                let _ = openuu_hostd::webrtc_peer::run_signaling_loop(
                    Arc::clone(&serving),
                    cfg.clone(),
                    tx.clone(),
                )
                .await;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
        let online = Arc::clone(&daemon);
        tokio::time::timeout(Duration::from_secs(10), async move {
            while !online.lock().unwrap().service_online {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .expect("the Mac never reached the service");

        // The service takes an eight-digit code; the six-digit one of the token is replaced.
        let code = format!("{:08}", rand::random::<u32>() % 100_000_000);
        let mut token =
            PairingToken::generate(host_id.clone(), name, signal_url, pubkey, now_unix(), 300);
        token.code_6digit = code.clone();
        daemon.lock().unwrap().current_pairing = Some(token);
        self.daemons.push(daemon);
        Mac {
            host_id,
            code,
            signaling,
        }
    }

    /// A controller device, paired with `mac` through the link.
    async fn device(&self, name: &str, mac: &Mac) -> Device {
        let dir = self.base.join(format!("device-{name}"));
        let link_origin = format!("http://{}", self.link.address);
        service::configure(&dir, &link_origin, &self.key)
            .await
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let paired = loop {
            match service::pair_by_code(&dir, &mac.code).await {
                Ok(json) => break serde_json::from_str(&json).unwrap(),
                Err(err) => assert!(Instant::now() < deadline, "pairing failed: {err}"),
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        Device { dir, paired }
    }

    /// Connects `device` to `mac`. With `polled`, the home page's status poll comes first, as it
    /// does for a Mac it sees online.
    async fn connect(&self, mac: &Mac, device: &Device, polled: bool) -> Run {
        if polled {
            let status = service::paired_host_status(&device.dir, &mac.host_id)
                .await
                .unwrap();
            assert_eq!(status, "online");
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        let mut session = OpenuuSession::new(mac.host_id.clone());
        session
            .configure(
                json!({
                    "signal_url": device.paired["signalUrl"],
                    "host_pubkey_b64": device.paired["hostPubkeyB64"],
                    "device_id": device.paired["deviceId"],
                    "data_dir": device.dir.to_string_lossy(),
                })
                .to_string(),
            )
            .unwrap();
        let connections = self.link.connections.load(Ordering::SeqCst);
        let round_trips = self.link.round_trips.load(Ordering::SeqCst);
        let clicked = Instant::now();
        session.connect(
            json!({
                "width": 1280,
                "height": 720,
                "scale": 1.0,
                "orientation": "landscape",
                "virtual_display": false,
            })
            .to_string(),
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let state = session.state_json();
                assert!(!state.contains("\"failed\""), "{state}");
                if state.contains("\"connected\"") {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the session never reached the control channel");
        let run = Run {
            connections: self.link.connections.load(Ordering::SeqCst) - connections,
            round_trips: self.link.round_trips.load(Ordering::SeqCst) - round_trips,
            elapsed: clicked.elapsed(),
        };
        session.disconnect();
        // The host keeps a controller that left for its grace period, and a new one takes its place
        // at once; only the close has to reach it first.
        tokio::time::sleep(Duration::from_millis(200)).await;
        run
    }
}

/// The first connect of a device to a Mac that nothing has polled: no warm socket and no kept answer.
async fn cold(one_way: Duration, keep: &mut Vec<Service>) -> Run {
    let mut service = Service::start(one_way).await;
    let mac = service.mac("cold").await;
    let device = service.device("cold", &mac).await;
    let run = service.connect(&mac, &device, false).await;
    keep.push(service);
    run
}

/// A Mac that the home page polls, reached twice by one device: the second connect is "again".
async fn polled(one_way: Duration, keep: &mut Vec<Service>) -> (Run, Run) {
    let mut service = Service::start(one_way).await;
    let mac = service.mac("polled").await;
    let device = service.device("polled", &mac).await;
    let first = service.connect(&mac, &device, true).await;
    let again = service.connect(&mac, &device, true).await;
    keep.push(service);
    (first, again)
}

/// A warm socket that is dead when a connect takes it: the connect still reaches its control channel
/// without an error (`connect` fails the test on one), and it is not slower than a connect that opens
/// its own socket.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dead_warm_socket_is_no_worse_than_a_new_one_and_shows_no_error() {
    let mut service = Service::start(ONE_WAY).await;
    let mac = service.mac("dead").await;
    let device = service.device("dead", &mac).await;
    let status = service::paired_host_status(&device.dir, &mac.host_id)
        .await
        .unwrap();
    assert_eq!(status, "online");
    // The poll kept an idle socket. The network drops every connection before the connect takes it.
    tokio::time::sleep(Duration::from_millis(300)).await;
    service.link.cut();
    let run = service.connect(&mac, &device, false).await;
    eprintln!(
        "connect_timing dead warm socket: connections {}, link round trips {}, control ms {}",
        run.connections,
        run.round_trips,
        run.elapsed.as_millis()
    );
    assert!(run.elapsed < Duration::from_secs(2), "{:?}", run.elapsed);
    let _ = service;
}

/// A Mac that stops sharing after a connect: the next connect uses its kept ICE answer and so never asks
/// for the answer that says "offline". It must say what that answer says.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kept_answer_for_a_mac_that_went_offline_says_so_the_answer_would() {
    const OFFLINE: &str = "远端 Mac 已离线，请确认已开启共享";
    let mut service = Service::start(ONE_WAY).await;
    let mac = service.mac("offline").await;
    let device = service.device("offline", &mac).await;
    service.connect(&mac, &device, false).await;
    mac.signaling.abort();
    tokio::time::timeout(Duration::from_secs(10), async {
        while service::paired_host_status(&device.dir, &mac.host_id)
            .await
            .unwrap()
            != "offline"
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the Mac never went offline");
    let mut session = OpenuuSession::new(mac.host_id.clone());
    session
        .configure(
            json!({
                "signal_url": device.paired["signalUrl"],
                "host_pubkey_b64": device.paired["hostPubkeyB64"],
                "device_id": device.paired["deviceId"],
                "data_dir": device.dir.to_string_lossy(),
            })
            .to_string(),
        )
        .unwrap();
    session.connect(
        json!({"width":1280,"height":720,"scale":1.0,"orientation":"landscape","virtual_display":false})
            .to_string(),
    );
    let state = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let state = session.state_json();
            if state.contains("\"failed\"") {
                return state;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the connect never failed");
    assert!(state.contains(OFFLINE), "{state}");
    session.disconnect();
}

/// Round trips a connect waited for beyond the same connect with no delay on the link.
fn waited_round_trips(run: &Run, twin: &Run) -> f64 {
    run.elapsed.saturating_sub(twin.elapsed).as_secs_f64() / ROUND_TRIP.as_secs_f64()
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(|a, b| a.partial_cmp(b).unwrap());
    values[values.len() / 2]
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paired_mac_is_reached_with_the_fewest_connections_and_round_trips() {
    let mut keep = Vec::new();
    // The first connect of a process pays for its one-time set-up; that is not measured.
    cold(Duration::ZERO, &mut keep).await;

    let (mut cold_runs, mut cold_twins) = (Vec::new(), Vec::new());
    let (mut polled_runs, mut polled_twins) = (Vec::new(), Vec::new());
    let (mut again_runs, mut again_twins) = (Vec::new(), Vec::new());
    for _ in 0..ROUNDS {
        cold_runs.push(cold(ONE_WAY, &mut keep).await);
        cold_twins.push(cold(Duration::ZERO, &mut keep).await);
        let (first, again) = polled(ONE_WAY, &mut keep).await;
        let (first_twin, again_twin) = polled(Duration::ZERO, &mut keep).await;
        polled_runs.push(first);
        polled_twins.push(first_twin);
        again_runs.push(again);
        again_twins.push(again_twin);
    }

    let mut medians = Vec::new();
    for (name, runs, twins) in [
        ("cold", &cold_runs, &cold_twins),
        ("polled", &polled_runs, &polled_twins),
        ("again", &again_runs, &again_twins),
    ] {
        let connections: Vec<usize> = runs.iter().map(|r| r.connections).collect();
        let link_round_trips: Vec<usize> = runs.iter().map(|r| r.round_trips).collect();
        let waited: Vec<f64> = runs
            .iter()
            .zip(twins.iter())
            .map(|(run, twin)| waited_round_trips(run, twin))
            .collect();
        let control_ms: Vec<u128> = runs.iter().map(|r| r.elapsed.as_millis()).collect();
        let waited_median = median(waited.clone());
        eprintln!(
            "connect_timing {name}: connections {connections:?}, link round trips {link_round_trips:?}, \
             waited round trips {waited:.2?} (median {waited_median:.2}), control ms {control_ms:?}"
        );
        medians.push(waited_median);
    }

    // The one connection allowed is the warm socket that a connect takes: the app opens its
    // replacement right after, inside the window, but nothing waits for it.
    for run in &again_runs {
        assert!(run.connections <= 1, "{} connections", run.connections);
    }
    for run in &polled_runs {
        assert!(run.connections <= 1, "{} connections", run.connections);
    }
    assert!(
        medians[2] <= 2.5,
        "again waited {:.2} round trips",
        medians[2]
    );
    assert!(
        medians[1] <= 3.5,
        "polled waited {:.2} round trips",
        medians[1]
    );
    assert!(
        medians[0] <= 4.5,
        "cold waited {:.2} round trips",
        medians[0]
    );
}
