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
use tokio::sync::{Notify, mpsc};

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
    cut: Arc<Notify>,
}

impl DelayedLink {
    /// Closes every connection the link carries now, as a network that drops them would. Connections
    /// made after this are not affected.
    pub fn cut(&self) {
        self.cut.notify_waiters();
    }
}

pub async fn delayed_link(service: SocketAddr, one_way: Duration) -> DelayedLink {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let link = DelayedLink {
        address: listener.local_addr().unwrap(),
        connections: Arc::new(AtomicUsize::new(0)),
        round_trips: Arc::new(AtomicUsize::new(0)),
        one_way_micros: Arc::new(AtomicU64::new(one_way.as_micros() as u64)),
        cut: Arc::new(Notify::new()),
    };
    let (connections, round_trips, delay) = (
        Arc::clone(&link.connections),
        Arc::clone(&link.round_trips),
        Arc::clone(&link.one_way_micros),
    );
    let cut = Arc::clone(&link.cut);
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            connections.fetch_add(1, Ordering::SeqCst);
            round_trips.fetch_add(1, Ordering::SeqCst);
            let (delay, round_trips) = (Arc::clone(&delay), Arc::clone(&round_trips));
            let cut = Arc::clone(&cut);
            tokio::spawn(async move {
                // The client's connection is made a round trip after it starts; its data waits for that.
                let handshake = Duration::from_micros(2 * delay.load(Ordering::SeqCst));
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
                );
                let to_controller =
                    pass(server_read, client_write, delay, false, asked, round_trips);
                tokio::select! {
                    _ = async { tokio::join!(to_service, to_controller) } => {}
                    _ = cut.notified() => {}
                }
            });
        }
    });
    link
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
) {
    let (queue, mut due) = mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
    let read = async move {
        let mut chunk = vec![0; 65_536];
        while let Ok(n) = from.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            if asking {
                asked.store(true, Ordering::SeqCst);
            } else if asked.swap(false, Ordering::SeqCst) {
                round_trips.fetch_add(1, Ordering::SeqCst);
            }
            let at = Instant::now() + Duration::from_micros(delay.load(Ordering::SeqCst));
            if queue.send((at, chunk[..n].to_vec())).is_err() {
                break;
            }
        }
    };
    let write = async move {
        while let Some((at, bytes)) = due.recv().await {
            tokio::time::sleep_until(at.into()).await;
            if to.write_all(&bytes).await.is_err() {
                break;
            }
        }
        let _ = to.shutdown().await;
    };
    tokio::join!(read, write);
}
