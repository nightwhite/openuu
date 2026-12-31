use std::result::Result;

use turn::auth::AuthHandler;

use super::*;
use crate::agent::agent_config::AgentConfig;
use crate::agent::agent_vnet_test::{
    build_vnet, connect_with_vnet, on_connected, VNET_STUN_SERVER_IP, VNET_STUN_SERVER_PORT,
};
use crate::agent::Agent;
use crate::error::Error;
use crate::url::{ProtoType, SchemeType, Url};

pub(crate) struct OptimisticAuthHandler;

impl AuthHandler for OptimisticAuthHandler {
    fn auth_handle(
        &self,
        _username: &str,
        _realm: &str,
        _src_addr: SocketAddr,
    ) -> Result<Vec<u8>, turn::Error> {
        Ok(turn::auth::generate_auth_key(
            "username",
            "webrtc.rs",
            "password",
        ))
    }
}

#[tokio::test]
async fn test_relay_only_connection() -> Result<(), Error> {
    // The relays are allocated on the vnet TURN server, whose relay address is global. A relayed
    // candidate is paired only with global unicast addresses (ICE brief, item 7), so a relay on
    // loopback would never be paired.
    let nat_type = util::vnet::nat::NatType {
        mapping_behavior: util::vnet::nat::EndpointDependencyType::EndpointIndependent,
        filtering_behavior: util::vnet::nat::EndpointDependencyType::EndpointIndependent,
        ..Default::default()
    };
    let v = build_vnet(nat_type, nat_type).await?;
    let turn = Url {
        scheme: SchemeType::Turn,
        host: VNET_STUN_SERVER_IP.to_owned(),
        port: VNET_STUN_SERVER_PORT,
        username: "user".to_owned(),
        password: "pass".to_owned(),
        proto: ProtoType::Udp,
    };

    let cfg0 = AgentConfig {
        network_types: supported_network_types(),
        urls: vec![turn.clone()],
        candidate_types: vec![CandidateType::Relay],
        net: Some(Arc::clone(&v.net0)),
        ..Default::default()
    };

    let a_agent = Arc::new(Agent::new(cfg0).await?);
    let (a_notifier, mut a_connected) = on_connected();
    a_agent.on_connection_state_change(a_notifier);

    let cfg1 = AgentConfig {
        network_types: supported_network_types(),
        urls: vec![turn],
        candidate_types: vec![CandidateType::Relay],
        net: Some(Arc::clone(&v.net1)),
        ..Default::default()
    };

    let b_agent = Arc::new(Agent::new(cfg1).await?);
    let (b_notifier, mut b_connected) = on_connected();
    b_agent.on_connection_state_change(b_notifier);

    connect_with_vnet(&a_agent, &b_agent).await?;

    let _ = a_connected.recv().await;
    let _ = b_connected.recv().await;

    a_agent.close().await?;
    b_agent.close().await?;
    v.close().await?;

    Ok(())
}
