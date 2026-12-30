use std::net::SocketAddr;
use std::sync::Arc;

use tokio::task::JoinHandle;
use tokio::time::{Duration, Instant};

use super::agent_socket_test::{full_cone, gather_all, stun_url, two_homed_vnet};
use super::agent_vnet_test::*;
use super::*;
use crate::candidate::candidate_base::CandidateBaseConfig;
use crate::candidate::candidate_host::CandidateHostConfig;
use crate::candidate::candidate_peer_reflexive::CandidatePeerReflexiveConfig;
use crate::candidate::{Candidate, CandidatePair, CandidatePairState, CandidateType};
use crate::error::{Error, Result};
use crate::network_type::NetworkType;

pub(crate) fn turn_url() -> Url {
    Url {
        scheme: SchemeType::Turn,
        host: VNET_STUN_SERVER_IP.to_owned(),
        port: VNET_STUN_SERVER_PORT,
        username: "user".to_owned(),
        password: "pass".to_owned(),
        proto: ProtoType::Udp,
    }
}

/// An agent on `net`. Without credentials it generates its ufrag, which carries the OpenUU mark.
pub(crate) async fn agent_on(
    net: &Arc<util::vnet::net::Net>,
    urls: Vec<Url>,
    credentials: Option<(&str, &str)>,
) -> Result<Arc<Agent>> {
    let (local_ufrag, local_pwd) = credentials
        .map(|(ufrag, pwd)| (ufrag.to_owned(), pwd.to_owned()))
        .unwrap_or_default();
    let config = AgentConfig {
        urls,
        net: Some(Arc::clone(net)),
        network_types: supported_network_types(),
        multicast_dns_mode: MulticastDnsMode::Disabled,
        local_ufrag,
        local_pwd,
        ..Default::default()
    };
    Ok(Arc::new(Agent::new(config).await?))
}

/// The dial and accept calls of a pair. Both finish once the pair is connected. The sender
/// halves of their cancel channels are kept here: dropping them would cancel the calls.
pub(crate) struct Started {
    _dial: JoinHandle<Result<()>>,
    _accept: JoinHandle<Result<()>>,
    _cancel: (tokio::sync::mpsc::Sender<()>, tokio::sync::mpsc::Sender<()>),
}

pub(crate) async fn start_pair(dialer: &Arc<Agent>, acceptor: &Arc<Agent>) -> Started {
    let (d_ufrag, d_pwd) = dialer.get_local_user_credentials().await;
    let (a_ufrag, a_pwd) = acceptor.get_local_user_credentials().await;
    let (dial_cancel, dial_cancel_rx) = tokio::sync::mpsc::channel(1);
    let (accept_cancel, accept_cancel_rx) = tokio::sync::mpsc::channel(1);
    let (d, a) = (Arc::clone(dialer), Arc::clone(acceptor));
    let dial =
        tokio::spawn(async move { d.dial(dial_cancel_rx, a_ufrag, a_pwd).await.map(|_| ()) });
    let accept =
        tokio::spawn(async move { a.accept(accept_cancel_rx, d_ufrag, d_pwd).await.map(|_| ()) });
    Started {
        _dial: dial,
        _accept: accept,
        _cancel: (dial_cancel, accept_cancel),
    }
}

