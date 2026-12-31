//! The handshake a controller puts into its offer (contract C1): the host takes it as soon as
//! the peer exists, and the copy that comes over the control channel is answered from that.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use openuu_core::protocol::ControlMessage;
use tokio::sync::watch;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;

use super::{end_peer, now_millis};
use crate::{DaemonError, HostDaemon};

/// Longest value of the offer's line that is read: a handshake is far shorter.
const MOST_BYTES: usize = 8 << 10;

/// How long a peer that took its session from the offer has to come up. No controller gives one
/// attempt longer than 15 s.
const PEER_UP_WAIT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 20 });

/// The handshake the offer carries, when it is one this host can read and it names `device_id`.
pub(super) fn in_offer(sdp: &str, device_id: &str) -> Option<ControlMessage> {
    let line = sdp
        .lines()
        .take_while(|line| !line.starts_with("m="))
        .find_map(|line| line.strip_prefix("a=openuu-handshake:"))?;
    if line.len() > MOST_BYTES {
        return None;
    }
    let json = STANDARD.decode(line.trim()).ok()?;
    let message = serde_json::from_slice::<ControlMessage>(&json).ok()?;
    let named = match &message {
        ControlMessage::Handshake { device_id, .. } => device_id.as_str(),
        _ => return None,
    };
    (named == device_id).then_some(message)
}

/// What became of the handshake taken from the offer. Set once, by the task that takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Taken {
    /// The session took it: the capture runs.
    Session,
    /// The Mac is locked and its lock screen cannot be shown.
    Locked,
    /// It was refused for another reason, and nothing was started.
    Refused,
    /// The peer was no longer the current one when it was to be taken.
    Skipped,
}

/// A handshake taken from the offer, and what came of taking it.
pub(super) struct Early {
    handshake: ControlMessage,
    taken: watch::Sender<Option<Taken>>,
}

impl Early {
    pub(super) fn new(handshake: ControlMessage) -> Arc<Self> {
        Arc::new(Self {
            handshake,
            taken: watch::channel(None).0,
        })
    }

    pub(super) fn finish(&self, taken: Taken) {
        self.taken.send_replace(Some(taken));
    }

    /// Waits until the handshake has been taken, whatever came of it.
    pub(super) async fn over(&self) {
        let _ = self.taken.subscribe().wait_for(Option::is_some).await;
    }

    /// What the copy of the handshake that came over the control channel is answered from. It is
    /// `None` for any other message.
    pub(super) async fn outcome_for(&self, message: &ControlMessage) -> Option<Taken> {
        if message != &self.handshake {
            return None;
        }
        let mut taken = self.taken.subscribe();
        let outcome = taken.wait_for(Option::is_some).await.ok()?;
        *outcome
    }
}

/// The peer that a handshake from its offer is taken for.
pub(super) struct Peer {
    pub(super) daemon: Arc<Mutex<HostDaemon>>,
    pub(super) generation: u64,
    pub(super) alive: Arc<AtomicBool>,
    pub(super) shutdown: watch::Sender<bool>,
    pub(super) pc: Arc<RTCPeerConnection>,
}

/// Takes the handshake of an offer in the background, so that the session starts its capture
/// before the answer is applied. A peer that has not come up by `PEER_UP_WAIT` is given up as a
/// lost peer is, and its session waits out the grace period.
pub(super) fn take_in_background(early: Arc<Early>, peer: Peer) {
    tokio::spawn(async move {
        let (daemon, generation, alive) = (
            Arc::clone(&peer.daemon),
            peer.generation,
            Arc::clone(&peer.alive),
        );
        let taking = Arc::clone(&early);
        let taken = tokio::task::spawn_blocking(move || take(&taking, &daemon, generation, &alive))
            .await
            .unwrap_or_else(|err| {
                eprintln!("[openuu-hostd] taking the handshake of the offer failed: {err}");
                Taken::Refused
            });
        early.finish(taken);
        if taken == Taken::Session {
            tokio::time::sleep(PEER_UP_WAIT).await;
            // One that was up and is interrupted now is given the time of any interrupted peer.
            if matches!(
                peer.pc.connection_state(),
                RTCPeerConnectionState::New | RTCPeerConnectionState::Connecting
            ) {
                end_peer(&peer.daemon, &peer.alive, &peer.shutdown, peer.generation);
            }
        }
    });
}

