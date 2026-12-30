//! The controller's end of the clipboard sync, on the channel it opens to a Mac.

use openuu_core::clipboard::{self, Config, Event, Pasteboard, Role, Running};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;

/// Looking is one short round trip to the pasteboard.
const POLL: Duration = Duration::from_millis(400);

/// Syncs `pasteboard` with the other computer over `channel` until the guard drops.
pub(crate) fn serve(
    channel: &Arc<RTCDataChannel>,
    pasteboard: Arc<dyn Pasteboard>,
    dir: PathBuf,
    switch: watch::Receiver<bool>,
    events: impl FnMut(Event) + Send + 'static,
) -> Running {
    let (frames_tx, frames) = mpsc::channel::<Vec<u8>>(256);
    channel.on_message(Box::new(move |message| {
        let tx = frames_tx.clone();
        Box::pin(async move {
            let _ = tx.send(message.data.to_vec()).await;
        })
    }));
    let sending = Arc::clone(channel);
    let window = clipboard::window(channel.protocol());
    let send = move |frame: Vec<u8>| {
        let channel = Arc::clone(&sending);
        async move {
            let open = || channel.ready_state() == RTCDataChannelState::Open;
            let queued = || {
                let channel = Arc::clone(&channel);
                async move { channel.buffered_amount().await }
            };
            clipboard::room(open, queued, window).await && channel.send(&frame.into()).await.is_ok()
        }
    };
    let config = Config {
        role: Role::Controller,
        dir,
        poll: POLL,
        window,
    };
    clipboard::spawn(config, pasteboard, frames, switch, send, events)
}

/// The pasteboard of this computer, where the sync can use it.
pub(crate) fn system_pasteboard() -> Option<Arc<dyn Pasteboard>> {
    #[cfg(target_os = "macos")]
    return Some(Arc::new(mac::Pasted));
    #[cfg(not(target_os = "macos"))]
    None
}

#[cfg(target_os = "macos")]
mod mac {
    use crate::mac_ffi;
    use openuu_core::clipboard::{Clip, Count, Pasteboard};
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    /// The general pasteboard, read and written by the app's native module.
    pub(super) struct Pasted;

    impl Pasteboard for Pasted {
        fn change_count(&self) -> Count {
            // SAFETY: takes nothing and gives back a number.
            match unsafe { mac_ffi::openuu_mac_clipboard_count() } {
                // macOS is busy with it, as while it asks whether this app may paste.
                ..0 => Count::Unknown,
                count => Count::Open(count),
            }
        }

        fn asks(&self) -> bool {
            // SAFETY: takes nothing and gives back a flag.
            unsafe { mac_ffi::openuu_mac_clipboard_asks() }
        }

