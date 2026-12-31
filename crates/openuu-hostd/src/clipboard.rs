//! This computer's end of the clipboard sync, on the channel its controller opened for it.

use crate::{HostDaemon, SystemBridge};
use openuu_core::clipboard::{self, Clip, Config, Count, Pasteboard, Role};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;

/// Looking is one short round trip to the bridge.
const POLL: Duration = Duration::from_millis(400);

/// The clipboard of this computer, as the controller of one session may use it.
struct Shared {
    daemon: Arc<Mutex<HostDaemon>>,
    bridge: Arc<dyn SystemBridge>,
    device: String,
    generation: u64,
    /// False once the session is being ended, a moment before its channels close.
    alive: Arc<AtomicBool>,
}

impl Shared {
    /// Whether that session still is, on an unlocked computer.
    fn open(&self) -> bool {
        if !self.alive.load(Ordering::Acquire) {
            return false;
        }
        let daemon = self.daemon.lock().unwrap();
        daemon.is_current_peer(self.generation) && daemon.shares_clipboard_with(&self.device)
    }
}

impl Pasteboard for Shared {
    /// The number tells no contents, so it is asked even while locked.
    fn change_count(&self) -> Count {
        labelled(|| self.bridge.clipboard_count().ok(), || self.open())
    }

    fn asks(&self) -> bool {
        self.open() && self.bridge.clipboard_asks()
    }

    fn read(&self, directory: &Path) -> Result<Option<Clip>, String> {
        if !self.open() {
            return Ok(None);
        }
        self.bridge
            .clipboard_read(directory)
            .map_err(|e| e.to_string())
    }

    fn write(&self, clip: &Clip, count: i64) -> Result<Option<i64>, String> {
        if !self.open() {
            return Ok(None);
        }
        self.bridge
            .clipboard_write(clip, count)
            .map_err(|e| e.to_string())
    }
}

/// The bridge's `count`, labelled with whether the pasteboard is open once the bridge has
/// answered, which can take a while: a count labelled closed after an unlock would pass what was
/// copied right after it off as old.
fn labelled(count: impl FnOnce() -> Option<i64>, open: impl FnOnce() -> bool) -> Count {
    let count = count();
    match (count, open()) {
        (Some(count), true) => Count::Open(count),
        (Some(count), false) => Count::Closed(Some(count)),
        (None, true) => Count::Unknown,
        (None, false) => Count::Closed(None),
    }
}

/// Takes the controller's clipboard channel, which is about to open. The sync ends with the
/// channel, or once `gone` says that the peer is.
pub(crate) fn serve(
    channel: Arc<RTCDataChannel>,
    daemon: Arc<Mutex<HostDaemon>>,
    device: String,
    generation: u64,
    alive: Arc<AtomicBool>,
    mut gone: watch::Receiver<bool>,
) {
    let (bridge, directory) = {
        let daemon = daemon.lock().unwrap();
        (daemon.bridge.clone(), daemon.clipboard_dir.clone())
    };
    if !bridge.syncs_clipboard() {
        return;
    }
    let (frames_tx, frames) = mpsc::channel::<Vec<u8>>(256);
    channel.on_message(Box::new(move |msg| {
        let tx = frames_tx.clone();
        Box::pin(async move {
            let _ = tx.send(msg.data.to_vec()).await;
        })
    }));
    let (closed_tx, closed) = oneshot::channel::<()>();
    let mut closed_tx = Some(closed_tx);
    channel.on_close(Box::new(move || {
        if let Some(tx) = closed_tx.take() {
            let _ = tx.send(());
        }
        Box::pin(async {})
    }));
    let shared = Arc::new(Shared {
        daemon,
        bridge,
        device,
        generation,
        alive,
    });
    let sending = Arc::clone(&channel);
    // An older controller opens the channel without the protocol that queues it apart.
    let window = clipboard::window(channel.protocol());
    channel.on_open(Box::new(move || {
        tokio::spawn(async move {
            // The switch is the controller's: it says so on the channel.
            let (_switch, on) = watch::channel(true);
            let config = Config {
                role: Role::Host,
                dir: directory,
                poll: POLL,
                window,
            };
            let send = move |frame: Vec<u8>| {
                let channel = Arc::clone(&sending);
                async move {
                    let open = || channel.ready_state() == RTCDataChannelState::Open;
                    let queued = || {
                        let channel = Arc::clone(&channel);
                        async move { channel.buffered_amount().await }
                    };
                    clipboard::room(open, queued, window).await
                        && channel.send(&frame.into()).await.is_ok()
                }
            };
            let report = |event| {
                if matches!(event, clipboard::Event::Failed | clipboard::Event::TooBig) {
                    eprintln!("openuu-hostd could not sync what was copied: {event:?}");
                }
            };
            let _running = clipboard::spawn(config, shared, frames, on, send, report);
            tokio::select! {
                _ = gone.wait_for(|gone| *gone) => {}
                _ = closed => {}
            }
        });
        Box::pin(async {})
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn a_count_is_labelled_as_of_when_it_came() {
        // Unlocked while the bridge was asked: what is copied from now on is new.
        let unlocked = Cell::new(false);
        let count = labelled(
            || {
                unlocked.set(true);
                Some(7)
            },
            || unlocked.get(),
        );
        assert_eq!(count, Count::Open(7));
    }
}
