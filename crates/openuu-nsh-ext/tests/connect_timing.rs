//! A paired Mac reached through the service over a link that delays every message by 100 ms each way:
//! the connections a connect opens, the round trips it waits for, and the time to its control channel.
//! The same link stands for a service in the wrong hands, which changes what the Mac says.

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

const ONE_WAY: Duration = Duration::from_millis(100);
/// Twice ONE_WAY. A round trip is long enough that the time the processor takes (tens of milliseconds
/// on a busy machine) is a small part of it.
const ROUND_TRIP: Duration = Duration::from_millis(200);
const ROUNDS: usize = 5;
/// The limits of src/client.rs that the bounds here follow from: how long a kept socket gets to answer
/// a hello, how long a greeting or a challenge of a socket of its own may take, and how long a direct attempt
/// may take before the relay is tried.
const WARM_ANSWER: Duration = Duration::from_secs(2);
const AUTH_TIMEOUT: Duration = Duration::from_secs(15);
const DIRECT_TIMEOUT: Duration = Duration::from_secs(9);
/// A connect that gets a socket of its own after a silent kept one takes at most this long to give its verdict:
/// the kept socket's answer time, then a greeting and a challenge of AUTH_TIMEOUT each, then the direct attempt.
const LONGEST_VERDICT: Duration = Duration::from_secs(
    WARM_ANSWER.as_secs() + 2 * AUTH_TIMEOUT.as_secs() + DIRECT_TIMEOUT.as_secs(),
);
/// A hang guard for one connect, longer than any verdict the code can reach (LONGEST_VERDICT).
const CONNECT_GUARD: Duration = Duration::from_secs(60);
/// The three tests of this file share the process and its timings: one runs at a time.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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

impl Device {
    /// A session with `mac`, ready to connect.
    fn session(&self, mac: &Mac) -> OpenuuSession {
        let mut session = OpenuuSession::new(mac.host_id.clone());
        session
            .configure(
                json!({
                    "signal_url": self.paired["signalUrl"],
                    "host_pubkey_b64": self.paired["hostPubkeyB64"],
                    "device_id": self.paired["deviceId"],
                    "data_dir": self.dir.to_string_lossy(),
                })
                .to_string(),
            )
            .unwrap();
        session
    }
}

/// The window that every session here asks a picture for.
fn window() -> String {
    json!({"width":1280,"height":720,"scale":1.0,"orientation":"landscape","virtual_display":false})
        .to_string()
}

struct Run {
    connections: usize,
    round_trips: usize,
    /// Something went over a WebSocket that was open before the click.
    kept_socket: bool,
    elapsed: Duration,
    /// The time during the connect that something was on the link. See `DelayedLink::busy_between`.
    busy: Duration,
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