/// Checks `holds` every 20 ms until it does, and fails when `limit` has passed.
pub(crate) async fn wait_until(
    limit: Duration,
    what: &str,
    mut holds: impl FnMut() -> bool,
) -> Result<()> {
    let deadline = Instant::now() + limit;
    while !holds() {
        if Instant::now() >= deadline {
            return Err(Error::Other(format!("timed out waiting for {what}")));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

pub(crate) fn selected(agent: &Arc<Agent>) -> Option<Arc<CandidatePair>> {
    agent.internal.agent_conn.get_selected_pair()
}

pub(crate) fn selected_is_relayed(agent: &Arc<Agent>, relayed: bool) -> bool {
    selected(agent).is_some_and(|p| p.is_relayed() == relayed)
}

/// The host socket a candidate stands for: a server reflexive candidate stands for the host it
/// was gathered from.
pub(crate) fn socket_of(c: &dyn Candidate) -> SocketAddr {
    match c.related_address() {
        Some(r) if c.candidate_type() == CandidateType::ServerReflexive => {
            SocketAddr::new(r.address.parse().expect("related address is an IP"), r.port)
        }
        _ => c.addr(),
    }
}

/// Whether the selected pair of `agent` is `p` as the other end sees it.
pub(crate) fn selects_mirror_of(agent: &Arc<Agent>, p: &CandidatePair) -> bool {
    selected(agent).is_some_and(|s| {
        socket_of(&*s.local) == socket_of(&*p.remote)
            && socket_of(&*s.remote) == socket_of(&*p.local)
    })
}

fn of_kind(
    cs: &[Arc<dyn Candidate + Send + Sync>],
    relay: bool,
) -> Vec<Arc<dyn Candidate + Send + Sync>> {
    cs.iter()
        .filter(|c| (c.candidate_type() == CandidateType::Relay) == relay)
        .cloned()
        .collect()
}

pub(crate) async fn working_pairs(agent: &Arc<Agent>) -> Vec<Arc<CandidatePair>> {
    let checklist = agent.internal.agent_conn.checklist.lock().await;
    checklist
        .iter()
        .filter(|p| {
            p.state.load(std::sync::atomic::Ordering::SeqCst) == CandidatePairState::Succeeded as u8
        })
        .cloned()
        .collect()
}

#[tokio::test]
async fn test_relay_first_then_direct_moves_both_sides() -> Result<()> {
    let v = build_vnet(full_cone(), full_cone()).await?;
    let urls = vec![stun_url(), turn_url()];
    let a = agent_on(&v.net0, urls.clone(), None).await?;
    let b = agent_on(&v.net1, urls, None).await?;
    let a_locals = gather_all(&a).await?;
    let b_locals = gather_all(&b).await?;

    // Only the relayed candidates are known to either side at first.
    for c in of_kind(&b_locals, true) {
        a.add_remote_candidate(&c)?;
    }
    for c in of_kind(&a_locals, true) {
        b.add_remote_candidate(&c)?;
    }
    let _started = start_pair(&a, &b).await;
    wait_until(
        Duration::from_secs(15),
        "the relayed pair on both sides",
        || selected_is_relayed(&a, true) && selected_is_relayed(&b, true),
    )
    .await?;

    // The direct candidates arrive later: both sides must move to the direct pair, and not only once
    // the checks have slowed down, 3 s after the relayed pair was selected.
    for c in of_kind(&b_locals, false) {
        a.add_remote_candidate(&c)?;
    }
    for c in of_kind(&a_locals, false) {
        b.add_remote_candidate(&c)?;
    }
    wait_until(
        Duration::from_secs(2),
        "the direct pair on both sides",
        || selected_is_relayed(&a, false) && selected_is_relayed(&b, false),
    )
    .await?;
    // What is shown of the way is read from the stats: only the pair in use is the nominated one, and its round
    // trip is known, on the controlled side once a check of its own was answered.
    wait_until(
        Duration::from_secs(5),
        "the round trip on both sides",
        || {
            [&a, &b].map(selected).iter().all(|in_use| {
                in_use
                    .as_ref()
                    .is_some_and(|p| p.schedule.lock().rtt.is_some())
            })
        },
    )
    .await?;
    for agent in [&a, &b] {
        let in_use = selected(agent).ok_or_else(|| Error::Other("no selected pair".to_owned()))?;
        let pairs = agent.get_candidate_pairs_stats().await;
        let nominated: Vec<_> = pairs.iter().filter(|p| p.nominated).collect();
        assert_eq!(nominated.len(), 1);
        assert_eq!(nominated[0].local_candidate_id, in_use.local.id());
        assert_eq!(nominated[0].remote_candidate_id, in_use.remote.id());
        assert!(nominated[0].current_round_trip_time > 0.0);
    }

    a.close().await?;
    b.close().await?;
    v.close().await?;
    Ok(())
}

#[tokio::test]
async fn test_unmarked_controlling_nomination_moves_the_controlled_side() -> Result<()> {
    let v = two_homed_vnet(full_cone()).await?;
    let a = agent_on(
        &v.net0,
        vec![stun_url()],
        Some(("unmarkeda", "unmarked-password-a-0123456789")),
    )
    .await?;
    let b = agent_on(
        &v.net1,
        vec![stun_url()],
        Some(("unmarkedb", "unmarked-password-b-0123456789")),
    )
    .await?;
    gather_and_exchange_candidates(&a, &b).await?;
    let _started = start_pair(&a, &b).await;
    wait_until(Duration::from_secs(15), "the pair", || {
        selected(&a).is_some() && selected(&b).is_some()
    })
    .await?;

    let first = selected(&a).ok_or_else(|| Error::Other("no selected pair".to_owned()))?;
    let second = working_pairs(&a)
        .await
        .into_iter()
        .find(|p| p.local.addr() != first.local.addr() || p.remote.addr() != first.remote.addr())
        .ok_or_else(|| Error::Other("no second working pair".to_owned()))?;

    // The unmarked controlling side never nominates on its own while it has a pair: it nominates
    // the second pair by hand, then the first again, and the controlled side must follow both.
    a.internal
        .send_nomination(&second.local, &second.remote, false)
        .await;
    wait_until(
        Duration::from_secs(5),
        "the controlled side on the second pair",
        || selects_mirror_of(&b, &second),
    )
    .await?;
    a.internal
        .send_nomination(&first.local, &first.remote, false)
        .await;
    wait_until(
        Duration::from_secs(5),
        "the controlled side back on the first pair",
        || selects_mirror_of(&b, &first),
    )
    .await?;

    a.close().await?;
    b.close().await?;
    v.close().await?;
    Ok(())
}

#[tokio::test]
async fn test_selected_pair_dying_moves_to_the_spare() -> Result<()> {
    let v = two_homed_vnet(full_cone()).await?;
    let a = agent_on(&v.net0, vec![stun_url()], None).await?;
    let b = agent_on(&v.net1, vec![stun_url()], None).await?;
    gather_and_exchange_candidates(&a, &b).await?;
    let _started = start_pair(&a, &b).await;
    wait_until(Duration::from_secs(15), "the pair", || {
        selected(&a).is_some() && selected(&b).is_some()
    })
    .await?;

    // Close the socket behind the selected local candidate: the other address of the same
    // interface pair is then the only way out.
    let dying = selected(&a)
        .map(|p| p.local.addr())
        .ok_or_else(|| Error::Other("no selected pair".to_owned()))?;
    for c in a.get_local_candidates().await? {
        if c.addr() == dying {
            c.close().await?;
        }
    }

    wait_until(
        Duration::from_secs(10),
        "the spare on the first side",
        || selected(&a).is_some_and(|p| p.local.addr() != dying),
    )
    .await?;
    let spare = selected(&a)
        .map(|p| p.local.addr())
        .ok_or_else(|| Error::Other("no selected pair".to_owned()))?;
    wait_until(Duration::from_secs(10), "the second side follows", || {
        selected(&b).is_some_and(|p| {
            p.remote
                .related_address()
                .is_some_and(|r| r.address == spare.ip().to_string() && r.port == spare.port())
        })
    })
    .await?;

    a.close().await?;
    b.close().await?;
    v.close().await?;
    Ok(())
}

#[tokio::test]
async fn test_relayed_local_pairs_only_with_global_unicast_remotes() -> Result<()> {
    let v = build_vnet(full_cone(), full_cone()).await?;
    let a = agent_on(&v.net0, vec![turn_url()], None).await?;
    gather_all(&a).await?;

    for ip in ["10.2.0.1", "8.8.8.8", "2606:4700::1111"] {
        let c = CandidateHostConfig {
            base_config: CandidateBaseConfig {
                network: "udp".to_owned(),
                address: ip.to_owned(),
                port: 9,
                component: 1,
                ..Default::default()
            },
            ..Default::default()
        }
        .new_candidate_host()?;
        a.add_remote_candidate(&(Arc::new(c) as Arc<dyn Candidate + Send + Sync>))?;
    }
    // The agent takes a remote candidate in, and pairs it, in a task of its own.
    wait_until(Duration::from_secs(5), "the three candidates", || {
        a.internal
            .remote_candidates
            .try_lock()
            .is_ok_and(|known| known.values().flatten().count() == 3)
    })
    .await?;
    tokio::time::sleep(Duration::from_millis(500)).await;

    let checklist = a.internal.agent_conn.checklist.lock().await;
    let relayed: Vec<String> = checklist
        .iter()
        .filter(|p| p.local.candidate_type() == CandidateType::Relay)
        .map(|p| p.remote.addr().ip().to_string())
        .collect();
    assert_eq!(relayed, vec!["8.8.8.8".to_owned()]);
    drop(checklist);

    a.close().await?;
    v.close().await?;
    Ok(())
}

#[test]
fn test_peer_reflexive_candidate_takes_the_family_of_its_address() -> Result<()> {
    let candidate = CandidatePeerReflexiveConfig {
        base_config: CandidateBaseConfig {
            network: "udp4".to_owned(),
            address: "2606:4700::1111".to_owned(),
            port: 3478,
            component: 1,
            ..Default::default()
        },
        rel_addr: String::new(),
        rel_port: 0,
    }
    .new_candidate_peer_reflexive()?;
    assert_eq!(candidate.network_type(), NetworkType::Udp6);
    Ok(())
}

#[test]
fn test_relay_reaches_only_global_unicast_addresses() {
    let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
    for global in ["8.8.8.8", "1.1.1.1", "198.20.0.1", "2606:4700::1111"] {
        assert!(
            crate::util::is_global_unicast(ip(global)),
            "{global} is global"
        );
    }
    for other in [
        "10.2.0.1",
        "192.168.0.1",
        "172.16.5.5",
        "100.64.1.1",
        "127.0.0.1",
        "169.254.1.1",
        "198.18.0.1",
        "224.0.0.1",
        "192.0.2.1",
        "::1",
        "fe80::1",
        "fd00::1",
        "2001:db8::1",
    ] {
        assert!(
            !crate::util::is_global_unicast(ip(other)),
            "{other} is not global"
        );
    }
}
