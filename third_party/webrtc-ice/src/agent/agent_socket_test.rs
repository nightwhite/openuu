use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use stun::message::{Message, BINDING_SUCCESS};
use stun::xoraddr::XorMappedAddress;
use tokio::sync::{mpsc, watch, Mutex};
use tokio::time::{Duration, Instant};
use util::vnet::net::{self, NetConfig};
use util::vnet::{nat, router};

use super::agent_path_test::{agent_on, selected, start_pair, wait_until, working_pairs, Started};
use super::agent_vnet_test::VNet;
use super::agent_vnet_test::*;
use super::*;
use crate::candidate::candidate_base::CandidateBaseConfig;
use crate::candidate::candidate_host::CandidateHostConfig;
use crate::candidate::candidate_peer_reflexive::CandidatePeerReflexiveConfig;
use crate::candidate::candidate_relay::CandidateRelayConfig;
use crate::candidate::CandidateType;
use crate::error::{Error, Result};
use crate::util::{is_usable_interface_ip, needs_own_srflx_socket};

fn ip(s: &str) -> IpAddr {
    IpAddr::from_str(s).unwrap()
}

#[test]
fn test_usable_interface_addresses_are_the_ones_a_peer_can_reach() {
    for skipped in [
        "198.18.0.1",
        "198.19.255.1",
        "169.254.10.1",
        "fe80::1",
        "fdfe:dcba:9876::1",
    ] {
        assert!(
            !is_usable_interface_ip(ip(skipped)),
            "{skipped} must not become a candidate"
        );
    }
    for kept in [
        "192.168.0.1",
        "198.20.0.1",
        "10.2.0.1",
        "2001:db8::1",
        "fd00::1",
    ] {
        assert!(
            is_usable_interface_ip(ip(kept)),
            "{kept} must stay a candidate"
        );
    }
}

#[test]
fn test_route_outside_the_interfaces_needs_an_own_socket() {
    let usable: HashSet<IpAddr> = [ip("192.168.0.1"), ip("192.168.0.2")].into_iter().collect();
    assert!(!needs_own_srflx_socket(Some(ip("192.168.0.2")), &usable));
    assert!(needs_own_srflx_socket(Some(ip("198.18.0.1")), &usable));
    assert!(needs_own_srflx_socket(None, &usable));
}

/// A LAN with two interface addresses behind one full-cone NAT, and a LAN with one address
/// behind another NAT, both reaching the STUN server of the WAN.
pub(crate) async fn two_homed_vnet(nat_type: nat::NatType) -> Result<VNet> {
    let wan = Arc::new(Mutex::new(router::Router::new(router::RouterConfig {
        cidr: "0.0.0.0/0".to_owned(),
        ..Default::default()
    })?));
    let wnet = Arc::new(net::Net::new(Some(NetConfig {
        static_ip: VNET_STUN_SERVER_IP.to_owned(),
        ..Default::default()
    })));
    connect_net2router(&wnet, &wan).await?;

    let lan0 = Arc::new(Mutex::new(router::Router::new(router::RouterConfig {
        static_ips: vec![VNET_GLOBAL_IPA.to_owned()],
        cidr: format!("{VNET_LOCAL_IPA}/{VNET_LOCAL_SUBNET_MASK_A}"),
        nat_type: Some(nat_type),
        ..Default::default()
    })?));
    let net0 = Arc::new(net::Net::new(Some(NetConfig {
        static_ips: vec![VNET_LOCAL_IPA.to_owned(), "192.168.0.2".to_owned()],
        ..Default::default()
    })));
    connect_net2router(&net0, &lan0).await?;
    connect_router2router(&lan0, &wan).await?;

    let lan1 = Arc::new(Mutex::new(router::Router::new(router::RouterConfig {
        static_ips: vec![VNET_GLOBAL_IPB.to_owned()],
        cidr: format!("{VNET_LOCAL_IPB}/{VNET_LOCAL_SUBNET_MASK_B}"),
        nat_type: Some(nat_type),
        ..Default::default()
    })?));
    let net1 = Arc::new(net::Net::new(Some(NetConfig {
        static_ips: vec![VNET_LOCAL_IPB.to_owned()],
        ..Default::default()
    })));
    connect_net2router(&net1, &lan1).await?;
    connect_router2router(&lan1, &wan).await?;

    start_router(&wan).await?;
    let server = add_vnet_stun(wnet).await?;
    Ok(VNet {
        wan,
        net0,
        net1,
        server,
    })
}

