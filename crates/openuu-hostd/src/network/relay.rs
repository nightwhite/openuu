//! The connection to the service: who is there, and the way that always works.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::{Sink, SinkExt as _, Stream, StreamExt as _};
use openuu_core::network::{NETWORK_PATH, NetworkClientMessage, NetworkServerMessage};
use openuu_core::service::SERVICE_KEY_HEADER;
use openuu_mesh::Route;
use reqwest::header::HeaderValue;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep, timeout};
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};

use super::udp::stun_servers;
use super::{RelayStatus, Shared};

const CONNECT_LIMIT: Duration = Duration::from_secs(10);
/// The service sends something at least every 20 seconds.
const SILENT: Duration = Duration::from_secs(50);
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(30);
/// Only a connection that lasted this long lets the next attempt start early.
/// Two copies of one device would otherwise replace each other all the time.
const STABLE: Duration = Duration::from_secs(60);
/// Datagrams waiting for the connection, enough for a full window of one TCP
/// connection. More would only add delay.
const QUEUED_DATAGRAMS: usize = 512;
/// Datagrams written at once.
const BATCH: usize = 32;
/// Room for the cards of far more devices than a list can hold.
const MAX_MESSAGE: usize = 1024 * 1024;

/// Which service to use, and what to tell it.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Target {
    pub signal_url: String,
    pub service_key: String,
    /// Peer IDs of the devices this one allows.
    pub roster: Vec<String>,
}

impl Target {
    fn same_service(&self, other: &Self) -> bool {
        self.signal_url == other.signal_url && self.service_key == other.service_key
    }
}

type Targets = watch::Receiver<Option<Target>>;

/// Stay connected as long as there is a target.
pub(super) async fn run(shared: Arc<Shared>, mut targets: Targets) {
    let mut pause = FIRST_PAUSE;
    loop {
        let target = targets.borrow_and_update().clone();
        let Some(target) = target else {
            // With nothing to connect to there is nothing to back off from.
            pause = FIRST_PAUSE;
            shared.relay_ended(RelayStatus::Off);
            if targets.changed().await.is_err() {
                return;
            }
            continue;
        };
        shared.relay_starts();
        let started = Instant::now();
        let status = tokio::select! {
            status = stay_connected(&shared, &target, &mut targets) => Some(status),
            () = shared.reconnect.notified() => None,
        };
        shared.engine.set_relay(None);
        let Some(current) = targets.borrow().clone() else {
            continue;
        };
        shared.relay_ended(status.unwrap_or(RelayStatus::Connecting));
        let at_once = status.is_none() || !current.same_service(&target);
        if at_once || started.elapsed() >= STABLE {
            pause = FIRST_PAUSE;
        }
        if at_once {
            continue;
        }
        tokio::select! {
            () = sleep(pause) => pause = (pause * 2).min(LONGEST_PAUSE),
            // A change of target or service gets a fresh start, not the old
            // target's wait.
            _ = targets.changed() => pause = FIRST_PAUSE,
            () = shared.reconnect.notified() => pause = FIRST_PAUSE,
        }
    }
}

