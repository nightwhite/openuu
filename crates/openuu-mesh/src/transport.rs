//! UDP socket abstraction.
//!
//! The data-plane core (`node`, `relay`) is synchronous and socket-free; this
//! trait is the boundary the host runtime implements with a real
//! `tokio::net::UdpSocket`, and tests implement in memory. It exists so that
//! hole punching, relay forwarding and reorder/duplication behaviour are all
//! exercisable without a network.
//!
//! Deliberately minimal: connected-state UDP semantics only. Error handling
//! policy — meshnet lesson #7 — is that send/receive errors are dropped on
//! the floor (a lost packet), never propagated into task termination; the
//! implementations encode that by returning `io::Result` and the *driver*
//! deciding to ignore errors.

use std::io;
use std::net::SocketAddr;

pub trait DatagramTransport: Send {
    /// Send one datagram. Implementations should treat individual failures
    /// as packet loss, not fatal errors.
    fn send_to(
        &mut self,
        target: SocketAddr,
        bytes: &[u8],
    ) -> impl std::future::Future<Output = io::Result<()>> + Send;

    /// Receive one datagram. Implementations may return pending/never
    /// resolving futures when idle; the driver uses `select`.
    fn recv_from(
        &mut self,
    ) -> impl std::future::Future<Output = io::Result<(SocketAddr, Vec<u8>)>> + Send;
}

/// Tokio adapter: the production binding. Lives here (not in a runtime
/// module) because it's three lines and has no logic worth hiding.
#[cfg(feature = "tokio-transport")]
pub struct TokioUdp {
    pub socket: tokio::net::UdpSocket,
}

#[cfg(feature = "tokio-transport")]
impl DatagramTransport for TokioUdp {
    async fn send_to(&mut self, target: SocketAddr, bytes: &[u8]) -> io::Result<()> {
        // meshnet lesson #7: individual send errors (EADDRNOTAVAIL on
        // transient interface states, EMSGSIZE on PMTU surprises) are packet
        // loss events. We still surface them so the driver can count them —
        // but the driver must not terminate on them.
        self.socket.send_to(bytes, target).await.map(|_| ())
    }

    async fn recv_from(&mut self) -> io::Result<(SocketAddr, Vec<u8>)> {
        let mut buf = vec![0u8; 2048];
        let (len, src) = self.socket.recv_from(&mut buf).await?;
        buf.truncate(len);
        Ok((src, buf))
    }
}
