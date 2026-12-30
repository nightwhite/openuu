#[cfg(test)]
mod util_test;

use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use stun::agent::*;
use stun::attributes::*;
use stun::integrity::*;
use stun::message::*;
use stun::textattrs::*;
use stun::xoraddr::*;
use tokio::time::Duration;
use util::vnet::net::*;
use util::Conn;

use crate::agent::agent_config::{InterfaceFilterFn, IpFilterFn};
use crate::error::*;
use crate::network_type::*;

pub fn create_addr(_network: NetworkType, ip: IpAddr, port: u16) -> SocketAddr {
    /*if network.is_tcp(){
        return &net.TCPAddr{IP: ip, Port: port}
    default:
        return &net.UDPAddr{IP: ip, Port: port}
    }*/
    SocketAddr::new(ip, port)
}

/// Whether an interface address can carry a connection to a peer. Link-local addresses cannot
/// leave the link, and the benchmark range 198.18.0.0/15 and the IPv6 prefix fdfe:dcba:9876::/48
/// are what a TUN proxy gives its interface: a candidate there only costs checks and errors.
pub(crate) fn is_usable_interface_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !v4.is_link_local() && !(a == 198 && (b & 0xFE) == 18)
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            (s[0] & 0xffc0) != 0xfe80 && s[..3] != [0xfdfe, 0xdcba, 0x9876]
        }
    }
}

/// Whether `ip` is a global unicast address, the only kind a TURN server relays to. Private,
/// shared (CGNAT), benchmark, documentation, loopback, link-local, multicast and reserved ranges
/// are not.
pub(crate) fn is_global_unicast(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_multicast()
                || v4.is_unspecified()
                || a == 0
                || a >= 240
                || (a == 100 && (b & 0xC0) == 64)
                || (a == 198 && (b & 0xFE) == 18))
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xFFC0) == 0xFE80
                || (s[0] & 0xFE00) == 0xFC00
                || s[..2] == [0x2001, 0x0DB8])
        }
    }
}

/// Whether a local candidate may be paired with a remote one. A relayed local candidate is paired
/// only with global unicast addresses: its TURN server refuses the others, and every refused
/// check holds the relay's lock for a round trip.
pub(crate) fn may_pair(
    local: &(dyn crate::candidate::Candidate + Send + Sync),
    remote: &(dyn crate::candidate::Candidate + Send + Sync),
) -> bool {
    local.candidate_type() != crate::candidate::CandidateType::Relay
        || is_global_unicast(remote.addr().ip())
}
/// routes a query to its server from. An address that is not one of our interface sockets gets
/// an additional socket bound to any address (for example a TUN proxy's route). Without a route
/// the question is asked from its own socket, as before.
pub(crate) fn needs_own_srflx_socket(route: Option<IpAddr>, usable: &HashSet<IpAddr>) -> bool {
    route.is_none_or(|r| !usable.contains(&r))
}

pub fn assert_inbound_username(m: &Message, expected_username: &str) -> Result<()> {
    let mut username = Username::new(ATTR_USERNAME, String::new());
    username.get_from(m)?;

    if username.to_string() != expected_username {
        return Err(Error::Other(format!(
            "{:?} expected({}) actual({})",
            Error::ErrMismatchUsername,
            expected_username,
            username,
        )));
    }

    Ok(())
}

pub fn assert_inbound_message_integrity(m: &mut Message, key: &[u8]) -> Result<()> {
    let message_integrity_attr = MessageIntegrity(key.to_vec());
    Ok(message_integrity_attr.check(m)?)
}

/// Initiates a stun requests to `server_addr` using conn, reads the response and returns the
/// `XORMappedAddress` returned by the stun server.
/// Adapted from stun v0.2.
pub async fn get_xormapped_addr(
    conn: &Arc<dyn Conn + Send + Sync>,
    server_addr: SocketAddr,
    deadline: Duration,
) -> Result<XorMappedAddress> {
    let resp = stun_request(conn, server_addr, deadline).await?;
    let mut addr = XorMappedAddress::default();
    addr.get_from(&resp)?;
    Ok(addr)
}

const MAX_MESSAGE_SIZE: usize = 1280;

pub async fn stun_request(
    conn: &Arc<dyn Conn + Send + Sync>,
    server_addr: SocketAddr,
    deadline: Duration,
) -> Result<Message> {
    let mut request = Message::new();
    request.build(&[Box::new(BINDING_REQUEST), Box::new(TransactionId::new())])?;

    conn.send_to(&request.raw, server_addr).await?;
    let mut bs = vec![0_u8; MAX_MESSAGE_SIZE];
    let (n, _) = if deadline > Duration::from_secs(0) {
        match tokio::time::timeout(deadline, conn.recv_from(&mut bs)).await {
            Ok(result) => match result {
                Ok((n, addr)) => (n, addr),
                Err(err) => return Err(Error::Other(err.to_string())),
            },
            Err(err) => return Err(Error::Other(err.to_string())),
        }
    } else {
        conn.recv_from(&mut bs).await?
    };

    let mut res = Message::new();
    res.raw = bs[..n].to_vec();
    res.decode()?;

    Ok(res)
}

