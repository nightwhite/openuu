//! What the connection tests share: a host that records what it is asked to do, and a link to the
//! service that is slow in the way a real one is.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use openuu_core::input::DisplayRect;
use openuu_core::ledger::{PlacedWindowRecord, SavedDisplayModeRecord};
use openuu_core::virtual_display::DisplayModePlan;
use openuu_hostd::{BridgePermissions, DaemonError, SystemBridge, WindowSnapshot};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

#[derive(Default)]
pub struct LoopbackBridge {
    pub desktop_active: std::sync::atomic::AtomicBool,
    pub actions: Mutex<Vec<openuu_core::input::InjectedAction>>,
    /// How many milliseconds macOS takes to answer a permission check.
    pub check_delay: std::sync::atomic::AtomicU64,
    pub keyframes: std::sync::atomic::AtomicU64,
}
impl SystemBridge for LoopbackBridge {
    fn check_session_status(&self) -> Result<(BridgePermissions, Option<bool>), DaemonError> {
        let delay = self.check_delay.load(std::sync::atomic::Ordering::Relaxed);
        std::thread::sleep(std::time::Duration::from_millis(delay));
        let active = self
            .desktop_active
            .load(std::sync::atomic::Ordering::Relaxed);
        Ok((self.check_permissions()?, Some(active)))
    }
    fn check_permissions(&self) -> Result<BridgePermissions, DaemonError> {
        Ok(BridgePermissions {
            screen_recording: true,
            accessibility: true,
            screen_locked: false,
        })
    }
    fn list_display_modes(&self) -> Result<Vec<SavedDisplayModeRecord>, DaemonError> {
        Ok(vec![])
    }
    fn list_apps(&self) -> Result<Vec<openuu_core::protocol::AppSummary>, DaemonError> {
        Ok(vec![openuu_core::protocol::AppSummary {
            app_id: "test.finder".into(),
            name: "Finder".into(),
            running: true,
        }])
    }
    fn launch_app(&self, app_id: &str) -> Result<i32, DaemonError> {
        if app_id == "test.finder" {
            Ok(900)
        } else {
            Err(DaemonError::Bridge("application not found".into()))
        }
    }
    fn list_windows(&self, _v: Option<u32>) -> Result<Vec<WindowSnapshot>, DaemonError> {
        Ok(vec![WindowSnapshot {
            window_id: 77,
            pid: 900,
            app_name: "Finder".into(),
            title: "Home".into(),
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 600.0,
            was_fullscreen: false,
            was_minimized: false,
            is_on_virtual_display: false,
        }])
    }
    fn display_bounds(&self, _d: u32) -> Result<DisplayRect, DaemonError> {
        Ok(DisplayRect {
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
        })
    }
    fn create_virtual_display(&self, _p: &DisplayModePlan, _n: &str) -> Result<u32, DaemonError> {
        Ok(55)
    }
    fn reshape_virtual_display(&self, _d: u32, _p: &DisplayModePlan) -> Result<(), DaemonError> {
        Ok(())
    }
    fn move_window(
        &self,
        _p: i32,
        _w: u32,
        _d: u32,
        _b: f64,
        _f: i32,
    ) -> Result<bool, DaemonError> {
        Ok(true)
    }
    fn undo_font(&self, _p: i32, _w: u32, _s: i32) -> Result<(), DaemonError> {
        Ok(())
    }
    fn restore_window(&self, _r: &PlacedWindowRecord) -> Result<bool, DaemonError> {
        Ok(true)
    }
    fn restore_display_mode(&self, _m: &SavedDisplayModeRecord) -> Result<bool, DaemonError> {
        Ok(true)
    }
    fn retire_virtual_display(&self, _s: u32) -> Result<bool, DaemonError> {
        Ok(true)
    }
    fn inject_action(
        &self,
        action: &openuu_core::input::InjectedAction,
    ) -> Result<(), DaemonError> {
        self.actions.lock().unwrap().push(action.clone());
        Ok(())
    }
    fn start_media(&self, _d: u32, _w: u32, _h: u32) -> Result<(), DaemonError> {
        self.desktop_active
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
    fn reconfigure_media(&self, d: u32, w: u32, h: u32) -> Result<(), DaemonError> {
        self.start_media(d, w, h)
    }
    fn stop_media(&self) -> Result<(), DaemonError> {
        self.desktop_active
            .store(false, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
    fn request_keyframe(&self) -> Result<(), DaemonError> {
        self.keyframes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
    fn set_clipboard(&self, _t: &str) -> Result<(), DaemonError> {
        Ok(())
    }
    fn release_stuck_inputs_on_recovery(&self) -> Result<(), DaemonError> {
        Ok(())
    }
}

/// A TCP link to the service. Every chunk of data is held for the current delay on its way each way,
/// and each connection costs a round trip to be made, as TCP does.
pub struct DelayedLink {
    pub address: SocketAddr,
    /// Connections the link has carried, counted as they are accepted.
    pub connections: Arc<AtomicUsize>,
    /// Round trips the link has carried: the one that makes each connection, and each request that
    /// the service answers. Requests sent before an answer count as one.
    pub round_trips: Arc<AtomicUsize>,
    /// The one-way delay in microseconds, read for every chunk.
    pub one_way_micros: Arc<AtomicU64>,
    /// The WebSockets the link has carried, each with its flags.
    sockets: Arc<Mutex<Vec<Socket>>>,
    /// Chunks the controller sent on silenced WebSockets: they go nowhere.
    dropped: Arc<AtomicUsize>,
    /// Each stretch of time a connection or a chunk spends on the link, with its connection: from when the
    /// link has it until it is due.
    holds: Arc<Mutex<Vec<(usize, Instant, Instant)>>>,
    /// What is changed, and into what, in everything the service says.
    rewrite: Rewrite,
}

type Rewrite = Arc<Mutex<Option<(&'static str, &'static str)>>>;

/// What the controller needs to read an answer that the link has delivered, with room for a busy processor.
const SETTLE: Duration = Duration::from_millis(800);

/// One WebSocket of the link: silenced once `silent` is set, and open once the answer to its upgrade has reached
/// the controller.
#[derive(Clone)]
struct Socket {
    silent: Arc<AtomicBool>,
    open: Arc<AtomicBool>,
    connection: usize,
    accepted: Instant,
}

impl DelayedLink {
    /// Waits until the link has carried `count` WebSockets and the answer to every upgrade has reached the
    /// controller, then gives the controller SETTLE to read its answer. Under load a socket opens later than
    /// any fixed wait would allow.
    pub async fn wait_for_websockets(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let open = {
                    let sockets = self.sockets.lock().unwrap();
                    sockets.len() >= count && sockets.iter().all(|s| s.open.load(Ordering::SeqCst))
                };
                if open {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the link did not carry {count} open WebSockets"));
        tokio::time::sleep(SETTLE).await;
    }

    /// Silences every WebSocket the link carries now: what is sent either way is dropped, and nothing
    /// is closed, so the controller hears nothing back on it. WebSockets opened after this are not affected.
    pub fn silence_websockets(&self) {
        for socket in self.sockets.lock().unwrap().iter() {
            socket.silent.store(true, Ordering::SeqCst);
        }
    }

    /// From now on everything the service says has `to` where it said `from`, as if the service were in the wrong
    /// hands. Both are of one length, which the frames around them give.
    pub fn rewrite(&self, from: &'static str, to: &'static str) {
        assert_eq!(from.len(), to.len());
        *self.rewrite.lock().unwrap() = Some((from, to));
    }

    /// Chunks the controller sent on silenced WebSockets.
    pub fn dropped(&self) -> usize {
        self.dropped.load(Ordering::SeqCst)
    }

    /// The WebSockets accepted at or after `at`, by connection. A warm socket that a connect takes is followed by a
    /// socket of its own, which the connect does not wait for.
    pub fn sockets_accepted_after(&self, at: Instant) -> Vec<usize> {
        self.sockets
            .lock()
            .unwrap()
            .iter()
            .filter(|socket| socket.accepted >= at)
            .map(|socket| socket.connection)
            .collect()
    }

    /// Whether anything went over a WebSocket after `at` that was there before: the kept socket, when a connect takes it.
    pub fn older_websocket_used_since(&self, at: Instant) -> bool {
        let sockets = self.sockets.lock().unwrap();
        let older = |connection| {
            sockets
                .iter()
                .any(|socket| socket.connection == connection && socket.accepted < at)
        };
        let holds = self.holds.lock().unwrap();
        holds
            .iter()
            .any(|(connection, start, _)| *start >= at && older(*connection))
    }

    /// The time between `from` and `to` during which something was on the link: the stretches it held that are
    /// due by `to`, laid over each other, except those of the connections in `skip`. What the link delays is what
    /// this counts; the time the processor and the service take between two messages is not on the link.
    pub fn busy_between(&self, from: Instant, to: Instant, skip: &[usize]) -> Duration {
        let mut spans: Vec<(Instant, Instant)> = self
            .holds
            .lock()
            .unwrap()
            .iter()
            .filter(|(connection, _, end)| !skip.contains(connection) && *end > from && *end <= to)
            .map(|(_, start, end)| ((*start).max(from), *end))
            .collect();
        spans.sort();
        let mut total = Duration::ZERO;
        let mut current: Option<(Instant, Instant)> = None;
        for (start, end) in spans {
            current = match current {
                Some((first, last)) if start <= last => Some((first, last.max(end))),
                Some((first, last)) => {
                    total += last - first;
                    Some((start, end))
                }
                None => Some((start, end)),
            };
        }
        if let Some((first, last)) = current {
            total += last - first;
        }
        total
    }
}

/// What one connection of the link needs to be silenced or rewritten, and the link's record of that.
#[derive(Clone)]
struct Muting {
    /// Set while the connection is a WebSocket that the service has not answered yet.
    awaiting: Arc<AtomicBool>,
    socket: Socket,
    sockets: Arc<Mutex<Vec<Socket>>>,
    dropped: Arc<AtomicUsize>,
    holds: Arc<Mutex<Vec<(usize, Instant, Instant)>>>,
    connection: usize,
    rewrite: Rewrite,
}

pub async fn delayed_link(service: SocketAddr, one_way: Duration) -> DelayedLink {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let link = DelayedLink {
        address: listener.local_addr().unwrap(),
        connections: Arc::new(AtomicUsize::new(0)),
        round_trips: Arc::new(AtomicUsize::new(0)),
        one_way_micros: Arc::new(AtomicU64::new(one_way.as_micros() as u64)),
        sockets: Arc::default(),
        dropped: Arc::default(),
        holds: Arc::default(),
        rewrite: Arc::default(),
    };
    let (connections, round_trips, delay) = (
        Arc::clone(&link.connections),
        Arc::clone(&link.round_trips),
        Arc::clone(&link.one_way_micros),
    );
    let (sockets, dropped, holds, rewrite) = (
        Arc::clone(&link.sockets),
        Arc::clone(&link.dropped),
        Arc::clone(&link.holds),
        Arc::clone(&link.rewrite),
    );
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let connection = connections.fetch_add(1, Ordering::SeqCst);
            round_trips.fetch_add(1, Ordering::SeqCst);
            let (delay, round_trips) = (Arc::clone(&delay), Arc::clone(&round_trips));
            let muting = Muting {
                awaiting: Arc::new(AtomicBool::new(false)),
                socket: Socket {
                    silent: Arc::new(AtomicBool::new(false)),
                    open: Arc::new(AtomicBool::new(false)),
                    connection,
                    accepted: Instant::now(),
                },
                sockets: Arc::clone(&sockets),
                dropped: Arc::clone(&dropped),
                holds: Arc::clone(&holds),
                connection,
                rewrite: Arc::clone(&rewrite),
            };
            tokio::spawn(async move {
                // The client's connection is made a round trip after it starts; its data waits for that.
                let handshake = Duration::from_micros(2 * delay.load(Ordering::SeqCst));
                let began = Instant::now();
                muting
                    .holds
                    .lock()
                    .unwrap()
                    .push((muting.connection, began, began + handshake));
                tokio::time::sleep(handshake).await;
                let Ok(server) = TcpStream::connect(service).await else {
                    return;
                };
                let (client_read, client_write) = client.into_split();
                let (server_read, server_write) = server.into_split();
                let asked = Arc::new(AtomicBool::new(false));
                let to_service = pass(
                    client_read,
                    server_write,
                    Arc::clone(&delay),
                    true,
                    Arc::clone(&asked),
                    Arc::clone(&round_trips),
                    muting.clone(),
                );
                let to_controller = pass(
                    server_read,
                    client_write,
                    delay,
                    false,
                    asked,
                    round_trips,
                    muting,
                );
                tokio::join!(to_service, to_controller);
            });
        }
    });
    link
}

/// Whether a chunk from the controller opens a WebSocket: its upgrade request.
fn is_websocket_request(chunk: &[u8]) -> bool {
    String::from_utf8_lossy(chunk)
        .to_ascii_lowercase()
        .contains("upgrade: websocket")
}

/// Carries one direction. `asking` is the controller's side: a chunk from it is a request, and the
/// first chunk from the service after it is the answer, which completes a round trip.
async fn pass(
    mut from: OwnedReadHalf,
    mut to: OwnedWriteHalf,
    delay: Arc<AtomicU64>,
    asking: bool,
    asked: Arc<AtomicBool>,
    round_trips: Arc<AtomicUsize>,
    muting: Muting,
) {
    let (queue, mut due) = mpsc::unbounded_channel::<(Instant, Vec<u8>, Option<Socket>)>();
    let read = async move {
        let mut chunk = vec![0; 65_536];
        let mut first = true;
        while let Ok(n) = from.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            if asking && first && is_websocket_request(&chunk[..n]) {
                muting.awaiting.store(true, Ordering::SeqCst);
                muting.sockets.lock().unwrap().push(muting.socket.clone());
            }
            first = false;
            // The answer to the upgrade opens the WebSocket once the controller has received it.
            let opens =
                if !asking && muting.awaiting.load(Ordering::SeqCst) && ends_head(&chunk[..n]) {
                    muting.awaiting.store(false, Ordering::SeqCst);
                    Some(muting.socket.clone())
                } else {
                    None
                };
            if muting.socket.silent.load(Ordering::SeqCst) {
                if asking {
                    muting.dropped.fetch_add(1, Ordering::SeqCst);
                }
                continue;
            }
            if asking {
                asked.store(true, Ordering::SeqCst);
            } else if asked.swap(false, Ordering::SeqCst) {
                round_trips.fetch_add(1, Ordering::SeqCst);
            }
            if !asking && let Some((from, to)) = *muting.rewrite.lock().unwrap() {
                for at in 0..n {
                    if chunk[at..n].starts_with(from.as_bytes()) {
                        chunk[at..at + to.len()].copy_from_slice(to.as_bytes());
                    }
                }
            }
            let read_at = Instant::now();
            let at = read_at + Duration::from_micros(delay.load(Ordering::SeqCst));
            muting
                .holds
                .lock()
                .unwrap()
                .push((muting.connection, read_at, at));
            if queue.send((at, chunk[..n].to_vec(), opens)).is_err() {
                break;
            }
        }
    };
    let write = async move {
        while let Some((at, bytes, opens)) = due.recv().await {
            tokio::time::sleep_until(at.into()).await;
            if to.write_all(&bytes).await.is_err() {
                break;
            }
            if let Some(socket) = opens {
                socket.open.store(true, Ordering::SeqCst);
            }
        }
        let _ = to.shutdown().await;
    };
    tokio::join!(read, write);
}

/// Whether a chunk from the service holds the blank line that ends the head of its answer.
fn ends_head(chunk: &[u8]) -> bool {
    chunk.windows(4).any(|window| window == b"\r\n\r\n")
}