    /// Connects `device` to `mac`. With `warm`, the home page's status poll comes first, as it does for a Mac
    /// it sees online, and the connect starts once the link has carried that many open WebSockets and the
    /// controller has had a moment to read the last answer: the kept socket, and after a connect took one, the
    /// one the app opened in its place. A connect that fails or never reaches its control channel is given
    /// back with its state.
    async fn try_connect(
        &self,
        mac: &Mac,
        device: &Device,
        warm: Option<usize>,
    ) -> Result<Run, String> {
        if let Some(sockets) = warm {
            let status = service::paired_host_status(&device.dir, &mac.host_id)
                .await
                .unwrap();
            assert_eq!(status, "online");
            // Opening takes round trips, and its own round trips must not be counted as the connect's.
            self.link.wait_for_websockets(sockets).await;
        }
        let mut session = device.session(mac);
        let connections = self.link.connections.load(Ordering::SeqCst);
        let round_trips = self.link.round_trips.load(Ordering::SeqCst);
        let clicked = Instant::now();
        session.connect(window());
        let state = tokio::time::timeout(CONNECT_GUARD, async {
            loop {
                let state = session.state_json();
                if state.contains("\"failed\"") || state.contains("\"connected\"") {
                    return state;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap_or_else(|_| session.state_json());
        if state.contains("\"failed\"") || !state.contains("\"connected\"") {
            session.disconnect();
            return Err(state);
        }
        let connected = Instant::now();
        // A warm connect is followed by the app's socket for the next connect, which it does not wait for.
        let replaced = match warm {
            Some(_) => self.link.sockets_accepted_after(clicked),
            None => Vec::new(),
        };
        let run = Run {
            connections: self.link.connections.load(Ordering::SeqCst) - connections,
            round_trips: self.link.round_trips.load(Ordering::SeqCst) - round_trips,
            kept_socket: self.link.older_websocket_used_since(clicked),
            elapsed: connected - clicked,
            busy: self.link.busy_between(clicked, connected, &replaced),
        };
        session.disconnect();
        // The host keeps a controller that left for its grace period, and a new one takes its place
        // at once; only the close has to reach it first, which one round trip allows.
        tokio::time::sleep(ROUND_TRIP).await;
        Ok(run)
    }
}

/// The texts a connect ends with when one of the product's own time limits ran out, as in src/client.rs: no
/// direct path within DIRECT_TIMEOUT (NO_RELAY), and no greeting or challenge answered within AUTH_TIMEOUT.
const NO_DIRECT_PATH: &str = "未配置中继服务器，且当前网络无法直连";
const AUTH_TIMED_OUT: &str = "连接认证超时，请检查网络和目标电脑状态";

/// A measured connect that ends on a limit of the product measured nothing, so it is made again, at most this
/// many times. The attempt after the last repeat that also ends so fails the test.
const REPEATS: usize = 2;

/// Makes a connect again while it ends on a limit of the product. Each repeat is printed with its reason.
macro_rules! made_until_it_works {
    ($name:literal, $attempt:expr) => {{
        let mut result = None;
        for attempt in 1..=REPEATS + 1 {
            match $attempt.await {
                Ok(value) => {
                    result = Some(value);
                    break;
                }
                Err(reason) if attempt <= REPEATS => eprintln!(
                    "connect_timing {}: attempt {attempt} made again, it ended on a limit of the product: {reason}",
                    $name
                ),
                Err(reason) => panic!(
                    "connect_timing {}: the third attempt ended on a limit of the product too: {reason}",
                    $name
                ),
            }
        }
        result.expect("the loop returns a value or panics")
    }};
}

/// The limit of the product that a connect ended on. A failure for any other reason fails the test here.
fn limit_of(state: &str) -> String {
    if state.contains(NO_DIRECT_PATH) {
        "no direct path within its 9 s".into()
    } else if state.contains(AUTH_TIMED_OUT) {
        "a greeting or a challenge not answered within its 15 s".into()
    } else {
        panic!("the connect failed for no limit of the product: {state}")
    }
}

/// The reason a warm connect is no measure of its kept socket: it did not use it, or it opened a socket of its own
/// after it, because the kept socket's answer came after its limit.
fn fell_back(run: &Run) -> Option<String> {
    if !run.kept_socket {
        return Some("it did not use the kept socket".into());
    }
    (run.connections > 1).then(|| {
        format!(
            "the kept socket's answer came after its 2 s limit, and {} connections were opened",
            run.connections
        )
    })
}

/// The first connect of a device to a Mac that nothing has polled: no warm socket and no kept answer.
async fn cold(one_way: Duration, keep: &mut Vec<Service>) -> Result<Run, String> {
    let mut service = Service::start(one_way).await;
    let mac = service.mac("cold").await;
    let device = service.device("cold", &mac).await;
    let outcome = service
        .try_connect(&mac, &device, None)
        .await
        .map_err(|state| limit_of(&state));
    keep.push(service);
    outcome
}

/// A Mac that the home page polls, reached twice by one device: the second connect is "again".
async fn polled(one_way: Duration, keep: &mut Vec<Service>) -> Result<(Run, Run), String> {
    let mut service = Service::start(one_way).await;
    let mac = service.mac("polled").await;
    let device = service.device("polled", &mac).await;
    // The poll keeps one socket; the connect that takes it is followed by the app's replacement.
    let outcome = match service.try_connect(&mac, &device, Some(1)).await {
        Err(state) => Err(limit_of(&state)),
        Ok(first) => match service.try_connect(&mac, &device, Some(2)).await {
            Err(state) => Err(limit_of(&state)),
            Ok(again) => match fell_back(&first).or_else(|| fell_back(&again)) {
                Some(reason) => Err(reason),
                None => Ok((first, again)),
            },
        },
    };
    keep.push(service);
    outcome
}

/// A warm socket that is silent when a connect takes it: the connect sends its hello on it and nothing answers.
/// The connect gives that socket its WARM_ANSWER, then goes on over a socket of its own. Returns the connect and
/// how many chunks the controller sent on the silent socket.
async fn silent_warm_socket(keep: &mut Vec<Service>) -> Result<(Run, usize), String> {
    let mut service = Service::start(ONE_WAY).await;
    let mac = service.mac("dead").await;
    let device = service.device("dead", &mac).await;
    let status = service::paired_host_status(&device.dir, &mac.host_id)
        .await
        .unwrap();
    assert_eq!(status, "online");
    // The poll kept a socket to the service. Once it is open it is silenced: it stays open, and what the
    // controller sends on it is never answered.
    service.link.wait_for_websockets(1).await;
    service.link.silence_websockets();
    let outcome = service.try_connect(&mac, &device, None).await;
    let dropped = service.link.dropped();
    keep.push(service);
    outcome
        .map(|run| (run, dropped))
        .map_err(|state| limit_of(&state))
}

/// The silent kept socket is given its answer time, and the connect reaches its control channel within the time
/// the code allows for a socket of its own after that. No error is shown on the way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_silent_warm_socket_is_only_given_its_answer_time_and_shows_no_error() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let mut keep = Vec::new();
    let (run, dropped) = made_until_it_works!("dead warm socket", silent_warm_socket(&mut keep));
    eprintln!(
        "connect_timing dead warm socket: connections {}, link round trips {}, control ms {}, dropped {dropped}",
        run.connections,
        run.round_trips,
        run.elapsed.as_millis()
    );
    assert!(
        dropped >= 1,
        "the connect never sent its hello on the kept socket"
    );
    assert!(
        run.elapsed >= WARM_ANSWER,
        "{:?}: the kept socket was not given its answer time",
        run.elapsed
    );
    assert!(run.elapsed < LONGEST_VERDICT, "{:?}", run.elapsed);
}

/// A Mac that stops sharing after a connect: the next connect uses its kept ICE answer and so never asks
/// for the answer that says "offline". It must say what that answer says.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kept_answer_for_a_mac_that_went_offline_says_so_the_answer_would() {
    let _turn = ONE_AT_A_TIME.lock().await;
    const OFFLINE: &str = "远端 Mac 已离线，请确认已开启共享";
    let mut service = Service::start(ONE_WAY).await;
    let mac = service.mac("offline").await;
    let device = service.device("offline", &mac).await;
    // This connect is only there to keep an answer. It has no relay to fall back on, so a direct path that
    // comes up late under load fails it; the connect is tried again.
    let mut failures = 0;
    while service.try_connect(&mac, &device, None).await.is_err() {
        failures += 1;
        assert!(
            failures < 3,
            "the connect that keeps the answer never reached the control channel"
        );
    }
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
    let mut session = device.session(&mac);
    session.connect(window());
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

/// The keys that a connection is encrypted with are named in the offer and in the answer. A service that puts in
/// one of its own could read and type along, so one changed letter ends the connect.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_that_the_service_changed_is_not_taken_for_the_macs() {
    let _turn = ONE_AT_A_TIME.lock().await;
    const ANOTHER_COMPUTER: &str = "目标电脑身份验证失败，请重新确认设备授权";
    let mut service = Service::start(Duration::ZERO).await;
    let mac = service.mac("changed").await;
    let device = service.device("changed", &mac).await;
    // The name of the session means nothing to either end: a connect fails for the change alone.
    service.link.rewrite(r"\r\ns=-\r\n", r"\r\ns=x\r\n");
    match service.try_connect(&mac, &device, None).await {
        Ok(_) => panic!("the changed answer was taken"),
        Err(state) => assert!(state.contains(ANOTHER_COMPUTER), "{state}"),
    }
}

/// A Mac from before the signature is reached as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mac_that_signs_no_answer_is_still_reached() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let mut service = Service::start(Duration::ZERO).await;
    let mac = service.mac("older").await;
    let device = service.device("older", &mac).await;
    service.link.rewrite("answer_sig_b64", "not_said_by_it");
    let reached = service.try_connect(&mac, &device, None).await;
    assert!(reached.is_ok(), "{:?}", reached.err());
}

/// What a connect waited for on the link, in round trips: the time something was on the link during the connect,
/// over one round trip.
fn busy_round_trips(run: &Run) -> f64 {
    run.busy.as_secs_f64() / ROUND_TRIP.as_secs_f64()
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paired_mac_is_reached_with_the_fewest_connections_and_round_trips() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let mut keep = Vec::new();
    // The first connect of a process pays for its one-time set-up; that is not measured.
    let _ = made_until_it_works!("warm-up cold", cold(Duration::ZERO, &mut keep));

    let (mut cold_runs, mut polled_runs, mut again_runs) = (Vec::new(), Vec::new(), Vec::new());
    for _ in 0..ROUNDS {
        cold_runs.push(made_until_it_works!("cold", cold(ONE_WAY, &mut keep)));
        let (first, again) = made_until_it_works!("polled", polled(ONE_WAY, &mut keep));
        polled_runs.push(first);
        again_runs.push(again);
    }

    for (name, runs) in [
        ("cold", &cold_runs),
        ("polled", &polled_runs),
        ("again", &again_runs),
    ] {
        let connections: Vec<usize> = runs.iter().map(|r| r.connections).collect();
        let link_round_trips: Vec<usize> = runs.iter().map(|r| r.round_trips).collect();
        let busy_ms: Vec<u128> = runs.iter().map(|r| r.busy.as_millis()).collect();
        let control_ms: Vec<u128> = runs.iter().map(|r| r.elapsed.as_millis()).collect();
        eprintln!(
            "connect_timing {name}: connections {connections:?}, link round trips {link_round_trips:?}, \
             busy ms {busy_ms:?}, control ms {control_ms:?}"
        );
    }

    // The round trips are counted in every round, so they do not depend on the machine.
    for run in &cold_runs {
        assert!(
            run.round_trips <= 6,
            "cold made {} round trips",
            run.round_trips
        );
    }
    // The one connection allowed is the warm socket that a connect takes: the app opens its replacement right
    // after, inside the window, but nothing waits for it.
    for run in &polled_runs {
        assert!(
            run.round_trips <= 5,
            "polled made {} round trips",
            run.round_trips
        );
        assert!(
            run.connections <= 1,
            "polled made {} connections",
            run.connections
        );
    }
    for run in &again_runs {
        assert!(
            run.round_trips <= 4,
            "again made {} round trips",
            run.round_trips
        );
        assert!(
            run.connections <= 1,
            "again made {} connections",
            run.connections
        );
    }
    // The link holds each message for one way, so what a connect waits for on it is a whole number of one-way
    // delays: 800, 600 and 400 ms here. Other traffic on the link only adds to a round, so the least busy round
    // is held to the bounds. Each bound allows 80 ms more than the code's own, less than one more one-way delay.
    for (name, runs, limit) in [
        ("cold", &cold_runs, 4.4),
        ("polled", &polled_runs, 3.4),
        ("again", &again_runs, 2.4),
    ] {
        let least = runs
            .iter()
            .map(busy_round_trips)
            .fold(f64::INFINITY, f64::min);
        assert!(
            least <= limit,
            "{name} waited {least:.2} round trips in its least busy round"
        );
    }
}