pub async fn local_interfaces(
    vnet: &Arc<Net>,
    interface_filter: &Option<InterfaceFilterFn>,
    ip_filter: &Option<IpFilterFn>,
    network_types: &[NetworkType],
    include_loopback: bool,
) -> HashSet<IpAddr> {
    let mut ips = HashSet::new();
    let interfaces = vnet.get_interfaces().await;

    let (mut ipv4requested, mut ipv6requested) = (false, false);
    for typ in network_types {
        if typ.is_ipv4() {
            ipv4requested = true;
        }
        if typ.is_ipv6() {
            ipv6requested = true;
        }
    }

    for iface in interfaces {
        if let Some(filter) = interface_filter {
            if !filter(iface.name()) {
                continue;
            }
        }

        for ipnet in iface.addrs() {
            let ipaddr = ipnet.addr();

            if (!ipaddr.is_loopback() || include_loopback)
                && is_usable_interface_ip(ipaddr)
                && ((ipv4requested && ipaddr.is_ipv4()) || (ipv6requested && ipaddr.is_ipv6()))
                && ip_filter
                    .as_ref()
                    .map(|filter| filter(ipaddr))
                    .unwrap_or(true)
            {
                ips.insert(ipaddr);
            }
        }
    }

    ips
}

pub async fn listen_udp_in_port_range(
    vnet: &Arc<Net>,
    port_max: u16,
    port_min: u16,
    laddr: SocketAddr,
) -> Result<Arc<dyn Conn + Send + Sync>> {
    if laddr.port() != 0 || (port_min == 0 && port_max == 0) {
        return Ok(vnet.bind(laddr).await?);
    }
    let i = if port_min == 0 { 1 } else { port_min };
    let j = if port_max == 0 { 0xFFFF } else { port_max };
    if i > j {
        return Err(Error::ErrPort);
    }

    let port_start = rand::random::<u16>() % (j - i + 1) + i;
    let mut port_current = port_start;
    loop {
        let laddr = SocketAddr::new(laddr.ip(), port_current);
        match vnet.bind(laddr).await {
            Ok(c) => return Ok(c),
            Err(err) => log::debug!("failed to listen {laddr}: {err}"),
        };

        port_current = port_current.checked_add(1).unwrap_or(i);

        if port_current > j {
            port_current = i;
        }
        if port_current == port_start {
            break;
        }
    }

    Err(Error::ErrPort)
}

#[cfg(test)]
mod tests {
    use util::vnet::net::{Net, NetConfig};

    use crate::util::listen_udp_in_port_range;
    use std::sync::Arc;

    #[tokio::test]
    async fn test_listen_udp_in_port_range_overflow() {
        let vnet = Arc::new(Net::new(Some(NetConfig {
            static_ips: vec![],
            static_ip: "127.0.0.1".parse().unwrap(),
        })));

        // Preemptively bind to port 65535 (u16::MAX) to ensure that listen_udp_in_port_range
        // triggers overflow logic by being unable to bind to port 65535 itself.
        let _conn = vnet
            .bind("127.0.0.1:65535".parse().unwrap())
            .await
            .expect("Expected binding to vnet to succeed");

        let port_max = u16::MAX;
        let port_min = u16::MAX;

        assert!(matches!(
            listen_udp_in_port_range(&vnet, port_max, port_min, "127.0.0.1:0".parse().unwrap())
                .await,
            Err(crate::Error::ErrPort)
        ))
    }
}

/// Serializes the sends of this process on OS sockets. A send with an IP TTL changes the TTL of its
/// socket for one packet, so no other packet may leave that socket meanwhile. The lock is held
/// only around one non-blocking send and never across an await.
static SEND_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Sends `raw` from `conn` to `dst`, with IP TTL `ttl` when given. The TTL of an OS socket is
/// changed for this one packet and put back. A socket of the virtual network has no IP TTL and
/// sends normally.
pub(crate) async fn send_on(
    conn: &Arc<dyn util::Conn + Send + Sync>,
    raw: &[u8],
    dst: SocketAddr,
    ttl: Option<u32>,
) -> crate::error::Result<usize> {
    let Some(socket) = conn.as_any().downcast_ref::<tokio::net::UdpSocket>() else {
        return Ok(conn.send_to(raw, dst).await?);
    };
    loop {
        match try_send_locked(socket, raw, dst, ttl) {
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                socket.writable().await.map_err(io_error)?;
            }
            sent => return sent.map_err(io_error),
        }
    }
}

fn try_send_locked(
    socket: &tokio::net::UdpSocket,
    raw: &[u8],
    dst: SocketAddr,
    ttl: Option<u32>,
) -> std::io::Result<usize> {
    let _guard = SEND_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(ttl) = ttl else {
        return socket.try_send_to(raw, dst);
    };
    let sock = socket2::SockRef::from(socket);
    let previous = sock.ttl()?;
    sock.set_ttl(ttl)?;
    let sent = socket.try_send_to(raw, dst);
    if let Err(err) = sock.set_ttl(previous) {
        log::warn!("the TTL of a socket could not be put back: {err}");
    }
    sent
}

fn io_error(err: std::io::Error) -> crate::error::Error {
    crate::error::Error::Other(err.to_string())
}
