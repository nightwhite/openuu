//! Puts the viewer's input on the data channels from a task of its own, so that a slow link never
//! stalls the session loop. Of the mouse moves only the newest one waits, and wheel turns add up
//! while the link is full.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use openuu_core::protocol::{ControlMessage, MAX_WHEEL_DELTA, PointerMessage};
use serde::Serialize;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use webrtc::data_channel::RTCDataChannel;

use crate::client::OutboundPacket;

/// About 125 moves a second.
const MOVE_INTERVAL: Duration = Duration::from_millis(8);
/// Unacknowledged pointer bytes, about 10 moves. What an outage swallowed counts until it is
/// acknowledged, and after a timeout SCTP has only one packet's room for anything new.
const POINTER_BUDGET: usize = 700;
/// Control data that has waited this long without progress is not getting through.
const STALLED_AFTER: Duration = Duration::from_secs(1);
const LOOK_INTERVAL: Duration = Duration::from_millis(100);
/// While the pointer is over its budget or the control channel is stalled, something new still
/// goes this often: its acknowledgement shows SCTP what to send again without waiting for the
/// backed-off timer.
const TRICKLE_INTERVAL: Duration = Duration::from_secs(1);
/// What goes then. No host takes it for a message, so all it does is get acknowledged. It is one
/// byte because SCTP sends nothing, on either channel, past data that does not fit its window, and
/// an empty message would read as the channel closing.
const PROBE: &[u8] = b"0";
/// A wheel turn that waited this long is given up: sent late, it would scroll on its own. A slow
/// link that is up makes turns wait a round trip, which this has to stay well above.
const WHEEL_KEPT: Duration = Duration::from_secs(3);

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

/// What the control channel was given and has not heard back about.
#[derive(Default)]
struct Backlog {
    /// Since when none of it has been acknowledged.
    since: Option<Instant>,
    /// Bytes unacknowledged at the last look, and those given to it since.
    bytes: usize,
}

impl Backlog {
    fn give(&mut self, bytes: usize, now: Instant) {
        self.bytes += bytes;
        self.since.get_or_insert(now);
    }

    fn look(&mut self, unacknowledged: usize, now: Instant) {
        if unacknowledged == 0 {
            self.since = None;
        } else if unacknowledged < self.bytes {
            self.since = Some(now);
        }
        self.bytes = unacknowledged;
    }

    fn stalled(&self, now: Instant) -> bool {
        self.since
            .is_some_and(|since| now.duration_since(since) >= STALLED_AFTER)
    }
}

/// Pointer input that has not gone over yet, in the order it is to go.
#[derive(Default)]
struct Waiting {
    /// The move the wheel was turned after.
    aimed: Option<PointerMessage>,
    /// The wheel turns since, each with when it was made. They go as one, added up.
    turns: VecDeque<(Instant, f64, f64)>,
    /// Whether the turns count pixels, which do not add up with lines.
    precise: bool,
    newest: Option<PointerMessage>,
}

impl Waiting {
    fn is_empty(&self) -> bool {
        self.turns.is_empty() && self.newest.is_none()
    }

    /// Drops turns that have waited too long, but not where the pointer is.
    fn give_up_old_turns(&mut self) {
        let old = |turn: &(Instant, f64, f64)| turn.0.elapsed() >= WHEEL_KEPT;
        if !self.turns.front().is_some_and(old) {
            return;
        }
        while self.turns.front().is_some_and(old) {
            self.turns.pop_front();
        }
        if self.turns.is_empty() {
            self.newest = self.newest.take().or(self.aimed.take());
        }
    }

    async fn turn(&mut self, dx: f64, dy: f64, precise: bool, pointer: &impl Channel) {
        self.give_up_old_turns();
        if !self.turns.is_empty() && self.precise != precise {
            self.send(pointer).await;
        }
        self.precise = precise;
        self.aimed = self.newest.take().or(self.aimed.take());
        self.turns.push_back((Instant::now(), dx, dy));
    }

