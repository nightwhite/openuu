//! Released-versus-changed connectivity matrix. Ignored by default, because it takes minutes:
//! `cargo test --lib print_connectivity_matrix -- --ignored --nocapture`.
//!
//! Each row puts a controlling agent behind one NAT kind and a controlled agent behind another,
//! over a WAN with a one-way delay. A pair counts as direct when both sides have selected a pair with
//! no relayed candidate within `SETTLE_LIMIT` of connecting: a pair may start on a relay and move to a
//! direct one.

use std::sync::Arc;

use tokio::sync::{mpsc, Mutex};
use tokio::time::{Duration, Instant};
use util::vnet::net::{self, NetConfig};
use util::vnet::{nat, router};

use super::agent_vnet_test::VNet;
use super::agent_vnet_test::*;
use super::*;
use crate::candidate::CandidatePair;
use crate::error::Result;
use crate::url::{ProtoType, SchemeType, Url};

/// One-way delay that the WAN router adds to every packet it forwards.
const WAN_DELAY: Duration = Duration::from_millis(10);
/// How long a pair may take to connect after its candidates are exchanged.
const CONNECT_LIMIT: Duration = Duration::from_secs(20);
/// How long a pair may take from its first gathering to its connection, before it is given up.
const SETUP_LIMIT: Duration = Duration::from_secs(60);
/// How long after connecting a relayed pair may still move to a direct one.
const SETTLE_LIMIT: Duration = Duration::from_secs(3);