pub(crate) fn full_cone() -> nat::NatType {
    nat::NatType {
        mapping_behavior: nat::EndpointDependencyType::EndpointIndependent,
        filtering_behavior: nat::EndpointDependencyType::EndpointIndependent,
        ..Default::default()
    }
}

pub(crate) fn stun_url() -> Url {
    Url {
        scheme: SchemeType::Stun,
        host: VNET_STUN_SERVER_IP.to_owned(),
        port: VNET_STUN_SERVER_PORT,
        proto: ProtoType::Udp,
        ..Default::default()
    }
}

/// Gathers and returns the local candidates once gathering has completed.
pub(crate) async fn gather_all(
    agent: &Arc<Agent>,
) -> Result<Vec<Arc<dyn Candidate + Send + Sync>>> {
    let (tx, mut rx) = mpsc::channel(32);
    agent.on_candidate(Box::new(move |c| {
        let tx = tx.clone();
        Box::pin(async move {
            let _ = tx.send(c).await;
        })
    }));
    agent.gather_candidates()?;
    loop {
        match tokio::time::timeout(Duration::from_secs(15), rx.recv()).await {
            Ok(Some(Some(_))) => {}
            Ok(Some(None)) => break,
            _ => return Err(Error::Other("gathering did not complete".to_owned())),
        }
    }
    agent.get_local_candidates().await
}

#[tokio::test]
async fn test_each_usable_interface_gets_a_host_socket_and_its_own_srflx() -> Result<()> {
    let v = two_homed_vnet(full_cone()).await?;
    let config = AgentConfig {
        urls: vec![stun_url()],
        net: Some(Arc::clone(&v.net0)),
        network_types: supported_network_types(),
        multicast_dns_mode: MulticastDnsMode::Disabled,
        ..Default::default()
    };
    let agent = Arc::new(Agent::new(config).await?);
    let candidates = gather_all(&agent).await?;

    let hosts: Vec<_> = candidates
        .iter()
        .filter(|c| c.candidate_type() == CandidateType::Host)
        .collect();
    let srflx: Vec<_> = candidates
        .iter()
        .filter(|c| c.candidate_type() == CandidateType::ServerReflexive)
        .collect();
    assert_eq!(hosts.len(), 2, "one host candidate per interface address");
    assert_eq!(
        srflx.len(),
        2,
        "one server reflexive candidate per interface address"
    );
    for s in &srflx {
        let base = s.related_address().expect("srflx names its base");
        assert!(
            hosts
                .iter()
                .any(|h| h.address() == base.address && h.port() == base.port),
            "srflx {s} must come from a host socket"
        );
    }
    agent.close().await?;
    v.close().await?;
    Ok(())
}