        fn read(&self, directory: &Path) -> Result<Option<Clip>, String> {
            let directory =
                CString::new(directory.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
            // SAFETY: a C string in; out, one of the module's that is freed below, or null.
            let json = unsafe { mac_ffi::openuu_mac_clipboard_read(directory.as_ptr()) };
            if json.is_null() {
                return Err("the pasteboard could not be read".into());
            }
            // SAFETY: just checked to be there.
            let clip = serde_json::from_slice(unsafe { CStr::from_ptr(json) }.to_bytes());
            unsafe { mac_ffi::openuu_mac_string_free(json) };
            clip.map_err(|e| e.to_string())
        }

        fn write(&self, clip: &Clip, count: i64) -> Result<Option<i64>, String> {
            let json = serde_json::to_vec(clip).map_err(|e| e.to_string())?;
            let json = CString::new(json).map_err(|e| e.to_string())?;
            // SAFETY: a C string in, a number out.
            match unsafe { mac_ffi::openuu_mac_clipboard_write(json.as_ptr(), count) } {
                -1 => Err("the pasteboard would not take it".into()),
                0 => Ok(None),
                written => Ok(Some(written)),
            }
        }
    }
}

/// What the window is told.
pub(crate) fn told(event: Event) -> Value {
    match event {
        Event::Available => json!({"state": "available"}),
        Event::Sending { done, total } => json!({"state": "sending", "done": done, "total": total}),
        Event::Receiving { done, total } => {
            json!({"state": "receiving", "done": done, "total": total})
        }
        Event::Done { sending } => json!({"state": "done", "sending": sending}),
        Event::Idle => json!({"state": "idle"}),
        Event::Waiting => json!({"state": "waiting"}),
        Event::TooBig => json!({"state": "too_big"}),
        Event::Failed => json!({"state": "failed"}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openuu_core::clipboard::{Clip, Count, Rep};
    use std::path::Path;
    use std::sync::Mutex;
    use webrtc::api::APIBuilder;
    use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
    use webrtc::peer_connection::RTCPeerConnection;

    /// A pasteboard holding one text.
    #[derive(Default)]
    struct Board(Mutex<(i64, String)>);

    impl Board {
        fn copy(&self, text: &str) {
            let mut board = self.0.lock().unwrap();
            *board = (board.0 + 1, text.into());
        }
        fn text(&self) -> String {
            self.0.lock().unwrap().1.clone()
        }
    }

    impl Pasteboard for Board {
        fn change_count(&self) -> Count {
            Count::Open(self.0.lock().unwrap().0)
        }
        fn asks(&self) -> bool {
            false
        }
        fn read(&self, dir: &Path) -> Result<Option<Clip>, String> {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            let path = dir.join("0");
            std::fs::write(&path, self.text()).map_err(|e| e.to_string())?;
            let reps = vec![Rep {
                uti: "public.utf8-plain-text".into(),
                path,
            }];
            Ok(Some(Clip {
                reps,
                ..Clip::default()
            }))
        }
        fn write(&self, clip: &Clip, count: i64) -> Result<Option<i64>, String> {
            let text = std::fs::read_to_string(&clip.reps[0].path).map_err(|e| e.to_string())?;
            let mut board = self.0.lock().unwrap();
            if board.0 != count {
                return Ok(None);
            }
            *board = (count + 1, text);
            Ok(Some(board.0))
        }
    }

    async fn connect(offering: &RTCPeerConnection, answering: &RTCPeerConnection) {
        let offer = offering.create_offer(None).await.unwrap();
        let mut gathered = offering.gathering_complete_promise().await;
        offering.set_local_description(offer).await.unwrap();
        gathered.recv().await;
        answering
            .set_remote_description(offering.local_description().await.unwrap())
            .await
            .unwrap();
        let answer = answering.create_answer(None).await.unwrap();
        let mut gathered = answering.gathering_complete_promise().await;
        answering.set_local_description(answer).await.unwrap();
        gathered.recv().await;
        offering
            .set_remote_description(answering.local_description().await.unwrap())
            .await
            .unwrap();
    }

    async fn until(done: impl Fn() -> bool, what: &str) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect(what);
    }

    #[tokio::test]
    async fn what_is_copied_travels_over_the_channel_both_ways() {
        let api = APIBuilder::new().build();
        let viewer = api.new_peer_connection(Default::default()).await.unwrap();
        let mac = api.new_peer_connection(Default::default()).await.unwrap();
        let (theirs, ours) = (Arc::new(Board::default()), Arc::new(Board::default()));
        let root = std::env::temp_dir().join(format!("openuu-clip-{}", uuid::Uuid::new_v4()));

        let init = RTCDataChannelInit {
            protocol: Some(clipboard::PROTOCOL.to_owned()),
            ..Default::default()
        };
        let channel = viewer
            .create_data_channel(clipboard::CHANNEL, Some(init))
            .await
            .unwrap();
        let (_switch, on) = watch::channel(true);
        let events = Arc::new(Mutex::new(Vec::new()));
        let told = Arc::clone(&events);
        let _running = serve(
            &channel,
            ours.clone(),
            root.join("here"),
            on,
            move |event| {
                told.lock().unwrap().push(event);
            },
        );

        // The Mac's end, as the host runs it.
        let (board, dir) = (theirs.clone(), root.join("there"));
        mac.on_data_channel(Box::new(move |channel| {
            let (board, dir) = (board.clone(), dir.clone());
            let (frames_tx, frames) = mpsc::channel::<Vec<u8>>(64);
            channel.on_message(Box::new(move |message| {
                let tx = frames_tx.clone();
                Box::pin(async move {
                    let _ = tx.send(message.data.to_vec()).await;
                })
            }));
            let sending = Arc::clone(&channel);
            let window = clipboard::window(channel.protocol());
            channel.on_open(Box::new(move || {
                let (_switch, on) = watch::channel(true);
                let config = Config {
                    role: Role::Host,
                    dir,
                    poll: Duration::from_millis(10),
                    window,
                };
                let send = move |frame: Vec<u8>| {
                    let channel = Arc::clone(&sending);
                    async move { channel.send(&frame.into()).await.is_ok() }
                };
                tokio::spawn(clipboard::sync(config, board, frames, on, send, |_| {}));
                Box::pin(async {})
            }));
            Box::pin(async {})
        }));
        connect(&viewer, &mac).await;

        until(
            || events.lock().unwrap().contains(&Event::Available),
            "no hello",
        )
        .await;
        theirs.copy("from the Mac");
        until(|| ours.text() == "from the Mac", "nothing arrived here").await;
        ours.copy("from this side");
        until(
            || theirs.text() == "from this side",
            "nothing arrived there",
        )
        .await;

        viewer.close().await.unwrap();
        mac.close().await.unwrap();
        let _ = std::fs::remove_dir_all(root);
    }
}