/// Starts the session with the handshake, unless its peer is no longer the current one.
fn take(early: &Early, daemon: &Mutex<HostDaemon>, generation: u64, alive: &AtomicBool) -> Taken {
    let mut d = daemon.lock().unwrap();
    if !alive.load(Ordering::Acquire) || !d.is_current_peer(generation) {
        return Taken::Skipped;
    }
    let ControlMessage::Handshake {
        device_id,
        platform,
        viewport,
    } = early.handshake.clone()
    else {
        unreachable!("an offer's handshake is always a handshake")
    };
    match d.handle_handshake(device_id, platform, viewport, now_millis(), true) {
        Ok(_) => Taken::Session,
        Err(DaemonError::SessionLocked) => Taken::Locked,
        Err(err) => {
            eprintln!("[openuu-hostd] handle_handshake failed: {err}");
            Taken::Refused
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;
    use serde_json::json;

    fn handshake(device: &str) -> ControlMessage {
        serde_json::from_value(json!({
            "type": "handshake",
            "device_id": device,
            "platform": "mac_os",
            "viewport": {"width": 1920, "height": 1080, "scale": 1, "orientation": "landscape", "virtual_display": false}
        }))
        .unwrap()
    }

    fn line_for(device: &str) -> String {
        let json = serde_json::to_vec(&handshake(device)).unwrap();
        format!("a=openuu-handshake:{}", STANDARD.encode(json))
    }

    /// An offer with one session line after `t=`, or none.
    fn offer_with(line: Option<&str>) -> String {
        let mut sdp = String::from("v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n");
        if let Some(line) = line {
            sdp.push_str(line);
            sdp.push_str("\r\n");
        }
        sdp.push_str("m=video 9 UDP/TLS/RTP/SAVPF 102\r\nc=IN IP4 0.0.0.0\r\na=mid:0\r\n");
        sdp
    }

    #[test]
    fn the_handshake_of_the_device_is_read_from_the_offer() {
        let sdp = offer_with(Some(&line_for("dev-a")));
        assert_eq!(in_offer(&sdp, "dev-a"), Some(handshake("dev-a")));
    }

    #[test]
    fn another_devices_handshake_is_not_taken() {
        let sdp = offer_with(Some(&line_for("dev-b")));
        assert_eq!(in_offer(&sdp, "dev-a"), None);
    }

    #[test]
    fn what_cannot_be_read_is_ignored() {
        assert_eq!(in_offer(&offer_with(None), "dev-a"), None);
        let garbage = "a=openuu-handshake:!!not base64";
        assert_eq!(in_offer(&offer_with(Some(garbage)), "dev-a"), None);
        let other_message = format!(
            "a=openuu-handshake:{}",
            STANDARD.encode(br#"{"type":"screen_restart"}"#)
        );
        assert_eq!(in_offer(&offer_with(Some(&other_message)), "dev-a"), None);
        let oversized = format!("a=openuu-handshake:{}", "A".repeat(MOST_BYTES + 4));
        assert_eq!(in_offer(&offer_with(Some(&oversized)), "dev-a"), None);
    }

    #[test]
    fn a_line_after_the_media_is_not_a_session_handshake() {
        let sdp = format!("{}{}\r\n", offer_with(None), line_for("dev-a"));
        assert_eq!(in_offer(&sdp, "dev-a"), None);
    }

    #[tokio::test]
    async fn the_copy_on_the_channel_is_answered_from_the_offers_copy_once_it_is_taken() {
        let early = Early::new(handshake("dev-a"));
        let waiting = {
            let early = Arc::clone(&early);
            tokio::spawn(async move { early.outcome_for(&handshake("dev-a")).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!waiting.is_finished());
        early.finish(Taken::Session);
        assert_eq!(waiting.await.unwrap(), Some(Taken::Session));
        // Another message is not answered from it.
        assert_eq!(early.outcome_for(&handshake("dev-b")).await, None);
    }
}
