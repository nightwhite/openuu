//! The IP TTL of the first packets toward a global IPv4 peer (ICE brief, "Open with a low TTL
//! first").
//!
//! Behind NATs that keep one mapping per socket, a packet that reaches the peer's NAT before the
//! peer has sent to us leaves an entry there, which gives our socket another outside port toward
//! the peer; the peer's NAT then drops what comes from it. A packet with a small TTL opens our own
//! NAT and dies in the network before it gets to the peer's NAT.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use stun::agent::TransactionId;
use stun::message::{Message, BINDING_REQUEST};
use tokio::time::{Duration, Instant};

use super::agent_internal::AgentInternal;
use crate::candidate::{Candidate, CandidateType};
use crate::util::{is_global_unicast, send_on};

/// IP TTL of the packets that open the NAT toward a global IPv4 peer: three NATs deep, and still
/// short of a neighbour in the same city.
pub(crate) const OPENING_TTL: u32 = 4;
/// A controlled socket keeps the opening TTL this long after its server reflexive candidate was
/// announced.
pub(crate) const OPENING_SRFLX_WINDOW: Duration = Duration::from_secs(1);
/// A controlling socket whose server reflexive candidate came after the remote credentials keeps
/// the opening TTL this long after that candidate was announced.
pub(crate) const CONTROLLING_TTL_WAIT: Duration = Duration::from_millis(100);
/// A controlled server reflexive candidate is held back at most this long after the remote
/// credentials.
const SRFLX_HOLD_MAX: Duration = Duration::from_secs(1);

/// What the opening TTL needs to know about one of our sockets.
#[derive(Default)]
pub(crate) struct SocketPath {
    /// When the server reflexive candidate of the socket was announced.
    srflx_at: Option<Instant>,
    /// Whether an opening packet has left the socket.
    opened: bool,
    /// Global IPv4 addresses that packets have arrived from on the socket.
    pub(crate) arrived_from: HashSet<SocketAddr>,
}

/// Whether `dst` is an address the opening TTL applies to.
pub(crate) fn is_opening_target(dst: SocketAddr) -> bool {
    dst.is_ipv4() && is_global_unicast(dst.ip())
}

/// Whether a check from a socket to `dst` goes out with OPENING_TTL. `creds_at` is when the remote
/// credentials were set, `srflx_at` when the socket's server reflexive candidate was announced.
///
/// A controlled socket keeps the opening TTL until a packet of the peer arrives from `dst`, or until
/// OPENING_SRFLX_WINDOW after its server reflexive candidate was announced, or after the remote
/// credentials if that is later or there is no such candidate: low checks reach nobody. A controlling
/// socket keeps it only while its candidate came after the remote credentials and is younger than
/// CONTROLLING_TTL_WAIT; before that candidate is known it sends normally.
pub(crate) fn opening_applies(
    controlling: bool,
    now: Instant,
    creds_at: Option<Instant>,
    srflx_at: Option<Instant>,
    arrived: bool,
) -> bool {
    if arrived {
        return false;
    }
    if !controlling {
        let from = srflx_at.max(creds_at);
        return from.is_none_or(|t| now < t + OPENING_SRFLX_WINDOW);
    }
    match (srflx_at, creds_at) {
        (Some(s), Some(c)) => s >= c && now < s + CONTROLLING_TTL_WAIT,
        _ => false,
    }
}

/// The host socket a server reflexive candidate was gathered from.
fn related_host(c: &Arc<dyn Candidate + Send + Sync>) -> Option<SocketAddr> {
    let related = c.related_address()?;
    Some(SocketAddr::new(related.address.parse().ok()?, related.port))
}

impl AgentInternal {
    /// Records that a packet of the peer came to the socket `local` from `from`. The caller has checked its
    /// integrity: a stranger's packets say nothing about the way to the peer, and there is no end to their addresses.
    pub(crate) fn note_arrival(&self, local: SocketAddr, from: SocketAddr) {
        if is_opening_target(from) {
            self.socket_paths
                .lock()
                .entry(local)
                .or_default()
                .arrived_from
                .insert(from);
        }
    }

    /// Records the socket of an announced host candidate, and when the server reflexive candidate
    /// of a socket was announced.
    pub(crate) fn note_announced(&self, c: &Arc<dyn Candidate + Send + Sync>) {
        match c.candidate_type() {
            CandidateType::Host => {
                self.socket_paths.lock().entry(c.addr()).or_default();
            }
            CandidateType::ServerReflexive => {
                if let Some(host) = related_host(c) {
                    let mut paths = self.socket_paths.lock();
                    let path = paths.entry(host).or_default();
                    path.srflx_at.get_or_insert(Instant::now());
                }
            }
            _ => {}
        }
    }

