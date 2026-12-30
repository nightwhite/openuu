#[cfg(test)]
mod refresh_test;
#[cfg(test)]
mod relay_conn_test;

// client implements the API for a TURN client
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use async_trait::async_trait;
use stun::agent::*;
use stun::attributes::*;
use stun::error_code::*;
use stun::fingerprint::*;
use stun::integrity::*;
use stun::message::*;
use stun::textattrs::*;
use tokio::sync::{mpsc, Mutex};
use tokio::time::{Duration, Instant};
use util::Conn;

use super::binding::*;
use super::periodic_timer::*;
use super::permission::*;
use super::transaction::*;
use crate::{proto, Error};

const PERM_REFRESH_INTERVAL: Duration = Duration::from_secs(120);
const MAX_RETRY_ATTEMPTS: u16 = 3;
/// A refresh of the allocation that failed is tried again this soon. The server deletes the allocation
/// at the end of its lifetime, and the usual interval is half of that.
const ALLOC_RETRY_INTERVAL: Duration = Duration::from_secs(10);
/// A channel binding is bound again once it is this old. The server drops a binding after ten
/// minutes (RFC 8656 Section 12), and the refresh runs every two minutes, so it is in time.
const CHANNEL_REFRESH_AFTER: Duration = Duration::from_secs(5 * 60);

pub(crate) struct InboundData {
    pub(crate) data: Vec<u8>,
    pub(crate) from: SocketAddr,
}

/// `RelayConnObserver` is an interface to [`RelayConn`] observer.
#[async_trait]
pub trait RelayConnObserver {
    fn turn_server_addr(&self) -> String;
    fn username(&self) -> Username;
    async fn realm(&self) -> Realm;
    async fn write_to(&self, data: &[u8], to: &str) -> Result<usize, util::Error>;
    async fn perform_transaction(
        &self,
        msg: &Message,
        to: &str,
        ignore_result: bool,
    ) -> Result<TransactionResult, Error>;
}

/// `RelayConnConfig` is a set of configuration params used by [`RelayConn::new()`].
pub(crate) struct RelayConnConfig {
    pub(crate) relayed_addr: SocketAddr,
    pub(crate) integrity: MessageIntegrity,
    pub(crate) nonce: Nonce,
    pub(crate) lifetime: Duration,
    pub(crate) binding_mgr: Arc<Mutex<BindingManager>>,
    pub(crate) read_ch_rx: Arc<Mutex<mpsc::Receiver<InboundData>>>,
}

/// The state of a relayed connection that its timers and its sends share. Each field has its own
/// lock, which is held only to read or record a value, never across a transaction.
pub struct RelayConnInternal<T: 'static + RelayConnObserver + Send + Sync> {
    obs: Arc<T>,
    relayed_addr: SocketAddr,
    perm_map: Mutex<PermissionMap>,
    binding_mgr: Arc<Mutex<BindingManager>>,
    integrity: MessageIntegrity,
    nonce: Mutex<Nonce>,
    lifetime: Mutex<Duration>,
}

/// `RelayConn` is the implementation of the Conn interfaces for UDP Relayed network connections.
pub struct RelayConn<T: 'static + RelayConnObserver + Send + Sync> {
    relayed_addr: SocketAddr,
    read_ch_rx: Arc<Mutex<mpsc::Receiver<InboundData>>>,
    relay_conn: Arc<RelayConnInternal<T>>,
    refresh_alloc_timer: PeriodicTimer,
    refresh_perms_timer: PeriodicTimer,
}

impl<T: 'static + RelayConnObserver + Send + Sync> RelayConn<T> {
    /// Creates a new [`RelayConn`].
    pub(crate) async fn new(obs: Arc<T>, config: RelayConnConfig) -> Self {
        log::debug!("initial lifetime: {} seconds", config.lifetime.as_secs());

        let c = RelayConn {
            refresh_alloc_timer: PeriodicTimer::new(TimerIdRefresh::Alloc, config.lifetime / 2),
            refresh_perms_timer: PeriodicTimer::new(TimerIdRefresh::Perms, PERM_REFRESH_INTERVAL),
            relayed_addr: config.relayed_addr,
            read_ch_rx: Arc::clone(&config.read_ch_rx),
            relay_conn: Arc::new(RelayConnInternal::new(obs, config)),
        };

        let rci1 = Arc::clone(&c.relay_conn);
        let rci2 = Arc::clone(&c.relay_conn);

        if c.refresh_alloc_timer.start(rci1).await {
            log::debug!("refresh_alloc_timer started");
        }
        if c.refresh_perms_timer.start(rci2).await {
            log::debug!("refresh_perms_timer started");
        }

        c
    }
}