    async fn send(&mut self, pointer: &impl Channel) {
        self.give_up_old_turns();
        let add = |a: f64, b: f64| (a + b).clamp(-MAX_WHEEL_DELTA, MAX_WHEEL_DELTA);
        let precise = self.precise;
        let wheel = (!self.turns.is_empty()).then(|| {
            let (dx, dy) = self
                .turns
                .drain(..)
                .fold((0.0, 0.0), |(x, y), (_, dx, dy)| (add(x, dx), add(y, dy)));
            PointerMessage::Wheel {
                dx,
                dy,
                precise,
                across: None,
            }
        });
        let waiting = [self.aimed.take(), wheel, self.newest.take()];
        for message in waiting.into_iter().flatten() {
            send(pointer, &message).await;
        }
    }
}

/// The session loop's end of the writer. No method waits for the link.
pub(crate) struct InputWriter {
    packets: mpsc::UnboundedSender<OutboundPacket>,
    backlog: Arc<Mutex<Backlog>>,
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
        let backlog = Arc::default();
        let shared = Arc::clone(&backlog);
        let task = tokio::spawn(async move {
            write(queued, control, pointer, shared).await;
            on_failure();
        });
        Self {
            packets,
            backlog,
            task,
        }
    }

    pub(crate) fn control(&self, message: ControlMessage) {
        let _ = self.packets.send(OutboundPacket::Control(message));
    }

    pub(crate) fn pointer(&self, message: PointerMessage) {
        let _ = self.packets.send(OutboundPacket::Pointer(message));
    }

    /// Whether the control channel has had no answer for a while.
    pub(crate) fn stalled(&self) -> bool {
        self.backlog.lock().unwrap().stalled(Instant::now())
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
    backlog: Arc<Mutex<Backlog>>,
) {
    let mut waiting = Waiting::default();
    let mut next_move = Instant::now();
    let mut next_look = next_move;
    // When the pointer channel was last given something by the clock.
    let mut pointer_at = next_move;
    let probe = Bytes::from_static(PROBE);
    loop {
        let unanswered = backlog.lock().unwrap().since.is_some();
        tokio::select! {
            // Take in all that is queued before choosing which move to send.
            biased;
            packet = packets.recv() => match packet {
                None => return,
                Some(OutboundPacket::Pointer(position @ PointerMessage::MouseMove { .. })) => {
                    waiting.newest = Some(position);
                }
                Some(OutboundPacket::Pointer(PointerMessage::Wheel { dx, dy, precise, .. })) => {
                    waiting.turn(dx, dy, precise, &pointer).await;
                    if pointer.buffered().await <= POINTER_BUDGET {
                        waiting.send(&pointer).await;
                    }
                }
                // The session loop hands over the messages that type it.
                #[cfg(any(target_os = "macos", test))]
                Some(OutboundPacket::Unlock(_)) => {}
                Some(OutboundPacket::Control(message)) => {
                    // The move happened first, so a click or key must follow it.
                    waiting.send(&pointer).await;
                    let Ok(bytes) = serde_json::to_vec(&message) else { continue };
                    // Should an outage take both, SCTP gives this one up, and the host's answer to
                    // that restarts the retransmission timer. Otherwise the message waits out a
                    // timer that backed off for as long as the outage lasted.
                    pointer.send(probe.clone()).await;
                    backlog.lock().unwrap().give(bytes.len(), Instant::now());
                    if !control.send(bytes.into()).await {
                        return;
                    }
                }
            },
            _ = tokio::time::sleep_until(next_move), if !waiting.is_empty() => {
                let now = Instant::now();
                next_move = now + MOVE_INTERVAL;
                if pointer.buffered().await <= POINTER_BUDGET {
                    pointer_at = now;
                    waiting.send(&pointer).await;
                } else if now >= pointer_at + TRICKLE_INTERVAL {
                    pointer_at = now;
                    pointer.send(probe.clone()).await;
                }
            }
            _ = tokio::time::sleep_until(next_look), if unanswered => {
                let now = Instant::now();
                next_look = now + LOOK_INTERVAL;
                let unacknowledged = control.buffered().await;
                let stalled = {
                    let mut backlog = backlog.lock().unwrap();
                    backlog.look(unacknowledged, now);
                    backlog.stalled(now)
                };
                if stalled && now >= pointer_at + TRICKLE_INTERVAL {
                    pointer_at = now;
                    pointer.send(probe.clone()).await;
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
            if bytes.as_ref() == PROBE {
                self.sent
                    .lock()
                    .unwrap()
                    .push(format!("{} probe", self.name));
                return true;
            }
            let message: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let kind = message["type"].as_str().unwrap();
            let mut line = format!("{} {kind}", self.name);
            for field in ["x", "dx", "dy"] {
                if let Some(value) = message[field].as_f64() {
                    line.push_str(&format!(" {value}"));
                }
            }
            self.sent.lock().unwrap().push(line);
            true
        }

        async fn buffered(&self) -> usize {
            self.buffered.load(Ordering::Relaxed)
        }
    }

    fn fakes() -> (InputWriter, Fake, Fake, Arc<Mutex<Vec<String>>>) {
        let sent = Arc::default();
        let fake = |name| Fake {
            name,
            sent: Arc::clone(&sent),
            buffered: Arc::default(),
        };
        let (control, pointer) = (fake("control"), fake("pointer"));
        let writer = InputWriter::spawn(control.clone(), pointer.clone(), || {});
        (writer, control, pointer, sent)
    }

    fn writer() -> (InputWriter, Fake, Arc<Mutex<Vec<String>>>) {
        let (writer, _, pointer, sent) = fakes();
        (writer, pointer, sent)
    }

    fn moved(x: u32) -> PointerMessage {
        PointerMessage::MouseMove {
            x: f64::from(x),
            y: 0.0,
        }
    }

    fn wheel(dx: f64, dy: f64, precise: bool) -> PointerMessage {
        PointerMessage::Wheel {
            dx,
            dy,
            precise,
            across: None,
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
            [
                "pointer mouse_move 999",
                "pointer probe",
                "control key_event"
            ]
        );

        for x in 1000..1005 {
            input.pointer(moved(x));
        }
        settle().await;
        assert_eq!(sent.lock().unwrap().len(), 3);
        // The link caught up: one move goes, the newest.
        pointer.buffered.store(0, Ordering::Relaxed);
        settle().await;
        assert_eq!(sent.lock().unwrap()[3..], ["pointer mouse_move 1004"]);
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
        input.pointer(wheel(0.0, 3.0, true));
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
                "pointer wheel 0 3",
                "pointer mouse_move 2",
                "pointer probe",
                "control mouse_button 2",
            ]
        );
    }

    #[tokio::test]
    async fn less_than_a_packet_of_pointer_bytes_waits_for_an_acknowledgement() {
        let (input, pointer, sent) = writer();
        pointer.buffered.store(800, Ordering::Relaxed);
        input.pointer(moved(1));
        settle().await;
        assert!(
            sent.lock().unwrap().is_empty(),
            "{:?}",
            sent.lock().unwrap()
        );
        pointer.buffered.store(600, Ordering::Relaxed);
        settle().await;
        assert_eq!(*sent.lock().unwrap(), ["pointer mouse_move 1"]);
    }

    #[tokio::test]
    async fn something_new_still_goes_about_once_a_second_while_the_link_is_full() {
        let (input, pointer, sent) = writer();
        pointer.buffered.store(1 << 20, Ordering::Relaxed);
        let started = Instant::now();
        for x in 0..44 {
            input.pointer(moved(x));
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let most = started.elapsed().as_secs() as usize;
        let sent = sent.lock().unwrap();
        assert!(
            (1..=most).contains(&sent.len()),
            "{sent:?} in {most} seconds"
        );
        assert!(sent.iter().all(|line| line == "pointer probe"), "{sent:?}");
    }

    #[tokio::test]
    async fn wheel_turns_add_up_while_the_link_is_full() {
        let (input, pointer, sent) = writer();
        pointer.buffered.store(1 << 20, Ordering::Relaxed);
        input.pointer(wheel(1.0, 3.0, true));
        input.pointer(moved(1));
        input.pointer(wheel(1.0, 4.0, true));
        input.pointer(moved(2));
        settle().await;
        assert!(
            sent.lock().unwrap().is_empty(),
            "{:?}",
            sent.lock().unwrap()
        );
        pointer.buffered.store(0, Ordering::Relaxed);
        settle().await;
        assert_eq!(
            *sent.lock().unwrap(),
            [
                "pointer mouse_move 1",
                "pointer wheel 2 7",
                "pointer mouse_move 2",
            ]
        );

        // Never more than the host takes, and pixels do not add up with lines.
        sent.lock().unwrap().clear();
        pointer.buffered.store(1 << 20, Ordering::Relaxed);
        input.pointer(wheel(0.0, 9000.0, true));
        input.pointer(wheel(0.0, 9000.0, true));
        input.pointer(wheel(0.0, -1.0, false));
        settle().await;
        pointer.buffered.store(0, Ordering::Relaxed);
        settle().await;
        assert_eq!(
            *sent.lock().unwrap(),
            ["pointer wheel 0 10000", "pointer wheel 0 -1"]
        );
    }

    #[tokio::test]
    async fn wheel_turns_that_waited_out_a_dead_link_are_not_replayed() {
        let (input, pointer, sent) = writer();
        let too_long = WHEEL_KEPT + Duration::from_millis(100);
        // What went over since the last call, probes aside.
        let went = |sent: &Arc<Mutex<Vec<String>>>| {
            let mut sent = sent.lock().unwrap();
            sent.retain(|line| line != "pointer probe");
            std::mem::take(&mut *sent)
        };
        pointer.buffered.store(1 << 20, Ordering::Relaxed);
        input.pointer(moved(1));
        input.pointer(wheel(0.0, 30.0, true));
        tokio::time::sleep(too_long).await;
        // The link is back: the pointer goes where it was, and nothing scrolls.
        pointer.buffered.store(0, Ordering::Relaxed);
        settle().await;
        assert_eq!(went(&sent), ["pointer mouse_move 1"]);

        // Nor are old turns added to new ones.
        pointer.buffered.store(1 << 20, Ordering::Relaxed);
        input.pointer(wheel(0.0, 30.0, true));
        tokio::time::sleep(too_long).await;
        input.pointer(wheel(0.0, 4.0, true));
        settle().await;
        pointer.buffered.store(0, Ordering::Relaxed);
        settle().await;
        assert_eq!(went(&sent), ["pointer wheel 0 4"]);

        // Each turn waits on its own: scrolling on a slow link loses only what is old.
        pointer.buffered.store(1 << 20, Ordering::Relaxed);
        input.pointer(wheel(0.0, 30.0, true));
        tokio::time::sleep(WHEEL_KEPT * 3 / 5).await;
        input.pointer(wheel(0.0, 4.0, true));
        tokio::time::sleep(WHEEL_KEPT * 3 / 5).await;
        input.pointer(wheel(0.0, 2.0, true));
        settle().await;
        pointer.buffered.store(0, Ordering::Relaxed);
        settle().await;
        assert_eq!(went(&sent), ["pointer wheel 0 6"]);
    }

    #[test]
    fn the_control_channel_is_stalled_only_without_progress() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut backlog = Backlog::default();
        assert!(!backlog.stalled(at(5000)), "nothing was sent");

        backlog.give(80, at(0));
        backlog.look(80, at(100));
        assert!(!backlog.stalled(at(900)));
        assert!(backlog.stalled(at(1000)));
        // Something got through, even though more was given to it meanwhile.
        backlog.give(80, at(1000));
        backlog.look(100, at(1100));
        assert!(!backlog.stalled(at(2000)));
        assert!(backlog.stalled(at(2100)));
        backlog.look(0, at(2200));
        assert!(!backlog.stalled(at(9000)));
        // The wait is counted anew from the next send.
        backlog.give(80, at(9000));
        assert!(!backlog.stalled(at(9900)));
    }

    #[tokio::test]
    async fn an_unanswered_control_channel_stalls_and_is_probed() {
        let (input, control, _pointer, sent) = fakes();
        control.buffered.store(1000, Ordering::Relaxed);
        input.control(key());
        settle().await;
        assert!(!input.stalled());
        // Something that can be given up goes ahead of the message, and again while it waits.
        assert_eq!(
            *sent.lock().unwrap(),
            ["pointer probe", "control key_event"]
        );
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(input.stalled());
        assert_eq!(sent.lock().unwrap()[2..], ["pointer probe"]);
        // It answers again.
        control.buffered.store(0, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(!input.stalled());
        // A host takes the probe for nothing it knows, and leaves it at that.
        assert!(PointerMessage::decode_checked(PROBE).is_err());
    }
}