/// Returns what to show until the next attempt succeeds.
async fn stay_connected(
    shared: &Arc<Shared>,
    target: &Target,
    targets: &mut Targets,
) -> RelayStatus {
    let socket = match timeout(CONNECT_LIMIT, connect(target)).await {
        Ok(Ok(socket)) => socket,
        Ok(Err(WsError::Http(response))) => {
            return match response.status().as_u16() {
                401 | 403 => RelayStatus::Unauthorized,
                // An older service, or a proxy that does not pass WebSockets.
                400 | 404 | 426 => RelayStatus::Unsupported,
                _ => RelayStatus::Connecting,
            };
        }
        _ => return RelayStatus::Connecting,
    };
    let local = socket.get_ref().get_ref().local_addr();
    shared.set_relay_address(local.ok().map(|address| address.ip()));
    let (mut sink, mut stream) = socket.split();
    let joined = timeout(CONNECT_LIMIT, join(shared, target, &mut sink, &mut stream));
    let Ok(Some(stun)) = joined.await else {
        return RelayStatus::Connecting;
    };
    let (sender, datagrams) = mpsc::channel(QUEUED_DATAGRAMS);
    shared.engine.set_relay(Some(sender));

    // Reading goes on while writing is held up, and the other way round.
    tokio::select! {
        _ = receive(shared, &mut stream) => {}
        _ = send(target, targets, datagrams, &mut sink) => {}
        () = async {
            shared.set_stun_servers(stun_servers(&stun).await);
            std::future::pending().await
        } => {}
    }
    RelayStatus::Connecting
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn connect(target: &Target) -> Result<Socket, WsError> {
    let mut url = url::Url::parse(&target.signal_url)
        .map_err(|_| WsError::Io(std::io::ErrorKind::InvalidInput.into()))?;
    url.set_path(NETWORK_PATH);
    let mut request = url.as_str().into_client_request()?;
    let mut key = HeaderValue::from_str(&target.service_key)?;
    key.set_sensitive(true);
    request.headers_mut().insert(SERVICE_KEY_HEADER, key);
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
    // No waiting for full packets: single keystrokes travel here.
    let (socket, _) = connect_async_with_config(request, Some(config), true).await?;
    Ok(socket)
}

fn text(message: &NetworkClientMessage) -> Message {
    let json = serde_json::to_string(message).expect("plain data");
    Message::Text(json.into())
}

fn roster(target: &Target) -> Message {
    text(&NetworkClientMessage::Roster {
        peers: target.roster.clone(),
    })
}

type Incoming = Result<Message, WsError>;

/// Prove who this device is. Returns the STUN servers the service recommends.
async fn join(
    shared: &Shared,
    target: &Target,
    sink: &mut (impl Sink<Message> + Unpin),
    stream: &mut (impl Stream<Item = Incoming> + Unpin),
) -> Option<Vec<String>> {
    let challenge = loop {
        match stream.next().await?.ok()? {
            Message::Text(text) => break text,
            Message::Ping(_) | Message::Pong(_) => {}
            _ => return None,
        }
    };
    let Ok(NetworkServerMessage::Challenge { nonce, stun }) = serde_json::from_str(&challenge)
    else {
        return None;
    };
    let nonce = STANDARD.decode(nonce).ok()?.try_into().ok()?;
    let local = shared.local();
    let join = NetworkClientMessage::Join {
        card: local.card.card().clone(),
        proofs: local.prove(&target.service_key, &nonce),
    };
    sink.send(text(&join)).await.ok()?;
    sink.send(roster(target)).await.ok()?;
    Some(stun)
}

async fn receive(
    shared: &Arc<Shared>,
    stream: &mut (impl Stream<Item = Incoming> + Unpin),
) -> Option<()> {
    loop {
        match timeout(SILENT, stream.next()).await.ok()??.ok()? {
            Message::Binary(datagram) => shared
                .engine
                .drive(|network, now| network.receive(now, Route::Relay, &datagram)),
            Message::Text(text) => {
                // A newer service may send messages this version does not know.
                if let Ok(NetworkServerMessage::Peers { cards }) = serde_json::from_str(&text) {
                    shared.introduce(&cards);
                }
            }
            Message::Close(_) => return None,
            _ => {}
        }
    }
}

async fn send(
    target: &Target,
    targets: &mut Targets,
    mut datagrams: mpsc::Receiver<Vec<u8>>,
    sink: &mut (impl Sink<Message> + Unpin),
) -> Option<()> {
    let mut batch = Vec::with_capacity(BATCH);
    loop {
        tokio::select! {
            count = datagrams.recv_many(&mut batch, BATCH) => {
                if count == 0 {
                    return None;
                }
                for datagram in batch.drain(..) {
                    sink.feed(Message::Binary(datagram.into())).await.ok()?;
                }
                sink.flush().await.ok()?;
            }
            changed = targets.changed() => {
                changed.ok()?;
                let current = targets.borrow_and_update().clone()?;
                if !current.same_service(target) {
                    return None;
                }
                sink.send(roster(&current)).await.ok()?;
            }
        }
    }
}
