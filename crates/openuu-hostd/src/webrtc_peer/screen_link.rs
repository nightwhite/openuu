//! The lossless screen stream beside the video (contract C3): the way the controller agreed to
//! read it, and the "screen" data channel that carries it when that is the way.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use bytes::Bytes;
use openuu_screen::channel::{CHUNK, messages};
use tokio::sync::{mpsc, watch};
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;

use super::MediaTelemetry;
use crate::SystemBridge;
use crate::rate_control::RateControl;

/// Bytes not yet on their way on the channel beyond which a frame is not sent.
pub(super) const BACKLOG: usize = 1 << 20;

/// How the controller reads the screen stream.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Way {
    /// Not at all: the controller shows video only.
    #[default]
    Video,
    /// Over the video track, as the RTP packets of the picture.
    Track,
    /// Over the "screen" data channel.
    Channel,
}

impl Way {
    /// The exchange the host answers with for this way, when it reads the stream at all.
    pub(super) fn answer(self) -> Option<u8> {
        match self {
            Way::Video => None,
            Way::Track => Some(openuu_screen::EXCHANGE),
            Way::Channel => Some(openuu_screen::CHANNEL_EXCHANGE),
        }
    }
}

/// The way that a controller naming `version` reads the stream. A version newer than this host
/// knows is read over the channel, the newest way there is.
pub(super) fn way_for(version: u8) -> Way {
    if version >= openuu_screen::CHANNEL_EXCHANGE {
        Way::Channel
    } else if version >= openuu_screen::EXCHANGE {
        Way::Track
    } else {
        Way::Video
    }
}

#[derive(Default)]
pub(super) struct ScreenLink {
    state: Mutex<State>,
    /// Held while the messages of one frame go out. The controller puts only a few frames together at a time, so the
    /// messages of many must not come mixed.
    sending: tokio::sync::Mutex<()>,
    /// Bytes of the frames taken for the session's screen task that are not on their way yet.
    waiting: AtomicUsize,
}

#[derive(Default)]
struct State {
    way: Way,
    channel: Option<Arc<RTCDataChannel>>,
    /// The frames the controller lacks that were not sent, as the first and last of one range.
    lacking: Option<(u32, u32)>,
}

impl ScreenLink {
    pub(super) fn way(&self) -> Way {
        self.state.lock().unwrap().way
    }

    /// Takes the way that a controller naming `version` reads the stream, and returns it.
    pub(super) fn agree(&self, version: u8) -> Way {
        let way = way_for(version);
        self.state.lock().unwrap().way = way;
        way
    }

    /// Takes the "screen" channel that the controller opened. Frames go over it from then on, and what the
    /// controller lacks is asked of the bridge once the channel is open.
    pub(super) async fn attach(
        self: &Arc<Self>,
        channel: Arc<RTCDataChannel>,
        bridge: Arc<dyn SystemBridge>,
        alive: Arc<AtomicBool>,
    ) {
        self.state.lock().unwrap().channel = Some(Arc::clone(&channel));
        // The channel keeps its handlers: a strong link in one would keep the link and the channel alive for ever.
        let link = Arc::downgrade(self);
        channel.on_open(Box::new(move || {
            if let Some(link) = link.upgrade() {
                ask_for_lacking(&link, &bridge, &alive);
            }
            Box::pin(async {})
        }));
    }

    /// Notes that the controller lacks the frame numbered `seq`, which was not sent.
    pub(super) fn lack(&self, seq: u32) {
        let mut state = self.state.lock().unwrap();
        state.lacking = Some(match state.lacking {
            None => (seq, seq),
            Some((first, last)) => (
                if openuu_screen::later(first, seq) {
                    seq
                } else {
                    first
                },
                if openuu_screen::later(seq, last) {
                    seq
                } else {
                    last
                },
            ),
        });
    }

    pub(super) fn take_lacking(&self) -> Option<(u32, u32)> {
        self.state.lock().unwrap().lacking.take()
    }
}

/// Asks the bridge to send again what the controller lacks, while the peer it is for is there.
fn ask_for_lacking(link: &ScreenLink, bridge: &Arc<dyn SystemBridge>, alive: &AtomicBool) {
    if !alive.load(Ordering::Acquire) {
        return;
    }
    let Some((first, last)) = link.take_lacking() else {
        return;
    };
    let bridge = Arc::clone(bridge);
    tokio::task::spawn_blocking(move || {
        if let Err(err) = bridge.screen_resend(first, last) {
            eprintln!("[openuu-hostd] screen stream: {err}");
        }
    });
}

