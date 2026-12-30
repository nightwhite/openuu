//! The lossless screen stream beside the video (contract C3): the way the controller agreed to
//! read it, and the "screen" data channel that carries it when that is the way.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use bytes::Bytes;
use openuu_screen::channel::{CHUNK, messages};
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

    /// Takes the "screen" channel that the controller opened. Frames go over it from then on, and
    /// what the controller lacks is asked of the bridge once the channel is open or has drained.
    pub(super) async fn attach(
        self: &Arc<Self>,
        channel: Arc<RTCDataChannel>,
        bridge: Arc<dyn SystemBridge>,
        alive: Arc<AtomicBool>,
    ) {
        self.state.lock().unwrap().channel = Some(Arc::clone(&channel));
        channel.set_buffered_amount_low_threshold(BACKLOG / 2).await;
        let (link, asked_by, asked_while) =
            (Arc::clone(self), Arc::clone(&bridge), Arc::clone(&alive));
        channel.on_open(Box::new(move || {
            ask_for_lacking(&link, &asked_by, &asked_while);
            Box::pin(async {})
        }));
        let (link, asked_by, asked_while) = (Arc::clone(self), bridge, alive);
        channel
            .on_buffered_amount_low(Box::new(move || {
                ask_for_lacking(&link, &asked_by, &asked_while);
                Box::pin(async {})
            }))
            .await;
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

/// Sends one frame of the stream over the channel, counted by `rate` among the pictures of `ssrc`.
/// A frame that cannot go is noted as lacking, so the bridge can send it again once the channel
/// takes messages.
pub(super) async fn send(
    link: Arc<ScreenLink>,
    frame: Vec<u8>,
    telemetry: Arc<MediaTelemetry>,
    rate: Arc<Mutex<RateControl>>,
    ssrc: u32,
) {
    let Some(seq) = openuu_screen::seq_of(&frame) else {
        eprintln!("[openuu-hostd] screen stream: a frame without its number was dropped");
        return;
    };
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
    // No packets of the video's: the reports tell of the loss among those alone.
    rate.lock()
        .unwrap()
        .sent_screen(Instant::now(), ssrc, frame.len(), 0);
    for message in messages(&frame, CHUNK) {
        if channel.send(&Bytes::from(message)).await.is_err() {
            link.lack(seq);
            return;
        }
    }
    telemetry.video_frames.fetch_add(1, Ordering::Relaxed);
    telemetry
        .video_bytes
        .fetch_add(frame.len() as u64, Ordering::Relaxed);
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
