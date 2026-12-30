//! A TURN server that is reached over TCP only, for a network that lets no UDP out.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use tokio::net::{TcpListener, UdpSocket};
use tokio::time::{timeout, Duration};
use turn::relay::relay_static::RelayAddressGeneratorStatic;
use turn::server::config::{ConnConfig, ServerConfig};
use turn::server::Server;
use util::vnet::net::Net;
use util::Conn;

use super::agent_vnet_test::TestAuthHandler;
use super::*;
use crate::candidate::CandidateType;
use crate::error::Result;
use crate::turn_tcp::{dial, FramedConn};
use crate::url::{ProtoType, SchemeType};

const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// A TURN server for the first TCP connection to the port it returns. It listens on IPv4 only, as
/// "localhost" has an IPv6 address too.
async fn tcp_turn_server() -> (u16, tokio::task::JoinHandle<Server>) {
    let listener = TcpListener::bind((LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (stream, peer) = listener.accept().await.unwrap();
        let local = stream.local_addr().unwrap();
        Server::new(ServerConfig {
            conn_configs: vec![ConnConfig {
                conn: Arc::new(FramedConn::new(stream, local, peer)),
                relay_addr_generator: Box::new(RelayAddressGeneratorStatic {
                    relay_address: LOCALHOST,
                    address: LOCALHOST.to_string(),
                    net: Arc::new(Net::new(None)),
                }),
            }],
            realm: "webrtc.rs".to_owned(),
            auth_handler: Arc::new(TestAuthHandler::new()),
            channel_bind_timeout: Duration::from_secs(0),
            alloc_close_notify: None,
        })
        .await
        .unwrap()
    });
    (port, server)
}

fn tcp_url(port: u16) -> Url {
    Url {
        scheme: SchemeType::Turn,
        host: "localhost".to_owned(),
        port,
        username: "user".to_owned(),
        password: "pass".to_owned(),
        proto: ProtoType::Tcp,
    }
}

#[tokio::test]
async fn test_a_relay_is_gathered_over_tcp_when_udp_gave_none() -> Result<()> {
    let (port, _server) = tcp_turn_server().await;
    let agent = Agent::new(AgentConfig::default()).await?;

    Agent::gather_candidates_relay(
        vec![tcp_url(port)],
        Arc::new(Net::new(None)),
        Arc::clone(&agent.internal),
        HashSet::new(),
    )
    .await;

    let kinds: Vec<_> = agent
        .get_local_candidates()
        .await?
        .iter()
        .map(|c| c.candidate_type())
        .collect();
    assert_eq!(kinds, [CandidateType::Relay]);
    agent.close().await
}

#[tokio::test]
async fn test_data_of_any_length_crosses_a_relay_over_tcp_both_ways() -> Result<()> {
    let (port, _server) = tcp_turn_server().await;
    let conn = dial(&tcp_url(port)).await?;
    let client = turn::client::Client::new(turn::client::ClientConfig {
        stun_serv_addr: String::new(),
        turn_serv_addr: conn.remote_addr().unwrap().to_string(),
        username: "user".to_owned(),
        password: "pass".to_owned(),
        realm: String::new(),
        software: String::new(),
        rto_in_ms: 0,
        conn,
        vnet: None,
    })
    .await?;
    client.listen().await?;
    let relay = client.allocate().await?;
    let peer = UdpSocket::bind((LOCALHOST, 0)).await.unwrap();

    // The client moves from indications to a channel while these go out: ChannelData of 1 to 9
    // bytes needs every padding there is.
    let mut buf = [0u8; 64];
    for round in 0..45u8 {
        let message = vec![round; usize::from(round % 9) + 1];
        relay.send_to(&message, peer.local_addr().unwrap()).await?;
        let (n, from) = timeout(Duration::from_secs(5), peer.recv_from(&mut buf))
            .await
            .expect("the message did not reach the peer")
            .unwrap();
        assert_eq!(buf[..n], message[..], "round {round}, to the peer");
        assert_eq!(from, relay.local_addr()?);

        peer.send_to(&message, from).await.unwrap();
        let (n, from): (usize, SocketAddr) =
            timeout(Duration::from_secs(5), relay.recv_from(&mut buf))
                .await
                .expect("the answer did not come back")?;
        assert_eq!(buf[..n], message[..], "round {round}, from the peer");
        assert_eq!(from, peer.local_addr().unwrap());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    client.close().await?;
    Ok(())
}