/// Takes a frame for the session's screen task, which sends the frames in the order they are taken. A frame that is
/// taken while more than `BACKLOG` bytes wait is noted as lacking instead.
pub(super) fn enqueue(
    link: &ScreenLink,
    frames: &mpsc::UnboundedSender<(u32, Vec<u8>)>,
    frame: Vec<u8>,
) {
    let Some(seq) = openuu_screen::seq_of(&frame) else {
        eprintln!("[openuu-hostd] screen stream: a frame without its number was dropped");
        return;
    };
    if link.waiting.load(Ordering::SeqCst) > BACKLOG {
        link.lack(seq);
        return;
    }
    let len = frame.len();
    link.waiting.fetch_add(len, Ordering::SeqCst);
    if frames.send((seq, frame)).is_err() {
        // The session's task has ended, so the session has too.
        link.waiting.fetch_sub(len, Ordering::SeqCst);
    }
}

/// Sends the frames of one session over its channel, one after another in the order they were taken, until the
/// session ends.
pub(super) async fn send_frames(
    link: Arc<ScreenLink>,
    mut frames: mpsc::UnboundedReceiver<(u32, Vec<u8>)>,
    alive: Arc<AtomicBool>,
    mut ended: watch::Receiver<bool>,
    telemetry: Arc<MediaTelemetry>,
    rate: Arc<Mutex<RateControl>>,
    ssrc: u32,
) {
    loop {
        let (seq, frame) = tokio::select! {
            taken = frames.recv() => match taken {
                Some(taken) => taken,
                None => break,
            },
            _ = ended.wait_for(|done| *done) => break,
        };
        link.waiting.fetch_sub(frame.len(), Ordering::SeqCst);
        if !alive.load(Ordering::Acquire) {
            break;
        }
        send_one(&link, seq, frame, &alive, &telemetry, &rate, ssrc).await;
    }
}

/// Sends one frame, counted by `rate` among the pictures of `ssrc`. A frame that cannot go is noted as lacking, so the
/// bridge can send it again once the channel takes messages.
async fn send_one(
    link: &ScreenLink,
    seq: u32,
    frame: Vec<u8>,
    alive: &AtomicBool,
    telemetry: &MediaTelemetry,
    rate: &Mutex<RateControl>,
    ssrc: u32,
) {
    let channel = link.state.lock().unwrap().channel.clone();
    let Some(channel) = channel else {
        link.lack(seq);
        return;
    };
    let _sending = link.sending.lock().await;
    if channel.ready_state() != RTCDataChannelState::Open
        || channel.buffered_amount().await > BACKLOG
    {
        link.lack(seq);
        return;
    }
    for message in messages(&frame, CHUNK) {
        // Checked before each chunk, so nothing goes out once the session has ended.
        if !alive.load(Ordering::Acquire) {
            return;
        }
        let len = message.len();
        if channel.send(&Bytes::from(message)).await.is_err() {
            link.lack(seq);
            return;
        }
        // Counted as it goes: a large frame takes seconds on a slow link, and all that time the video is not to give
        // way. No packets of the video's: the reports tell of the loss among those alone.
        rate.lock()
            .unwrap()
            .sent_screen(Instant::now(), ssrc, len, 0);
        telemetry
            .video_bytes
            .fetch_add(len as u64, Ordering::Relaxed);
    }
    telemetry.video_frames.fetch_add(1, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_way_is_the_one_the_version_names() {
        assert_eq!(way_for(0), Way::Video);
        assert_eq!(way_for(1), Way::Video);
        assert_eq!(way_for(openuu_screen::EXCHANGE), Way::Track);
        assert_eq!(way_for(openuu_screen::CHANNEL_EXCHANGE), Way::Channel);
        // A version from the future is answered with the newest exchange this host speaks.
        assert_eq!(way_for(u8::MAX), Way::Channel);
    }

    #[test]
    fn what_the_controller_lacks_is_asked_for_as_one_range() {
        let link = ScreenLink::default();
        assert_eq!(link.take_lacking(), None);
        link.lack(5);
        link.lack(6);
        link.lack(9);
        assert_eq!(link.take_lacking(), Some((5, 9)));
        assert_eq!(link.take_lacking(), None);
    }
}