fn nat_kinds() -> [(&'static str, nat::NatType); 4] {
    let kind = |mapping, filtering| nat::NatType {
        mapping_behavior: mapping,
        filtering_behavior: filtering,
        ..Default::default()
    };
    use nat::EndpointDependencyType::{
        EndpointAddrDependent, EndpointAddrPortDependent, EndpointIndependent,
    };
    [
        ("full cone", kind(EndpointIndependent, EndpointIndependent)),
        (
            "restricted",
            kind(EndpointIndependent, EndpointAddrDependent),
        ),
        (
            "port-restricted",
            kind(EndpointIndependent, EndpointAddrPortDependent),
        ),
        (
            "symmetric",
            kind(EndpointAddrPortDependent, EndpointAddrPortDependent),
        ),
    ]
}

/// Two LANs behind NATs of the given kinds, with the WAN delayed, and the STUN and TURN server.
async fn delayed_vnet(nat_a: nat::NatType, nat_b: nat::NatType) -> Result<VNet> {
    let wan = Arc::new(Mutex::new(router::Router::new(router::RouterConfig {
        cidr: "0.0.0.0/0".to_owned(),
        min_delay: WAN_DELAY,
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
        nat_type: Some(nat_a),
        ..Default::default()
    })?));
    let net0 = Arc::new(net::Net::new(Some(NetConfig {
        static_ips: vec![VNET_LOCAL_IPA.to_owned()],
        ..Default::default()
    })));
    connect_net2router(&net0, &lan0).await?;
    connect_router2router(&lan0, &wan).await?;

    let lan1 = Arc::new(Mutex::new(router::Router::new(router::RouterConfig {
        static_ips: vec![VNET_GLOBAL_IPB.to_owned()],
        cidr: format!("{VNET_LOCAL_IPB}/{VNET_LOCAL_SUBNET_MASK_B}"),
        nat_type: Some(nat_b),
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

fn turn_url() -> Url {
    Url {
        scheme: SchemeType::Turn,
        host: VNET_STUN_SERVER_IP.to_owned(),
        port: VNET_STUN_SERVER_PORT,
        username: "user".to_owned(),
        password: "pass".to_owned(),
        proto: ProtoType::Udp,
    }
}

fn stun_url() -> Url {
    Url {
        scheme: SchemeType::Stun,
        host: VNET_STUN_SERVER_IP.to_owned(),
        port: VNET_STUN_SERVER_PORT,
        proto: ProtoType::Udp,
        ..Default::default()
    }
}

fn is_relayed(p: &CandidatePair) -> bool {
    p.local.candidate_type() == crate::candidate::CandidateType::Relay
        || p.remote.candidate_type() == crate::candidate::CandidateType::Relay
}

/// Whether both sides have a selected pair with no relayed candidate.
fn both_direct(a: &Agent, b: &Agent) -> bool {
    match (
        a.internal.agent_conn.get_selected_pair(),
        b.internal.agent_conn.get_selected_pair(),
    ) {
        (Some(pa), Some(pb)) => !is_relayed(&pa) && !is_relayed(&pb),
        _ => false,
    }
}

/// Connects one pair. Returns how long the connection took after the candidates were exchanged
/// (None when it did not connect in time), and how long until both sides were direct (None when
/// they were not within `SETTLE_LIMIT` of connecting).
async fn connect_pair(
    nat_a: nat::NatType,
    nat_b: nat::NatType,
) -> Result<(Option<Duration>, Option<Duration>)> {
    let v = delayed_vnet(nat_a, nat_b).await?;
    let urls = vec![stun_url(), turn_url()];
    let agent = |net: &Arc<net::Net>| AgentConfig {
        urls: urls.clone(),
        network_types: supported_network_types(),
        multicast_dns_mode: MulticastDnsMode::Disabled,
        net: Some(Arc::clone(net)),
        ..Default::default()
    };
    let a = Arc::new(Agent::new(agent(&v.net0)).await?);
    let b = Arc::new(Agent::new(agent(&v.net1)).await?);
    gather_and_exchange_candidates(&a, &b).await?;

    let (a_notifier, mut a_connected) = on_connected();
    a.on_connection_state_change(a_notifier);
    let (b_notifier, mut b_connected) = on_connected();
    b.on_connection_state_change(b_notifier);

    let (a_ufrag, a_pwd) = a.get_local_user_credentials().await;
    let (b_ufrag, b_pwd) = b.get_local_user_credentials().await;
    let (_a_cancel, a_cancel_rx) = mpsc::channel::<()>(1);
    let (_b_cancel, b_cancel_rx) = mpsc::channel::<()>(1);
    let a_task = Arc::clone(&a);
    tokio::spawn(async move { a_task.accept(a_cancel_rx, b_ufrag, b_pwd).await });
    let b_task = Arc::clone(&b);
    let started = Instant::now();
    tokio::spawn(async move { b_task.dial(b_cancel_rx, a_ufrag, a_pwd).await });

    let both = async {
        let _ = a_connected.recv().await;
        let _ = b_connected.recv().await;
    };
    let elapsed = tokio::time::timeout(CONNECT_LIMIT, both)
        .await
        .ok()
        .map(|_| started.elapsed());
    let direct_after = match elapsed {
        Some(_) => {
            let until = Instant::now() + SETTLE_LIMIT;
            loop {
                if both_direct(&a, &b) {
                    break Some(started.elapsed());
                }
                if Instant::now() >= until {
                    break None;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        None => None,
    };

    a.close().await?;
    b.close().await?;
    v.close().await?;
    Ok((elapsed, direct_after))
}

fn yes_no(yes: bool) -> &'static str {
    if yes {
        "yes"
    } else {
        "no"
    }
}

#[tokio::test]
#[ignore]
async fn print_connectivity_matrix() -> Result<()> {
    println!("| controlling NAT | controlled NAT | direct | connected after | direct after |");
    println!("|---|---|---|---|---|");
    for (name_a, nat_a) in nat_kinds() {
        for (name_b, nat_b) in nat_kinds() {
            println!("# {name_a} controlling, {name_b} controlled");
            let row = match tokio::time::timeout(SETUP_LIMIT, connect_pair(nat_a, nat_b)).await {
                Ok(Ok((Some(connected), direct_after))) => format!(
                    "| {name_a} | {name_b} | {} | {} ms | {} |",
                    yes_no(direct_after.is_some()),
                    connected.as_millis(),
                    direct_after.map_or("-".to_owned(), |d| format!("{} ms", d.as_millis()))
                ),
                Ok(Ok((None, _))) => format!(
                    "| {name_a} | {name_b} | no | not connected in {} s | - |",
                    CONNECT_LIMIT.as_secs()
                ),
                Ok(Err(err)) => return Err(err),
                Err(_) => format!(
                    "| {name_a} | {name_b} | - | no result within {} s | - |",
                    SETUP_LIMIT.as_secs()
                ),
            };
            println!("{row}");
        }
    }
    Ok(())
}
