//! Puts the viewer's input on the data channels from a task of its own, so that a slow link never
//! stalls the session loop. Of the mouse moves only the newest one waits.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use openuu_core::protocol::{ControlMessage, PointerMessage};
use serde::Serialize;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use webrtc::data_channel::RTCDataChannel;

use crate::client::OutboundPacket;

/// About 125 moves a second.
const MOVE_INTERVAL: Duration = Duration::from_millis(8);
/// Unacknowledged pointer bytes, about 30 moves: 60 a second still pass on a 500 ms round trip,
/// and a stalled link has no more than these to replay.
const POINTER_BUDGET: usize = 2 * 1024;

/// A data channel, or a recorder in tests.
pub(crate) trait Channel: Send + Sync + 'static {
    fn send(&self, bytes: Bytes) -> impl Future<Output = bool> + Send;
    fn buffered(&self) -> impl Future<Output = usize> + Send;
}

impl Channel for Arc<RTCDataChannel> {
    async fn send(&self, bytes: Bytes) -> bool {
        RTCDataChannel::send(self, &bytes).await.is_ok()
    }

    async fn buffered(&self) -> usize {
        self.buffered_amount().await
    }
}

/// The session loop's end of the writer. Neither method waits for the link.
pub(crate) struct InputWriter {
    packets: mpsc::UnboundedSender<OutboundPacket>,
    task: JoinHandle<()>,
}

impl InputWriter {
    /// `on_failure` runs when a reliable send fails.
    pub(crate) fn spawn(
        control: impl Channel,
        pointer: impl Channel,
        on_failure: impl FnOnce() + Send + 'static,
    ) -> Self {
        let (packets, queued) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            write(queued, control, pointer).await;
            on_failure();
        });
        Self { packets, task }
    }

    pub(crate) fn control(&self, message: ControlMessage) {
        let _ = self.packets.send(OutboundPacket::Control(message));
    }

    pub(crate) fn pointer(&self, message: PointerMessage) {
        let _ = self.packets.send(OutboundPacket::Pointer(message));
    }
}

impl Drop for InputWriter {
    // A send into a dead link never returns by itself.
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn write(
    mut packets: mpsc::UnboundedReceiver<OutboundPacket>,
    control: impl Channel,
    pointer: impl Channel,
) {
    let mut newest = None;
    let mut next_move = Instant::now();
    loop {
        tokio::select! {
            // Take in all that is queued before choosing which move to send.
            biased;
            packet = packets.recv() => match packet {
                None => return,
                Some(OutboundPacket::Pointer(position @ PointerMessage::MouseMove { .. })) => {
                    newest = Some(position);
                }
                Some(packet) => {
                    // The move happened first, so a click, key or scroll must follow it.
                    if let Some(position) = newest.take() {
                        send(&pointer, &position).await;
                    }
                    match packet {
                        OutboundPacket::Control(message) => {
                            if !send(&control, &message).await {
                                return;
                            }
                        }
                        OutboundPacket::Pointer(message) => {
                            send(&pointer, &message).await;
                        }
                    }
                }
            },
            _ = tokio::time::sleep_until(next_move), if newest.is_some() => {
                next_move = Instant::now() + MOVE_INTERVAL;
                if pointer.buffered().await <= POINTER_BUDGET
                    && let Some(position) = newest.take()
                {
                    send(&pointer, &position).await;
                }
            }
        }
    }
}

async fn send(channel: &impl Channel, message: &(impl Serialize + Sync)) -> bool {
    match serde_json::to_vec(message) {
        Ok(bytes) => channel.send(bytes.into()).await,
        Err(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use openuu_core::protocol::{KeyAction, MouseButtonKind};

    use super::*;

    /// Records what each channel was given, in the order it was given.
    #[derive(Clone)]
    struct Fake {
        name: &'static str,
        sent: Arc<Mutex<Vec<String>>>,
        buffered: Arc<AtomicUsize>,
    }

    impl Channel for Fake {
        async fn send(&self, bytes: Bytes) -> bool {
            let message: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let kind = message["type"].as_str().unwrap();
            let line = match message["x"].as_f64() {
                Some(x) => format!("{} {kind} {x}", self.name),
                None => format!("{} {kind}", self.name),
            };
            self.sent.lock().unwrap().push(line);
            true
        }

        async fn buffered(&self) -> usize {
            self.buffered.load(Ordering::Relaxed)
        }
    }

    fn writer() -> (InputWriter, Fake, Arc<Mutex<Vec<String>>>) {
        let sent = Arc::default();
        let fake = |name| Fake {
            name,
            sent: Arc::clone(&sent),
            buffered: Arc::default(),
        };
        let pointer = fake("pointer");
        let writer = InputWriter::spawn(fake("control"), pointer.clone(), || {});
        (writer, pointer, sent)
    }

    fn moved(x: u32) -> PointerMessage {
        PointerMessage::MouseMove {
            x: f64::from(x),
            y: 0.0,
        }
    }

    fn key() -> ControlMessage {
        ControlMessage::KeyEvent {
            key_code: 0,
            modifiers: 0,
            action: KeyAction::Down,
            text: None,
        }
    }

    async fn settle() {
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    #[tokio::test]
    async fn a_stalled_link_holds_only_the_newest_move_and_sends_it_before_a_key() {
        let (input, pointer, sent) = writer();
        pointer.buffered.store(1 << 20, Ordering::Relaxed);
        for x in 0..1000 {
            input.pointer(moved(x));
        }
        settle().await;
        assert!(sent.lock().unwrap().is_empty(), "moves piled up");

        input.control(key());
        settle().await;
        assert_eq!(
            *sent.lock().unwrap(),
            ["pointer mouse_move 999", "control key_event"]
        );

        for x in 1000..1005 {
            input.pointer(moved(x));
        }
        settle().await;
        assert_eq!(sent.lock().unwrap().len(), 2);
        // The link caught up: one move goes, the newest.
        pointer.buffered.store(0, Ordering::Relaxed);
        settle().await;
        assert_eq!(sent.lock().unwrap()[2..], ["pointer mouse_move 1004"]);
    }

    #[tokio::test]
    async fn moves_are_capped_near_125_a_second_and_the_last_one_arrives() {
        let (input, _pointer, sent) = writer();
        let started = Instant::now();
        for x in 0..100 {
            input.pointer(moved(x));
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        settle().await;
        let most = started.elapsed().as_millis() / 8 + 2;
        let sent = sent.lock().unwrap();
        assert!(sent.len() > 2, "{sent:?}");
        assert!((sent.len() as u128) <= most, "{} moves, {most}", sent.len());
        assert_eq!(sent.last().unwrap(), "pointer mouse_move 99");
    }

    #[tokio::test]
    async fn scrolls_and_clicks_follow_the_move_before_them() {
        let (input, pointer, sent) = writer();
        pointer.buffered.store(1 << 20, Ordering::Relaxed);
        input.pointer(moved(1));
        input.pointer(PointerMessage::Wheel {
            dx: 0.0,
            dy: 3.0,
            precise: true,
        });
        input.pointer(moved(2));
        input.control(ControlMessage::MouseButton {
            x: 2.0,
            y: 0.0,
            button: MouseButtonKind::Left,
            action: KeyAction::Down,
            clicks: None,
        });
        settle().await;
        assert_eq!(
            *sent.lock().unwrap(),
            [
                "pointer mouse_move 1",
                "pointer wheel",
                "pointer mouse_move 2",
                "control mouse_button 2",
            ]
        );
    }
}
