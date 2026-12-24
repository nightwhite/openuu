//! The running network: one lock around the state machine, the sockets it sends
//! through, and TCP connections as ordinary async streams.

use std::collections::HashMap;
use std::future::poll_fn;
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, ready};
use std::time::{Duration, Instant};

use openuu_mesh::model::X25519Pubkey;
use openuu_mesh::network::{ConnectionRequest, Transmit};
use openuu_mesh::stack::ConnectionId;
use openuu_mesh::{MeshIp, Network, Route};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{Notify, mpsc};

pub(super) struct Engine {
    inner: Mutex<Inner>,
    /// Something is due earlier than the timer expects.
    sooner: Notify,
    requests: mpsc::UnboundedSender<ConnectionRequest>,
}

struct Inner {
    network: Network,
    sockets: HashMap<SocketAddr, Arc<UdpSocket>>,
    relay: Option<mpsc::Sender<Vec<u8>>>,
    deadline: Option<Instant>,
}

impl Inner {
    /// A datagram that cannot leave right now is dropped, as on any network.
    /// TCP inside the tunnel repeats what matters and slows down.
    fn send(&self, transmit: Transmit) {
        match transmit.route {
            Route::Relay => {
                if let Some(relay) = &self.relay {
                    let _ = relay.try_send(transmit.bytes);
                }
            }
            Route::Direct { local, remote } => {
                if let Some(socket) = self.sockets.get(&local) {
                    let _ = socket.send_to(&transmit.bytes, remote);
                }
            }
        }
    }
}

impl Engine {
    /// Also returns the connections that other devices ask for.
    pub fn new(
        secret: [u8; 32],
        address: MeshIp,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<ConnectionRequest>) {
        let (requests, incoming) = mpsc::unbounded_channel();
        let engine = Self {
            inner: Mutex::new(Inner {
                network: Network::new(secret, address, rand::random(), Instant::now()),
                sockets: HashMap::new(),
                relay: None,
                deadline: None,
            }),
            sooner: Notify::new(),
            requests,
        };
        (Arc::new(engine), incoming)
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap()
    }

    /// Change something, then send whatever follows from it.
    pub fn drive<T>(&self, act: impl FnOnce(&mut Network, Instant) -> T) -> T {
        let mut inner = self.lock();
        let now = Instant::now();
        let result = act(&mut inner.network, now);
        while let Some(request) = inner.network.next_request() {
            let _ = self.requests.send(request);
        }
        for transmit in inner.network.poll(now) {
            inner.send(transmit);
        }
        let deadline = inner.network.deadline(now);
        if deadline.is_some_and(|next| inner.deadline.is_none_or(|planned| next < planned)) {
            self.sooner.notify_one();
        }
        inner.deadline = deadline;
        result
    }

    /// Does what is due when nothing else happens. Never returns.
    pub async fn run_timer(&self) {
        loop {
            let deadline = self.lock().deadline;
            let due = async {
                match deadline {
                    // Even an overdue deadline must not turn into a busy loop.
                    Some(at) => {
                        let soonest = Instant::now() + Duration::from_millis(1);
                        tokio::time::sleep_until(at.max(soonest).into()).await;
                    }
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = due => self.drive(|_, _| ()),
                () = self.sooner.notified() => {}
            }
        }
    }

    pub fn set_relay(&self, relay: Option<mpsc::Sender<Vec<u8>>>) {
        self.lock().relay = relay;
    }

    /// Replace the UDP sockets. `announced` is where peers may reach them.
    pub fn set_sockets(
        &self,
        sockets: HashMap<SocketAddr, Arc<UdpSocket>>,
        announced: Vec<SocketAddr>,
    ) {
        let mut open: Vec<SocketAddr> = sockets.keys().copied().collect();
        open.sort_unstable();
        self.lock().sockets = sockets;
        self.drive(|network, now| network.set_addresses(now, open, announced));
    }

    /// Waits as long as it takes. Callers add their own limit.
    pub async fn connect(
        self: &Arc<Self>,
        peer: &X25519Pubkey,
        port: u16,
    ) -> io::Result<NetworkStream> {
        let id = self.drive(|network, _| network.connect(peer, port))?;
        let stream = NetworkStream {
            engine: Arc::clone(self),
            id,
        };
        poll_fn(|cx| self.drive(|network, _| network.poll_open(id, cx))).await?;
        Ok(stream)
    }

    /// Let a connection in, unless it has ended or lost its permission since.
    pub fn accept(self: &Arc<Self>, id: ConnectionId) -> Option<NetworkStream> {
        self.drive(|network, now| network.accept(now, id))
            .then(|| NetworkStream {
                engine: Arc::clone(self),
                id,
            })
    }

    pub fn refuse(&self, id: ConnectionId) {
        self.drive(|network, now| network.refuse(now, id));
    }
}

/// A TCP connection to another device. Dropping it before both directions have
/// finished resets it.
pub(super) struct NetworkStream {
    engine: Arc<Engine>,
    id: ConnectionId,
}

impl AsyncRead for NetworkStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let unfilled = buf.initialize_unfilled();
        let read = ready!(
            self.engine
                .drive(|network, _| network.poll_read(self.id, cx, unfilled))
        )?;
        buf.advance(read);
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for NetworkStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.engine
            .drive(|network, _| network.poll_write(self.id, cx, data))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.engine.drive(|network, _| network.shutdown(self.id));
        Poll::Ready(Ok(()))
    }
}

impl Drop for NetworkStream {
    fn drop(&mut self) {
        self.engine.drive(|network, _| network.release(self.id));
    }
}
