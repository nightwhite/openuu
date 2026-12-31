//! Both ends on one path: which pair each end uses, how it notices that the pair is dead, and what is let go of
//! when the agent closes.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use tokio::net::UdpSocket;
use tokio::time::Duration;
use util::Conn;

use super::agent_path_test::{
    agent_on, selected, selected_is_relayed, selects_mirror_of, socket_of, start_pair, turn_url,
    wait_until, working_pairs,
};
use super::agent_selector::kept_warm;
use super::agent_socket_test::{full_cone, gather_all, stun_url, two_homed_vnet};
use super::agent_vnet_test::{
    build_vnet, gather_and_exchange_candidates, VNet, VNET_GLOBAL_IPA, VNET_GLOBAL_IPB,
    VNET_LOCAL_IPB, VNET_STUN_SERVER_IP, VNET_STUN_SERVER_PORT,
};
use super::*;
use crate::candidate::candidate_base::CandidateBaseConfig;
use crate::candidate::candidate_host::CandidateHostConfig;
use crate::candidate::candidate_peer_reflexive::CandidatePeerReflexiveConfig;
use crate::candidate::candidate_relay::CandidateRelayConfig;
use crate::candidate::{Candidate, CandidatePair, CandidatePairState};
use crate::error::{Error, Result};

fn base(address: &str, port: u16) -> CandidateBaseConfig {
    CandidateBaseConfig {
        network: "udp".to_owned(),
        address: address.to_owned(),
        port,
        component: 1,
        ..Default::default()
    }
}

/// A host candidate with a real socket on loopback, and a look at whether that socket is still held.
async fn loopback_candidate() -> Result<(
    Arc<dyn Candidate + Send + Sync>,
    Weak<dyn Conn + Send + Sync>,
)> {
    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    let port = socket.local_addr()?.port();
    let conn: Arc<dyn Conn + Send + Sync> = Arc::new(socket);
    let held = Arc::downgrade(&conn);
    let candidate = CandidateHostConfig {
        base_config: CandidateBaseConfig {
            conn: Some(conn),
            ..base("127.0.0.1", port)
        },
        ..Default::default()
    }
    .new_candidate_host()?;
    Ok((Arc::new(candidate), held))
}

/// While `cut` is set, what goes from one end straight to the other is lost.
async fn drop_direct(v: &VNet, from: &'static str, to: &'static str, cut: &Arc<AtomicBool>) {
    let cut = Arc::clone(cut);
    let wan = v.wan.lock().await;
    wan.add_chunk_filter(Box::new(move |c| {
        !(cut.load(Ordering::SeqCst)
            && c.source_addr().ip().to_string() == from
            && c.destination_addr().ip().to_string() == to)
    }))
    .await;
}

// The first answer that reaches the controlling end and the first nomination that the controlled end can follow are
// often of different pairs. Each end judges its pair by what comes in over it, so both have to use one.
#[tokio::test]
async fn test_both_ends_settle_on_one_pair() -> Result<()> {
    for round in 0..5 {
        let v = two_homed_vnet(full_cone()).await?;
        let a = agent_on(&v.net0, vec![stun_url()], None).await?;
        let b = agent_on(&v.net1, vec![stun_url()], None).await?;
        gather_and_exchange_candidates(&a, &b).await?;
        let _started = start_pair(&a, &b).await;
        wait_until(
            Duration::from_secs(3),
            &format!("one pair at both ends in round {round}"),
            || selected(&a).is_some_and(|p| selects_mirror_of(&b, &p)),
        )
        .await?;
        a.close().await?;
        b.close().await?;
        v.close().await?;
    }
    Ok(())
}