    /// Whether the server reflexive candidate `c` is held back. A controlled agent holds the
    /// candidate of a host socket until an opening packet has left that socket, for at most
    /// SRFLX_HOLD_MAX after the remote credentials. Candidates of other sockets are not held.
    pub(crate) fn holds(&self, c: &Arc<dyn Candidate + Send + Sync>) -> bool {
        if self.is_controlling.load(Ordering::SeqCst)
            || c.candidate_type() != CandidateType::ServerReflexive
        {
            return false;
        }
        let Some(host) = related_host(c) else {
            return false;
        };
        let opened = match self.socket_paths.lock().get(&host) {
            Some(path) => path.opened,
            None => return false,
        };
        let within_hold = match *self.remote_creds_at.lock() {
            Some(creds_at) => Instant::now() < creds_at + SRFLX_HOLD_MAX,
            None => return false,
        };
        !opened && within_hold
    }

    /// Takes the held server reflexive candidates that are no longer held back.
    fn take_unheld(&self) -> Vec<Arc<dyn Candidate + Send + Sync>> {
        let mut held = self.held_srflx.lock();
        let (out, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut *held)
            .into_iter()
            .partition(|c| !self.holds(c));
        *held = keep;
        out
    }

    /// Announces the held server reflexive candidates that are due: their socket's opening packet
    /// has left, or SRFLX_HOLD_MAX has passed since the remote credentials.
    pub(crate) async fn announce_unheld(&self) {
        for c in self.take_unheld() {
            if let Err(err) = self.announce_now(&c).await {
                log::warn!("[{}]: failed to announce {c}: {err}", self.get_name());
            }
        }
    }

    /// The first packet that leaves the host socket `local` toward a global IPv4 peer opens its
    /// NAT. The server reflexive candidate of the socket is announced after that (announce_unheld).
    fn note_opened(&self, local: SocketAddr) {
        self.socket_paths.lock().entry(local).or_default().opened = true;
    }

    /// Sends `raw` from the socket `local` toward `dst` with IP TTL `ttl`.
    async fn send_with_ttl(
        &self,
        raw: &[u8],
        local: &Arc<dyn Candidate + Send + Sync>,
        dst: SocketAddr,
        ttl: u32,
    ) {
        let Some(conn) = local.get_conn() else {
            return;
        };
        match send_on(conn, raw, dst, Some(ttl)).await {
            Ok(_) => {
                local.seen(true);
                self.note_opened(local.addr());
            }
            Err(err) => log::trace!(
                "[{}]: failed to send STUN message with TTL {ttl}: {err}",
                self.get_name()
            ),
        }
    }

    /// Sends a check from `local` to `remote`, with OPENING_TTL while it applies.
    pub(crate) async fn send_check(
        &self,
        m: &Message,
        local: &Arc<dyn Candidate + Send + Sync>,
        remote: &Arc<dyn Candidate + Send + Sync>,
    ) {
        match self.check_ttl(local, remote.addr()) {
            Some(ttl) => self.send_with_ttl(&m.raw, local, remote.addr(), ttl).await,
            None => self.send_stun(m, local, remote).await,
        }
    }

    /// Whether the check from `local` to `dst` goes out with OPENING_TTL.
    fn check_ttl(&self, local: &Arc<dyn Candidate + Send + Sync>, dst: SocketAddr) -> Option<u32> {
        if local.candidate_type() != CandidateType::Host || !is_opening_target(dst) {
            return None;
        }
        let paths = self.socket_paths.lock();
        let path = paths.get(&local.addr());
        opening_applies(
            self.is_controlling.load(Ordering::SeqCst),
            Instant::now(),
            *self.remote_creds_at.lock(),
            path.and_then(|p| p.srflx_at),
            path.is_some_and(|p| p.arrived_from.contains(&dst)),
        )
        .then_some(OPENING_TTL)
    }

    /// A controlled agent's first packet from the host socket `local` toward `dst`. It is not a
    /// check, so it carries no credentials: it is not meant to arrive.
    pub(crate) async fn open_toward(
        &self,
        local: &Arc<dyn Candidate + Send + Sync>,
        dst: SocketAddr,
    ) {
        if self.is_controlling.load(Ordering::SeqCst)
            || local.candidate_type() != CandidateType::Host
            || !local.addr().is_ipv4()
            || !is_opening_target(dst)
        {
            return;
        }
        let mut msg = Message::new();
        if let Err(err) = msg.build(&[Box::new(BINDING_REQUEST), Box::new(TransactionId::new())]) {
            log::error!("[{}]: {err}", self.get_name());
            return;
        }
        self.send_with_ttl(&msg.raw, local, dst, OPENING_TTL).await;
    }
}
