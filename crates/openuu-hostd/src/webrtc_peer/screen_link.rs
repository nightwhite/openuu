//! The lossless screen stream beside the video (contract C3): the way the controller agreed to
//! read it, and the "screen" data channel that carries it when that is the way.

use std::sync::atomic::{AtomicBool, Ordering};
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

/// A frame is not taken while more bytes than this wait for the session's screen task.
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
}

#[derive(Default)]
struct State {
    way: Way,
    channel: Option<Arc<RTCDataChannel>>,
    /// The frames the controller lacks that were not sent, as the first and last of one range.
    lacking: Option<(u32, u32)>,
    /// Bytes of the frames taken for the session's screen task that it has not come to yet.
    waiting: usize,
    /// Frames were refused, and are to be asked for once fewer wait.
    refused: bool,
}

impl State {
    fn lack(&mut self, seq: u32) {
        self.lacking = Some(match self.lacking {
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
        self.state.lock().unwrap().lack(seq);
    }

    /// The screen task has come to a frame of `len` bytes. Returns whether those refused before may be asked for now.
    fn come_to(&self, len: usize) -> bool {
        let mut state = self.state.lock().unwrap();
        state.waiting -= len;
        state.waiting <= BACKLOG / 2 && std::mem::take(&mut state.refused)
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

/// Takes a frame for the session's screen task, which sends the frames in the order they are taken. While more than
/// `BACKLOG` bytes wait, a frame is noted as lacking instead. So are those behind it until it is asked for, or they
/// would overtake it and the controller would ask for the gap as well.
pub(super) fn enqueue(
    link: &ScreenLink,
    frames: &mpsc::UnboundedSender<(u32, Vec<u8>)>,
    frame: Vec<u8>,
) {
    let Some(seq) = openuu_screen::seq_of(&frame) else {
        eprintln!("[openuu-hostd] screen stream: a frame without its number was dropped");
        return;
    };
    let mut state = link.state.lock().unwrap();
    if state.refused || state.waiting > BACKLOG {
        state.lack(seq);
        state.refused = true;
        return;
    }
    state.waiting += frame.len();
    // The task ends only with the session: then nothing waits for these any more.
    let _ = frames.send((seq, frame));
}

/// What the frames of a session count for, as pictures of `ssrc`.
pub(super) struct Counts {
    pub(super) telemetry: Arc<MediaTelemetry>,
    pub(super) rate: Arc<Mutex<RateControl>>,
    pub(super) ssrc: u32,
}

/// Sends the frames of one session over its channel, one after another in the order they were taken, until the
/// session ends.
pub(super) async fn send_frames(
    link: Arc<ScreenLink>,
    mut frames: mpsc::UnboundedReceiver<(u32, Vec<u8>)>,
    bridge: Arc<dyn SystemBridge>,
    alive: Arc<AtomicBool>,
    mut ended: watch::Receiver<bool>,
    counts: Counts,
) {
    loop {
        let (seq, frame) = tokio::select! {
            taken = frames.recv() => match taken {
                Some(taken) => taken,
                None => break,
            },
            _ = ended.wait_for(|done| *done) => break,
        };
        let ask = link.come_to(frame.len());
        if !alive.load(Ordering::Acquire) {
            break;
        }
        if ask {
            ask_for_lacking(&link, &bridge, &alive);
        }
        send_one(&link, seq, frame, &alive, &counts).await;
    }
}

/// Sends one frame, which waits for as long as the channel has no room. A frame that cannot go is noted as lacking, so
/// the bridge can send it again once the channel is open.
async fn send_one(
    link: &ScreenLink,
    seq: u32,
    frame: Vec<u8>,
    alive: &AtomicBool,
    counts: &Counts,
) {
    let channel = link.state.lock().unwrap().channel.clone();
    let Some(channel) = channel.filter(|c| c.ready_state() == RTCDataChannelState::Open) else {
        link.lack(seq);
        return;
    };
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
        counts
            .rate
            .lock()
            .unwrap()
            .sent_screen(Instant::now(), counts.ssrc, len, 0);
        counts
            .telemetry
            .video_bytes
            .fetch_add(len as u64, Ordering::Relaxed);
    }
    counts
        .telemetry
        .video_frames
        .fetch_add(1, Ordering::Relaxed);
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

    /// A frame taken behind a refused one would overtake it, and the controller would ask for the gap as well.
    #[test]
    fn nothing_is_taken_behind_a_refused_frame_until_it_is_asked_for() {
        let link = ScreenLink::default();
        let (frames, mut taken) = mpsc::unbounded_channel();
        let half = BACKLOG / 2;
        let put = |seq: u32| {
            let mut frame = vec![0; half];
            frame[2..6].copy_from_slice(&seq.to_le_bytes());
            enqueue(&link, &frames, frame);
        };
        (1..=4).for_each(put);
        // Three wait, more than there is room for. With two there would be room for the fifth.
        assert!(!link.come_to(half));
        put(5);
        assert!(link.come_to(half));
        assert_eq!(link.take_lacking(), Some((4, 5)));
        put(6);
        let mut order = Vec::new();
        while let Ok((seq, _)) = taken.try_recv() {
            order.push(seq);
        }
        assert_eq!(order, [1, 2, 3, 6]);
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