// The peer goes on sending, to our other address. What arrives there says nothing about the pair we send on.
#[tokio::test]
async fn test_a_dead_pair_is_noticed_while_the_peer_is_heard_on_another() -> Result<()> {
    let v = two_homed_vnet(full_cone()).await?;
    let a = agent_on(&v.net0, vec![stun_url()], None).await?;
    let b = agent_on(&v.net1, vec![stun_url()], None).await?;
    gather_and_exchange_candidates(&a, &b).await?;
    let _started = start_pair(&a, &b).await;
    wait_until(Duration::from_secs(15), "the pair", || {
        selected(&a).is_some() && selected(&b).is_some()
    })
    .await?;
    let dying = selected(&a)
        .map(|p| p.local.addr())
        .ok_or_else(|| Error::Other("no selected pair".to_owned()))?;
    let mut other = None;
    for _ in 0..50 {
        other = working_pairs(&b)
            .await
            .into_iter()
            .find(|p| socket_of(&*p.remote) != dying);
        if other.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let other = other.ok_or_else(|| Error::Other("no pair to the other address".to_owned()))?;

    for c in a.get_local_candidates().await? {
        if c.addr() == dying {
            c.close().await?;
        }
    }
    b.internal.set_selected_pair(Some(other)).await;
    let sender = Arc::clone(&b);
    let talking = tokio::spawn(async move {
        loop {
            let _ = sender.internal.agent_conn.send(b"\x80picture").await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    let moved = wait_until(
        Duration::from_secs(5),
        "the first end to leave the dead pair",
        || selected(&a).is_some_and(|p| p.local.addr() != dying),
    )
    .await;
    talking.abort();
    moved?;

    a.close().await?;
    b.close().await?;
    v.close().await?;
    Ok(())
}

// What the controlled end sends directly is lost, while it still hears the other end. Only the controlling end can
// know, so its choice of the relay has to move both.
#[tokio::test]
async fn test_loss_in_one_direction_moves_both_ends_to_the_relay() -> Result<()> {
    let v = build_vnet(full_cone(), full_cone()).await?;
    let lossy = Arc::new(AtomicBool::new(false));
    drop_direct(&v, VNET_GLOBAL_IPB, VNET_GLOBAL_IPA, &lossy).await;
    let urls = vec![stun_url(), turn_url()];
    let a = agent_on(&v.net0, urls.clone(), None).await?;
    let b = agent_on(&v.net1, urls, None).await?;
    gather_and_exchange_candidates(&a, &b).await?;
    let _started = start_pair(&a, &b).await;
    let both = |relayed: bool| selected_is_relayed(&a, relayed) && selected_is_relayed(&b, relayed);
    wait_until(
        Duration::from_secs(15),
        "the direct pair at both ends",
        || both(false),
    )
    .await?;
    // The relay is known to work before it is needed.
    tokio::time::sleep(Duration::from_secs(1)).await;

    lossy.store(true, Ordering::SeqCst);
    wait_until(Duration::from_secs(4), "the relay at both ends", || {
        both(true)
    })
    .await?;
    // It stays that way: the direct pair is not chosen again for having worked before.
    tokio::time::sleep(Duration::from_secs(1)).await;
    for _ in 0..20 {
        assert!(both(true), "an end went back to the path that loses");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    lossy.store(false, Ordering::SeqCst);
    wait_until(
        Duration::from_secs(8),
        "the direct pair again once it works",
        || both(false),
    )
    .await?;
    a.close().await?;
    b.close().await?;
    v.close().await?;
    Ok(())
}

// The other way round: the picture goes on, and nothing that we send arrives.
#[tokio::test]
async fn test_a_way_there_that_is_cut_moves_both_ends_while_the_peer_is_heard() -> Result<()> {
    let v = build_vnet(full_cone(), full_cone()).await?;
    let cut = Arc::new(AtomicBool::new(false));
    drop_direct(&v, VNET_GLOBAL_IPA, VNET_GLOBAL_IPB, &cut).await;
    let urls = vec![stun_url(), turn_url()];
    let a = agent_on(&v.net0, urls.clone(), None).await?;
    let b = agent_on(&v.net1, urls, None).await?;
    gather_and_exchange_candidates(&a, &b).await?;
    let _started = start_pair(&a, &b).await;
    let both = |relayed: bool| selected_is_relayed(&a, relayed) && selected_is_relayed(&b, relayed);
    wait_until(
        Duration::from_secs(15),
        "the direct pair at both ends",
        || both(false),
    )
    .await?;
    let sender = Arc::clone(&b);
    let picture = tokio::spawn(async move {
        loop {
            let _ = sender.internal.agent_conn.send(b"\x80picture").await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    tokio::time::sleep(Duration::from_secs(1)).await;

    cut.store(true, Ordering::SeqCst);
    let moved = wait_until(Duration::from_secs(6), "the relay at both ends", || {
        both(true)
    })
    .await;
    picture.abort();
    moved?;
    a.close().await?;
    b.close().await?;
    v.close().await?;
    Ok(())
}

// The direct pair dies long after the start, and no other pair had ever worked until then.
#[tokio::test]
async fn test_a_lost_pair_has_every_other_one_tried_again() -> Result<()> {
    let v = build_vnet(full_cone(), full_cone()).await?;
    let (relay_cut, direct_cut) = (
        Arc::new(AtomicBool::new(true)),
        Arc::new(AtomicBool::new(false)),
    );
    {
        // The allocations are made through the server's port, and what they carry through others.
        let relay_cut = Arc::clone(&relay_cut);
        let wan = v.wan.lock().await;
        wan.add_chunk_filter(Box::new(move |c| {
            let relayed = [c.source_addr(), c.destination_addr()].iter().any(|a| {
                a.ip().to_string() == VNET_STUN_SERVER_IP && a.port() != VNET_STUN_SERVER_PORT
            });
            !(relay_cut.load(Ordering::SeqCst) && relayed)
        }))
        .await;
    }
    drop_direct(&v, VNET_GLOBAL_IPA, VNET_GLOBAL_IPB, &direct_cut).await;
    drop_direct(&v, VNET_GLOBAL_IPB, VNET_GLOBAL_IPA, &direct_cut).await;
    let urls = vec![stun_url(), turn_url()];
    let a = agent_on(&v.net0, urls.clone(), None).await?;
    let b = agent_on(&v.net1, urls, None).await?;
    gather_and_exchange_candidates(&a, &b).await?;
    let _started = start_pair(&a, &b).await;
    let both = |relayed: bool| selected_is_relayed(&a, relayed) && selected_is_relayed(&b, relayed);
    wait_until(
        Duration::from_secs(15),
        "the direct pair at both ends",
        || both(false),
    )
    .await?;
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(
        working_pairs(&a).await.iter().all(|p| !p.is_relayed()),
        "a relayed pair has worked already"
    );

    direct_cut.store(true, Ordering::SeqCst);
    relay_cut.store(false, Ordering::SeqCst);
    wait_until(Duration::from_secs(4), "the relay at both ends", || {
        both(true)
    })
    .await?;
    a.close().await?;
    b.close().await?;
    v.close().await?;
    Ok(())
}

#[test]
fn test_beside_a_direct_pair_the_spare_and_the_best_relayed_pair_are_kept_warm() -> Result<()> {
    let candidate = |address: &str, relayed: bool| -> Result<Arc<dyn Candidate + Send + Sync>> {
        Ok(if relayed {
            Arc::new(
                CandidateRelayConfig {
                    base_config: base(address, 9),
                    ..Default::default()
                }
                .new_candidate_relay()?,
            )
        } else {
            Arc::new(
                CandidateHostConfig {
                    base_config: base(address, 9),
                    ..Default::default()
                }
                .new_candidate_host()?,
            )
        })
    };
    let ours = candidate("192.168.0.1", false)?;
    let mut pairs = vec![];
    for (address, relayed, works) in [
        ("10.0.0.1", false, true),
        ("10.0.0.2", false, true),
        ("10.0.0.3", false, true),
        ("8.8.8.1", true, false),
        ("8.8.8.2", true, true),
        ("8.8.8.3", true, true),
    ] {
        let p = CandidatePair::new(Arc::clone(&ours), candidate(address, relayed)?, true);
        if works {
            p.state
                .store(CandidatePairState::Succeeded as u8, Ordering::SeqCst);
        }
        pairs.push(Arc::new(p));
    }
    let warm = |selected: usize| -> Vec<String> {
        kept_warm(&pairs[selected], &pairs)
            .iter()
            .map(|p| p.remote.address())
            .collect()
    };
    pairs[1].schedule.lock().unanswered = 1;
    assert_eq!(warm(0), ["10.0.0.3", "8.8.8.2"]);
    // The spare may be the relayed pair itself.
    pairs[2].schedule.lock().unanswered = 1;
    assert_eq!(warm(0), ["8.8.8.2"]);
    // On the relay, any other pair may turn out to work.
    assert_eq!(warm(4).len(), 5);
    Ok(())
}

// A check of the peer can come before word of the candidate it left from. The two are one path, relayed if it is.
#[tokio::test]
async fn test_a_told_candidate_takes_the_place_of_the_one_a_check_revealed() -> Result<()> {
    let v = build_vnet(full_cone(), full_cone()).await?;
    let a = agent_on(&v.net0, vec![], None).await?;
    gather_all(&a).await?;
    let revealed = CandidatePeerReflexiveConfig {
        base_config: base("8.8.8.8", 9),
        rel_addr: String::new(),
        rel_port: 0,
    }
    .new_candidate_peer_reflexive()?;
    let told = CandidateRelayConfig {
        base_config: base("8.8.8.8", 9),
        rel_addr: "28.1.1.1".to_owned(),
        rel_port: 5000,
        ..Default::default()
    }
    .new_candidate_relay()?;
    let pairs = || async { a.internal.agent_conn.checklist.lock().await.clone() };

    a.internal
        .add_remote_candidate(&(Arc::new(revealed) as Arc<dyn Candidate + Send + Sync>))
        .await;
    let first = pairs().await;
    assert_eq!(first.len(), 1);
    a.internal
        .set_selected_pair(Some(Arc::clone(&first[0])))
        .await;
    a.internal
        .add_remote_candidate(&(Arc::new(told) as Arc<dyn Candidate + Send + Sync>))
        .await;

    let now = pairs().await;
    assert_eq!(now.len(), 1, "one address is one pair");
    assert!(now[0].is_relayed());
    assert!(selected_is_relayed(&a, true));
    a.close().await?;
    v.close().await?;
    Ok(())
}

#[tokio::test]
async fn test_only_the_peer_ends_the_opening() -> Result<()> {
    let v = build_vnet(full_cone(), full_cone()).await?;
    let a = agent_on(&v.net0, vec![stun_url()], None).await?;
    let candidates = gather_all(&a).await?;
    let ours = candidates
        .iter()
        .find(|c| c.candidate_type() == crate::candidate::CandidateType::ServerReflexive)
        .ok_or_else(|| Error::Other("no server reflexive candidate".to_owned()))?;
    a.internal
        .set_remote_credentials("someone".to_owned(), "a-password-of-the-peer".to_owned())
        .await?;
    a.internal.started_ch_tx.lock().await.take();

    let stranger = v
        .net1
        .bind(SocketAddr::new(VNET_LOCAL_IPB.parse().unwrap(), 0))
        .await?;
    for _ in 0..5 {
        stranger.send_to(b"hello", ours.addr()).await?;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let known: usize = a
        .internal
        .socket_paths
        .lock()
        .values()
        .map(|path| path.arrived_from.len())
        .sum();
    assert_eq!(known, 0, "a stranger's packets are remembered");
    a.close().await?;
    v.close().await?;
    Ok(())
}

#[tokio::test]
async fn test_closing_lets_go_of_the_sockets() -> Result<()> {
    let agent = Agent::new(AgentConfig::default()).await?;
    let (local, held) = loopback_candidate().await?;
    agent.internal.add_candidate(&local).await?;
    let remote = CandidateHostConfig {
        base_config: base("127.0.0.1", 9),
        ..Default::default()
    }
    .new_candidate_host()?;
    agent
        .internal
        .add_remote_candidate(&(Arc::new(remote) as Arc<dyn Candidate + Send + Sync>))
        .await;
    let pair = agent.internal.agent_conn.checklist.lock().await[0].clone();
    agent.internal.set_selected_pair(Some(pair)).await;
    drop(local);

    agent.close().await?;
    wait_until(Duration::from_secs(2), "the socket to be let go", || {
        held.upgrade().is_none()
    })
    .await
}

// Gathering takes seconds when a server does not answer, and the session can be over by then.
#[tokio::test]
async fn test_a_candidate_that_comes_after_the_close_is_not_kept() -> Result<()> {
    let agent = Agent::new(AgentConfig::default()).await?;
    agent.close().await?;
    let (late, held) = loopback_candidate().await?;
    assert!(agent.internal.add_candidate(&late).await.is_err());
    late.close().await?;
    drop(late);
    wait_until(Duration::from_secs(2), "the socket to be let go", || {
        held.upgrade().is_none()
    })
    .await
}