#[async_trait]
impl<T: RelayConnObserver + Send + Sync> Conn for RelayConn<T> {
    async fn connect(&self, _addr: SocketAddr) -> Result<(), util::Error> {
        Err(io::Error::other("Not applicable").into())
    }

    async fn recv(&self, _buf: &mut [u8]) -> Result<usize, util::Error> {
        Err(io::Error::other("Not applicable").into())
    }

    /// Reads a packet from the connection,
    /// copying the payload into `p`. It returns the number of
    /// bytes copied into `p` and the return address that
    /// was on the packet.
    /// It returns the number of bytes read `(0 <= n <= len(p))`
    /// and any error encountered. Callers should always process
    /// the `n > 0` bytes returned before considering the error.
    /// It can be made to time out and return
    /// an Error with Timeout() == true after a fixed time limit;
    /// see SetDeadline and SetReadDeadline.
    async fn recv_from(&self, p: &mut [u8]) -> Result<(usize, SocketAddr), util::Error> {
        let mut read_ch_rx = self.read_ch_rx.lock().await;

        while let Some(ib_data) = read_ch_rx.recv().await {
            let n = ib_data.data.len();
            if p.len() < n {
                // An error would tell the reader that the connection is broken, for what a peer sent.
                log::warn!("dropped {n} bytes from {}: too many to read", ib_data.from);
                continue;
            }
            p[..n].copy_from_slice(&ib_data.data);
            return Ok((n, ib_data.from));
        }
        Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            Error::ErrAlreadyClosed.to_string(),
        )
        .into())
    }

    async fn send(&self, _buf: &[u8]) -> Result<usize, util::Error> {
        Err(io::Error::other("Not applicable").into())
    }

    /// Writes a packet with payload `p` to `addr`.
    /// It can be made to time out and return
    /// an Error with Timeout() == true after a fixed time limit;
    /// see SetDeadline and SetWriteDeadline.
    /// On packet-oriented connections, write timeouts are rare.
    async fn send_to(&self, p: &[u8], addr: SocketAddr) -> Result<usize, util::Error> {
        match self.relay_conn.send_to(p, addr).await {
            Ok(n) => Ok(n),
            Err(err) => Err(io::Error::other(err.to_string()).into()),
        }
    }

    /// Returns the local network address.
    fn local_addr(&self) -> Result<SocketAddr, util::Error> {
        Ok(self.relayed_addr)
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }

    /// Closes the connection.
    /// Any blocked [`Self::recv_from()`] or [`Self::send_to()`] operations
    /// will be unblocked and return errors.
    async fn close(&self) -> Result<(), util::Error> {
        self.refresh_alloc_timer.stop().await;
        self.refresh_perms_timer.stop().await;

        let _ = self
            .relay_conn
            .close()
            .await
            .map_err(|err| util::Error::Other(format!("{err}")));
        Ok(())
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

impl<T: RelayConnObserver + Send + Sync> RelayConnInternal<T> {
    /// Creates a new [`RelayConnInternal`].
    fn new(obs: Arc<T>, config: RelayConnConfig) -> Self {
        RelayConnInternal {
            obs,
            relayed_addr: config.relayed_addr,
            perm_map: Mutex::new(PermissionMap::new()),
            binding_mgr: config.binding_mgr,
            integrity: config.integrity,
            nonce: Mutex::new(config.nonce),
            lifetime: Mutex::new(config.lifetime),
        }
    }

    /// Writes a packet with payload `p` to `addr`.
    /// It can be made to time out and return
    /// an Error with Timeout() == true after a fixed time limit;
    /// see SetDeadline and SetWriteDeadline.
    /// On packet-oriented connections, write timeouts are rare.
    async fn send_to(self: &Arc<Self>, p: &[u8], addr: SocketAddr) -> Result<usize, Error> {
        let perm = self.permission_for(addr).await;
        if perm.state() == PermState::Idle {
            // Only the sends to this peer wait for its permission.
            let _creating = perm.lock_creation().await;
            if perm.state() == PermState::Idle {
                self.create_perm(&perm, addr).await?;
            }
        }

        // Decide how the packet goes out, and start the bind it needs, in one step under the lock.
        let (number, on_channel, start_bind) = {
            let mut bm = self.binding_mgr.lock().await;
            if bm.find_by_addr(&addr).is_none() {
                bm.create(addr)
                    .ok_or_else(|| Error::Other("Addr not found".to_owned()))?;
            }
            let now = Instant::now();
            let b = bm
                .get_by_addr(&addr)
                .ok_or_else(|| Error::Other("Addr not found".to_owned()))?;
            match b.state() {
                BindingState::Idle => {
                    b.set_state(BindingState::Request);
                    (b.number, false, true)
                }
                BindingState::Ready
                    if now.saturating_duration_since(b.refreshed_at()) > CHANNEL_REFRESH_AFTER =>
                {
                    b.set_state(BindingState::Refresh);
                    (b.number, true, true)
                }
                BindingState::Ready | BindingState::Refresh => (b.number, true, false),
                BindingState::Request | BindingState::Failed => (b.number, false, false),
            }
        };

        if start_bind {
            let rci = Arc::clone(self);
            tokio::spawn(async move {
                let result = rci.bind(addr, number).await;
                finish_bind(&rci.binding_mgr, addr, result).await;
            });
        }

        if on_channel {
            self.send_channel_data(p, number).await
        } else {
            self.send_indication(p, addr).await
        }
    }

    /// The permission of the peer of `addr`. It is made here if the peer has none yet.
    async fn permission_for(&self, addr: SocketAddr) -> Arc<Permission> {
        let mut perm_map = self.perm_map.lock().await;
        if let Some(perm) = perm_map.find(&addr) {
            return Arc::clone(perm);
        }
        let perm = Arc::new(Permission::default());
        perm_map.insert(&addr, Arc::clone(&perm));
        perm
    }

    /// Creates the permission of `addr`, and asks again while the server answers with a stale nonce.
    /// A refused peer loses its permission. Any other failure keeps it, to be asked again.
    async fn create_perm(&self, perm: &Permission, addr: SocketAddr) -> Result<(), Error> {
        let result = with_fresh_nonce(|| self.create_permissions(addr)).await;
        match &result {
            Ok(()) => perm.set_state(PermState::Permitted),
            Err(Error::ErrPermissionRefused(_)) => self.perm_map.lock().await.delete(&addr),
            Err(_) => {}
        }
        result
    }

    /// Sends the packet as a Send indication, which has no transaction (fire-and-forget).
    async fn send_indication(&self, p: &[u8], addr: SocketAddr) -> Result<usize, Error> {
        let mut msg = Message::new();
        msg.build(&[
            Box::new(TransactionId::new()),
            Box::new(MessageType::new(METHOD_SEND, CLASS_INDICATION)),
            Box::new(proto::data::Data(p.to_vec())),
            Box::new(socket_addr2peer_address(&addr)),
            Box::new(FINGERPRINT),
        ])?;

        Ok(self
            .obs
            .write_to(&msg.raw, &self.obs.turn_server_addr())
            .await?)
    }

    async fn send_channel_data(&self, data: &[u8], ch_num: u16) -> Result<usize, Error> {
        let mut ch_data = proto::chandata::ChannelData {
            data: data.to_vec(),
            number: proto::channum::ChannelNumber(ch_num),
            ..Default::default()
        };
        ch_data.encode();

        Ok(self
            .obs
            .write_to(&ch_data.raw, &self.obs.turn_server_addr())
            .await?)
    }

    async fn create_permissions(&self, addr: SocketAddr) -> Result<(), Error> {
        let realm = self.obs.realm().await;
        let nonce = self.nonce.lock().await.clone();
        let msg = {
            let mut msg = Message::new();
            msg.build(&[
                Box::new(TransactionId::new()),
                Box::new(MessageType::new(METHOD_CREATE_PERMISSION, CLASS_REQUEST)),
                Box::new(socket_addr2peer_address(&addr)),
                Box::new(self.obs.username()),
                Box::new(realm),
                Box::new(nonce),
                Box::new(self.integrity.clone()),
                Box::new(FINGERPRINT),
            ])?;
            msg
        };

        let turn_server_addr = self.obs.turn_server_addr();

        log::debug!("UDPConn.createPermissions call PerformTransaction 1");
        let tr_res = self
            .obs
            .perform_transaction(&msg, &turn_server_addr, false)
            .await?;
        let res = tr_res.answer()?;

        if res.typ.class == CLASS_ERROR_RESPONSE {
            let mut code = ErrorCodeAttribute::default();
            if code.get_from(&res).is_err() {
                return Err(Error::Other(format!("{}", res.typ)));
            }
            if code.code == CODE_STALE_NONCE {
                self.set_nonce_from_msg(&res).await;
                return Err(Error::ErrTryAgain);
            }
            if refuses_peer(code.code) {
                return Err(Error::ErrPermissionRefused(format!(
                    "{} (error {})",
                    res.typ, code
                )));
            }
            return Err(Error::Other(format!("{} (error {})", res.typ, code)));
        }

        Ok(())
    }

    pub async fn set_nonce_from_msg(&self, msg: &Message) {
        // Update nonce
        match Nonce::get_from_as(msg, ATTR_NONCE) {
            Ok(nonce) => {
                *self.nonce.lock().await = nonce;
                log::debug!("438, got new nonce.");
            }
            Err(_) => log::warn!("438 but no nonce."),
        }
    }

    /// Closes the connection.
    /// Any blocked `recv_from` or `send_to` operations will be unblocked and return errors.
    pub async fn close(&self) -> Result<(), Error> {
        self.refresh_allocation(Duration::from_secs(0), true /* dontWait=true */)
            .await
    }

    async fn refresh_allocation(&self, lifetime: Duration, dont_wait: bool) -> Result<(), Error> {
        let realm = self.obs.realm().await;
        let nonce = self.nonce.lock().await.clone();
        let msg = {
            let mut msg = Message::new();
            msg.build(&[
                Box::new(TransactionId::new()),
                Box::new(MessageType::new(METHOD_REFRESH, CLASS_REQUEST)),
                Box::new(proto::lifetime::Lifetime(lifetime)),
                Box::new(self.obs.username()),
                Box::new(realm),
                Box::new(nonce),
                Box::new(self.integrity.clone()),
                Box::new(FINGERPRINT),
            ])?;
            msg
        };

        log::debug!("send refresh request (dont_wait={dont_wait})");
        let turn_server_addr = self.obs.turn_server_addr();
        let tr_res = self
            .obs
            .perform_transaction(&msg, &turn_server_addr, dont_wait)
            .await?;

        if dont_wait {
            log::debug!("refresh request sent");
            return Ok(());
        }

        let res = tr_res.answer()?;

        if res.typ.class == CLASS_ERROR_RESPONSE {
            let mut code = ErrorCodeAttribute::default();
            let result = code.get_from(&res);
            if result.is_err() {
                return Err(Error::Other(format!("{}", res.typ)));
            } else if code.code == CODE_STALE_NONCE {
                self.set_nonce_from_msg(&res).await;
                return Err(Error::ErrTryAgain);
            } else {
                return Err(Error::Other(format!("{} (error {})", res.typ, code)));
            }
        }

        // Getting lifetime from response
        let mut updated_lifetime = proto::lifetime::Lifetime::default();
        updated_lifetime.get_from(&res)?;

        *self.lifetime.lock().await = updated_lifetime.0;
        log::debug!("updated lifetime: {} seconds", updated_lifetime.0.as_secs());
        Ok(())
    }

    /// Refreshes each permission with a request of its own. The server fails a request that names a
    /// refused peer as a whole, so no other peer may share a request with it. A refused peer is
    /// dropped; a request that got no answer keeps its peer for the next period. The request waits
    /// for a send that is creating the same permission, so that the peer is not asked twice at once.
    async fn refresh_permissions(&self) {
        let perms: Vec<(SocketAddr, Arc<Permission>)> = {
            let perm_map = self.perm_map.lock().await;
            perm_map
                .addrs()
                .into_iter()
                .filter_map(|addr| perm_map.find(&addr).map(|perm| (addr, Arc::clone(perm))))
                .collect()
        };
        for (addr, perm) in perms {
            let _creating = perm.lock_creation().await;
            if let Err(err) = self.create_perm(&perm, addr).await {
                if matches!(err, Error::ErrPermissionRefused(_)) {
                    log::warn!("permission for {addr} refused, dropped: {err}");
                } else {
                    log::error!("fail to refresh permission for {addr}: {err}");
                }
            }
        }
    }

    /// Binds again the channels that are more than `CHANNEL_REFRESH_AFTER` old, so that the server
    /// never drops one. A send rebinds a stale channel as well, but a channel that sits idle gets no
    /// packet from its peer until the peer sends, and the periodic refresh keeps it bound meanwhile.
    async fn refresh_channel_bindings(&self) {
        let due = self
            .binding_mgr
            .lock()
            .await
            .take_due_for_refresh(CHANNEL_REFRESH_AFTER);
        for (addr, number) in due {
            let result = self.bind(addr, number).await;
            finish_bind(&self.binding_mgr, addr, result).await;
        }
    }

    /// Binds a channel, and asks again while the server answers with a stale nonce.
    async fn bind(&self, addr: SocketAddr, number: u16) -> Result<(), Error> {
        with_fresh_nonce(|| self.bind_once(addr, number)).await
    }

    async fn bind_once(&self, bind_addr: SocketAddr, bind_number: u16) -> Result<(), Error> {
        let realm = self.obs.realm().await;
        let nonce = self.nonce.lock().await.clone();
        let msg = {
            let setters: Vec<Box<dyn Setter>> = vec![
                Box::new(TransactionId::new()),
                Box::new(MessageType::new(METHOD_CHANNEL_BIND, CLASS_REQUEST)),
                Box::new(socket_addr2peer_address(&bind_addr)),
                Box::new(proto::channum::ChannelNumber(bind_number)),
                Box::new(self.obs.username()),
                Box::new(realm),
                Box::new(nonce),
                Box::new(self.integrity.clone()),
                Box::new(FINGERPRINT),
            ];

            let mut msg = Message::new();
            msg.build(&setters)?;
            msg
        };
        let turn_server_addr = self.obs.turn_server_addr();

        log::debug!("UDPConn.bind call PerformTransaction 1");
        let tr_res = self
            .obs
            .perform_transaction(&msg, &turn_server_addr, false)
            .await?;
        let res = tr_res.answer()?;

        if res.typ != MessageType::new(METHOD_CHANNEL_BIND, CLASS_SUCCESS_RESPONSE) {
            let mut code = ErrorCodeAttribute::default();
            if code.get_from(&res).is_ok() && code.code == CODE_STALE_NONCE {
                self.set_nonce_from_msg(&res).await;
                return Err(Error::ErrTryAgain);
            }
            return Err(Error::ErrUnexpectedResponse);
        }

        log::debug!("channel binding successful: {bind_addr} {bind_number}");

        // Success.
        Ok(())
    }
}

#[async_trait]
impl<T: RelayConnObserver + Send + Sync> PeriodicTimerTimeoutHandler for RelayConnInternal<T> {
    async fn on_timeout(&self, id: TimerIdRefresh) -> Option<Duration> {
        log::debug!("refresh timer {id:?} expired");
        match id {
            TimerIdRefresh::Alloc => {
                let lifetime = *self.lifetime.lock().await;
                let result = with_fresh_nonce(|| self.refresh_allocation(lifetime, false)).await;
                if let Err(err) = result {
                    log::warn!("refresh allocation failed, tried again soon: {err}");
                    return Some(ALLOC_RETRY_INTERVAL);
                }
            }
            TimerIdRefresh::Perms => {
                self.refresh_permissions().await;
                self.refresh_channel_bindings().await;
            }
        }
        None
    }
}

/// Asks the server, and asks again while it answers that the nonce is stale. Such an answer brings the
/// new nonce, so the second request should succeed.
async fn with_fresh_nonce<F>(ask: impl Fn() -> F) -> Result<(), Error>
where
    F: Future<Output = Result<(), Error>>,
{
    let mut result = Ok(());
    for _ in 0..MAX_RETRY_ATTEMPTS {
        result = ask().await;
        if result != Err(Error::ErrTryAgain) {
            break;
        }
    }
    result
}

/// Whether an error response to CreatePermission refuses the peer: a client error, except the two
/// that ask for the request again (401 and 438).
fn refuses_peer(code: ErrorCode) -> bool {
    (400..500).contains(&code.0) && code != CODE_UNAUTHORIZED && code != CODE_STALE_NONCE
}

/// Records how a channel bind ended. A binding that the server answered with success is ready. One
/// that the server refused is failed, and the refresh asks again. One that was not sent, or got no
/// answer, is idle, and the next send binds it again. In every case the channel number stays, so
/// that the data the server still sends on the channel is delivered.
async fn finish_bind(
    binding_mgr: &Mutex<BindingManager>,
    addr: SocketAddr,
    result: Result<(), Error>,
) {
    let mut bm = binding_mgr.lock().await;
    if let Some(b) = bm.get_by_addr(&addr) {
        match result {
            Ok(()) => {
                b.set_refreshed_at(Instant::now());
                b.set_state(BindingState::Ready);
            }
            Err(Error::ErrUnexpectedResponse | Error::ErrTryAgain) => {
                log::warn!("channel bind for {addr} refused");
                b.set_state(BindingState::Failed);
            }
            Err(err) => {
                log::warn!("channel bind for {addr} failed, the next send binds it again: {err}");
                b.set_state(BindingState::Idle);
            }
        }
    }
}

fn socket_addr2peer_address(addr: &SocketAddr) -> proto::peeraddr::PeerAddress {
    proto::peeraddr::PeerAddress {
        ip: addr.ip(),
        port: addr.port(),
    }
}