#[tokio::test]
async fn test_server_reflexive_of_an_interface_forms_no_pairs() -> Result<()> {
    let v = two_homed_vnet(full_cone()).await?;
    let a_config = AgentConfig {
        urls: vec![stun_url()],
        net: Some(Arc::clone(&v.net0)),
        network_types: supported_network_types(),
        multicast_dns_mode: MulticastDnsMode::Disabled,
        ..Default::default()
    };
    let b_config = AgentConfig {
        urls: vec![stun_url()],
        net: Some(Arc::clone(&v.net1)),
        network_types: supported_network_types(),
        multicast_dns_mode: MulticastDnsMode::Disabled,
        ..Default::default()
    };
    let a = Arc::new(Agent::new(a_config).await?);
    let b = Arc::new(Agent::new(b_config).await?);
    gather_and_exchange_candidates(&a, &b).await?;
    // Two host sockets pair with the remote host and the remote server reflexive candidate.
    // Our two server reflexive candidates share those sockets and add nothing.
    for _ in 0..50 {
        if a.get_candidate_pairs_stats().await.len() >= 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let pairs = a.get_candidate_pairs_stats().await;
    assert_eq!(pairs.len(), 4);

    a.close().await?;
    b.close().await?;
    v.close().await?;
    Ok(())
}

/// A socket that reads what the test hands in and shows the test what is written.
struct ScriptedConn {
    reads: Mutex<mpsc::UnboundedReceiver<std::io::Result<(Vec<u8>, SocketAddr)>>>,
    writes: mpsc::UnboundedSender<Vec<u8>>,
}

#[async_trait]
impl util::Conn for ScriptedConn {
    async fn connect(&self, _: SocketAddr) -> util::Result<()> {
        Ok(())
    }

    async fn recv(&self, buf: &mut [u8]) -> util::Result<usize> {
        Ok(self.recv_from(buf).await?.0)
    }

    async fn recv_from(&self, buf: &mut [u8]) -> util::Result<(usize, SocketAddr)> {
        match self.reads.lock().await.recv().await {
            Some(read) => {
                let (packet, from) = read?;
                buf[..packet.len()].copy_from_slice(&packet);
                Ok((packet.len(), from))
            }
            None => std::future::pending().await,
        }
    }

    async fn send(&self, buf: &[u8]) -> util::Result<usize> {
        let _ = self.writes.send(buf.to_vec());
        Ok(buf.len())
    }

    async fn send_to(&self, buf: &[u8], _: SocketAddr) -> util::Result<usize> {
        self.send(buf).await
    }

    fn local_addr(&self) -> util::Result<SocketAddr> {
        Ok(SocketAddr::new(ip("192.168.0.1"), 5000))
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }

    async fn close(&self) -> util::Result<()> {
        Ok(())
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

/// A relayed socket whose server never says whether it lets the peer in, which is what the first packet waits for.
struct WaitingConn;

#[async_trait]
impl util::Conn for WaitingConn {
    async fn connect(&self, _: SocketAddr) -> util::Result<()> {
        Ok(())
    }

    async fn recv(&self, _: &mut [u8]) -> util::Result<usize> {
        std::future::pending().await
    }

    async fn recv_from(&self, _: &mut [u8]) -> util::Result<(usize, SocketAddr)> {
        std::future::pending().await
    }

    async fn send(&self, _: &[u8]) -> util::Result<usize> {
        std::future::pending().await
    }

    async fn send_to(&self, _: &[u8], _: SocketAddr) -> util::Result<usize> {
        std::future::pending().await
    }

    fn local_addr(&self) -> util::Result<SocketAddr> {
        Ok(SocketAddr::new(ip("203.0.113.1"), 5000))
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }

    async fn close(&self) -> util::Result<()> {
        Ok(())
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Socket {
    Works,
    /// What is sent gets lost.
    Mute,
    /// It is gone for good.
    Broken,
}

/// A socket of the virtual network whose state the test sets.
struct BreakableConn {
    inner: Arc<dyn util::Conn + Send + Sync>,
    state: watch::Receiver<Socket>,
}

impl BreakableConn {
    fn gone() -> util::Error {
        std::io::Error::from(std::io::ErrorKind::ConnectionReset).into()
    }
}

#[async_trait]
impl util::Conn for BreakableConn {
    async fn connect(&self, addr: SocketAddr) -> util::Result<()> {
        self.inner.connect(addr).await
    }

    async fn recv(&self, buf: &mut [u8]) -> util::Result<usize> {
        Ok(self.recv_from(buf).await?.0)
    }

    async fn recv_from(&self, buf: &mut [u8]) -> util::Result<(usize, SocketAddr)> {
        let mut state = self.state.clone();
        tokio::select! {
            biased;
            _ = state.wait_for(|state| *state == Socket::Broken) => Err(Self::gone()),
            read = self.inner.recv_from(buf) => read,
        }
    }

    async fn send(&self, buf: &[u8]) -> util::Result<usize> {
        self.inner.send(buf).await
    }

    async fn send_to(&self, buf: &[u8], to: SocketAddr) -> util::Result<usize> {
        let state = *self.state.borrow();
        match state {
            Socket::Works => self.inner.send_to(buf, to).await,
            Socket::Mute => Ok(buf.len()),
            Socket::Broken => Err(Self::gone()),
        }
    }

    fn local_addr(&self) -> util::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }

    async fn close(&self) -> util::Result<()> {
        self.inner.close().await
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

fn host_at(
    addr: SocketAddr,
    conn: Option<Arc<dyn util::Conn + Send + Sync>>,
) -> Result<Arc<dyn Candidate + Send + Sync>> {
    let config = CandidateHostConfig {
        base_config: CandidateBaseConfig {
            network: "udp".to_owned(),
            address: addr.ip().to_string(),
            port: addr.port(),
            component: 1,
            conn,
            ..Default::default()
        },
        ..Default::default()
    };
    Ok(Arc::new(config.new_candidate_host()?))
}

/// A connected pair whose side `a` has one breakable socket for each address of `ips`.
struct Breakable {
    v: VNet,
    a: Arc<Agent>,
    b: Arc<Agent>,
    sockets: Vec<(SocketAddr, watch::Sender<Socket>)>,
    _started: Started,
}

async fn breakable_pair(ips: &[&str]) -> Result<Breakable> {
    breakable_pair_led_by_a(true, ips).await
}

/// `a_leads`: the side with the breakable sockets is the one that chooses the pair.
async fn breakable_pair_led_by_a(a_leads: bool, ips: &[&str]) -> Result<Breakable> {
    let v = two_homed_vnet(full_cone()).await?;
    let a = agent_on(&v.net0, vec![], None).await?;
    let b = agent_on(&v.net1, vec![stun_url()], None).await?;
    for c in gather_all(&b).await? {
        a.add_remote_candidate(&c)?;
    }
    let mut sockets = vec![];
    for address in ips {
        let inner = v.net0.bind(SocketAddr::new(ip(address), 0)).await?;
        let addr = inner.local_addr()?;
        let (sets, state) = watch::channel(Socket::Works);
        let conn = Arc::new(BreakableConn { inner, state });
        a.internal
            .add_candidate(&host_at(addr, Some(conn))?)
            .await?;
        sockets.push((addr, sets));
    }
    let (dialer, acceptor) = if a_leads { (&a, &b) } else { (&b, &a) };
    let started = start_pair(dialer, acceptor).await;
    wait_until(Duration::from_secs(15), "the pair", || {
        selected(&a).is_some() && selected(&b).is_some()
    })
    .await?;
    Ok(Breakable {
        v,
        a,
        b,
        sockets,
        _started: started,
    })
}

fn state_of(agent: &Arc<Agent>) -> u8 {
    agent.internal.connection_state.load(Ordering::SeqCst)
}

/// The relay is first in the list of pairs, so its check goes out before the direct one in every round.
#[tokio::test]
async fn test_a_check_that_waits_for_the_relay_server_holds_up_no_other() -> Result<()> {
    let agent = Arc::new(Agent::new(AgentConfig::default()).await?);
    let waiting = Arc::new(WaitingConn);
    let relay = CandidateRelayConfig {
        base_config: CandidateBaseConfig {
            network: "udp".to_owned(),
            address: "203.0.113.1".to_owned(),
            port: 5000,
            component: 1,
            conn: Some(waiting),
            ..Default::default()
        },
        ..Default::default()
    };
    let relay: Arc<dyn Candidate + Send + Sync> = Arc::new(relay.new_candidate_relay()?);
    agent.internal.add_candidate(&relay).await?;
    let (_reads, reads_rx) = mpsc::unbounded_channel();
    let (writes, mut direct) = mpsc::unbounded_channel();
    let conn: Arc<dyn util::Conn + Send + Sync> = Arc::new(ScriptedConn {
        reads: Mutex::new(reads_rx),
        writes,
    });
    let host = host_at(conn.local_addr()?, Some(conn))?;
    agent.internal.add_candidate(&host).await?;
    agent
        .internal
        .start_connectivity_checks(true, "remote".to_owned(), "password".to_owned())
        .await?;
    let peer = host_at("8.8.8.8:4000".parse().unwrap(), None)?;
    agent.add_remote_candidate(&peer)?;

    for round in 1..=3 {
        let check = tokio::time::timeout(Duration::from_secs(2), direct.recv()).await;
        assert!(check.is_ok(), "check {round} of the direct path waits");
    }
    let relayed = agent.internal.find_pair(&relay, &peer).await;
    let checked = relayed.map(|p| p.binding_request_count.load(Ordering::SeqCst));
    assert!(checked > Some(0), "the relay is checked as well");
    agent.close().await
}

/// On Windows a datagram socket reads the ICMP answers to what it sent as errors, and every check with a low TTL draws
/// one.
#[tokio::test]
async fn test_a_socket_that_fails_some_reads_is_read_on() -> Result<()> {
    let (reads, reads_rx) = mpsc::unbounded_channel();
    let (writes, mut writes_rx) = mpsc::unbounded_channel();
    let conn: Arc<dyn util::Conn + Send + Sync> = Arc::new(ScriptedConn {
        reads: Mutex::new(reads_rx),
        writes,
    });
    let agent = Arc::new(Agent::new(AgentConfig::default()).await?);
    let local = host_at(conn.local_addr()?, Some(Arc::clone(&conn)))?;
    agent.internal.add_candidate(&local).await?;
    for _ in 0..3 {
        let failed = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        reads.send(Err(failed)).expect("the socket is open");
    }

    let server: SocketAddr = "192.0.2.1:3478".parse().unwrap();
    let asking = {
        let (agent, conn) = (Arc::clone(&agent), Arc::clone(&conn));
        tokio::spawn(async move {
            let within = Duration::from_secs(5);
            agent
                .internal
                .query_mapped_address(&conn, server, within)
                .await
        })
    };
    let mut question = Message::new();
    question.raw = writes_rx.recv().await.expect("a question is asked");
    question.decode()?;
    let mapped: SocketAddr = "203.0.113.7:40000".parse().unwrap();
    let mut answer = Message::new();
    answer.build(&[
        Box::new(question),
        Box::new(BINDING_SUCCESS),
        Box::new(XorMappedAddress {
            ip: mapped.ip(),
            port: mapped.port(),
        }),
    ])?;
    reads
        .send(Ok((answer.raw, server)))
        .expect("the socket is open");
    assert_eq!(asking.await.expect("the question is not dropped")?, mapped);

    agent.close().await
}

#[tokio::test]
async fn test_the_only_socket_gone_is_a_failed_connection_at_once() -> Result<()> {
    let pair = breakable_pair(&["192.168.0.1"]).await?;
    pair.sockets[0].1.send_replace(Socket::Broken);
    // By silence alone it takes thirty seconds.
    wait_until(Duration::from_secs(5), "the connection to fail", || {
        state_of(&pair.a) == ConnectionState::Failed as u8
    })
    .await?;
    pair.a.close().await?;
    pair.b.close().await?;
    pair.v.close().await?;
    Ok(())
}

#[tokio::test]
async fn test_a_socket_gone_gives_way_to_another_and_nothing_fails() -> Result<()> {
    let pair = breakable_pair(&["192.168.0.1", "192.168.0.2"]).await?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while working_pairs(&pair.a).await.len() < 2 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let used = selected(&pair.a).expect("a pair is selected").local.addr();
    for (addr, sets) in &pair.sockets {
        if *addr == used {
            sets.send_replace(Socket::Broken);
        }
    }
    let mut failed = false;
    wait_until(Duration::from_secs(10), "the other socket", || {
        failed |= state_of(&pair.a) == ConnectionState::Failed as u8;
        selected(&pair.a).is_some_and(|p| p.local.addr() != used)
    })
    .await?;
    assert!(!failed);
    let left = pair.a.get_local_candidates().await?;
    assert!(
        left.iter().all(|c| c.addr() != used),
        "the socket is given up"
    );
    pair.a.close().await?;
    pair.b.close().await?;
    pair.v.close().await?;
    Ok(())
}

/// No check has got through on the other way when the socket in use is gone, so neither side knows yet that it works.
async fn a_way_not_checked_yet_takes_over(a_leads: bool) -> Result<()> {
    let pair = breakable_pair_led_by_a(a_leads, &["192.168.0.1"]).await?;
    let address = SocketAddr::new(ip("192.168.0.2"), 0);
    let inner = pair.v.net0.bind(address).await?;
    let other = inner.local_addr()?;
    let (sets, state) = watch::channel(Socket::Mute);
    let candidate = host_at(other, Some(Arc::new(BreakableConn { inner, state })))?;
    pair.a.internal.add_candidate(&candidate).await?;
    pair.sockets[0].1.send_replace(Socket::Broken);
    tokio::time::sleep(Duration::from_secs(1)).await;
    sets.send_replace(Socket::Works);
    let mut failed = false;
    wait_until(Duration::from_secs(10), "the other way", || {
        failed |= state_of(&pair.a) == ConnectionState::Failed as u8;
        selected(&pair.a).is_some_and(|p| p.local.addr() == other)
    })
    .await?;
    assert!(!failed);
    pair.a.close().await?;
    pair.b.close().await?;
    pair.v.close().await?;
    Ok(())
}

#[tokio::test]
async fn test_a_way_not_checked_yet_takes_over_on_the_side_that_leads() -> Result<()> {
    a_way_not_checked_yet_takes_over(true).await
}

#[tokio::test]
async fn test_a_way_not_checked_yet_takes_over_on_the_side_that_follows() -> Result<()> {
    a_way_not_checked_yet_takes_over(false).await
}

/// The socket in use is gone, and the other way leads nowhere. The connection is up for `up_for`, and has failed soon
/// after. By silence alone that takes thirty seconds.
async fn up_only_for(up_for: Duration, round_trip: Duration) -> Result<()> {
    let pair = breakable_pair_led_by_a(false, &["192.168.0.1"]).await?;
    let (_reads, reads_rx) = mpsc::unbounded_channel();
    let (writes, _written) = mpsc::unbounded_channel();
    let conn: Arc<dyn util::Conn + Send + Sync> = Arc::new(ScriptedConn {
        reads: Mutex::new(reads_rx),
        writes,
    });
    let candidate = host_at(conn.local_addr()?, Some(conn))?;
    pair.a.internal.add_candidate(&candidate).await?;
    let used = selected(&pair.a).expect("a pair is selected");
    used.schedule.lock().rtt = Some(round_trip);
    pair.sockets[0].1.send_replace(Socket::Broken);
    tokio::time::sleep(up_for).await;
    assert_ne!(
        state_of(&pair.a),
        ConnectionState::Failed as u8,
        "given up too early"
    );
    wait_until(Duration::from_secs(3), "the connection to fail", || {
        state_of(&pair.a) == ConnectionState::Failed as u8
    })
    .await?;
    pair.a.close().await?;
    pair.b.close().await?;
    pair.v.close().await?;
    Ok(())
}

#[tokio::test]
async fn test_a_way_that_leads_nowhere_keeps_a_connection_up_for_seconds_only() -> Result<()> {
    up_only_for(Duration::from_millis(2500), Duration::ZERO).await
}

/// The side that leads sees the silence two round trips later, and its word takes half a one.
#[tokio::test]
async fn test_a_slow_connection_waits_longer_for_the_side_that_leads() -> Result<()> {
    up_only_for(Duration::from_millis(4500), Duration::from_secs(1)).await
}

#[tokio::test]
async fn test_what_is_not_stun_counts_only_from_a_checked_address() -> Result<()> {
    let agent = Arc::new(Agent::new(AgentConfig::default()).await?);
    let local = host_at("192.168.0.1:5000".parse().unwrap(), None)?;
    let addr: SocketAddr = "198.51.100.4:6000".parse().unwrap();
    let told = host_at(addr, None)?;
    agent.internal.add_remote_candidate(&told).await;
    let internal = &agent.internal;
    assert!(!internal.validate_non_stun_traffic(&local, addr).await);
    told.seen(false);
    assert!(internal.validate_non_stun_traffic(&local, addr).await);
    agent.close().await
}

/// A check reveals an address before the peer has told us of it. That it was checked is not forgotten then.
#[tokio::test]
async fn test_an_address_told_after_its_check_stays_checked() -> Result<()> {
    let agent = Arc::new(Agent::new(AgentConfig::default()).await?);
    let local = host_at("192.168.0.1:5000".parse().unwrap(), None)?;
    let addr: SocketAddr = "198.51.100.4:6000".parse().unwrap();
    let revealed = CandidatePeerReflexiveConfig {
        base_config: CandidateBaseConfig {
            network: "udp".to_owned(),
            address: addr.ip().to_string(),
            port: addr.port(),
            component: 1,
            ..Default::default()
        },
        rel_addr: String::new(),
        rel_port: 0,
    };
    let revealed: Arc<dyn Candidate + Send + Sync> =
        Arc::new(revealed.new_candidate_peer_reflexive()?);
    agent.internal.add_remote_candidate(&revealed).await;
    revealed.seen(false);
    agent
        .internal
        .add_remote_candidate(&host_at(addr, None)?)
        .await;
    assert!(agent.internal.validate_non_stun_traffic(&local, addr).await);
    agent.close().await
}

#[tokio::test]
async fn test_a_clock_set_back_does_not_stop_the_silence() -> Result<()> {
    let agent = Agent::new(AgentConfig::default()).await?;
    *agent.internal.heard_at.lock() = SystemTime::now() + Duration::from_secs(3600);
    assert_eq!(agent.internal.silent_for(), Duration::ZERO);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(agent.internal.silent_for() >= Duration::from_millis(50));
    agent.close().await
}
