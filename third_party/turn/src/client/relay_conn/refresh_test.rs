// The permission and channel refresh of the client, against a fake server that answers the way
// RFC 8656 describes: a request that names a refused peer fails as a whole. The answers are built
// with the stun crate. The clock is tokio's, paused, so the lifetimes of the fake server and of the
// client move together.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr};

use super::*;
use crate::error::Result;

/// RFC 8656 Section 9.2: a permission lasts five minutes.
const PERMISSION_LIFETIME: Duration = Duration::from_secs(300);
/// RFC 8656 Section 12: a channel binding lasts ten minutes.
const CHANNEL_LIFETIME: Duration = Duration::from_secs(600);

#[derive(Default)]
struct FakeServer {
    refused: HashSet<IpAddr>,
    stale_once: HashSet<IpAddr>,
    failing_once: HashSet<IpAddr>,
    permitted: HashMap<IpAddr, Instant>,
    channels: HashMap<SocketAddr, Instant>,
    requests: Vec<(Method, Vec<SocketAddr>)>,
}

impl FakeServer {
    fn is_permitted(&self, peer: IpAddr) -> bool {
        self.permitted
            .get(&peer)
            .is_some_and(|expiry| *expiry > Instant::now())
    }

    fn is_channel_bound(&self, peer: SocketAddr) -> bool {
        self.channels
            .get(&peer)
            .is_some_and(|expiry| *expiry > Instant::now())
    }

    fn channel_requests(&self) -> usize {
        self.requests
            .iter()
            .filter(|(method, _)| *method == METHOD_CHANNEL_BIND)
            .count()
    }
}

#[async_trait]
impl RelayConnObserver for FakeServer {
    fn turn_server_addr(&self) -> String {
        "192.0.2.1:3478".to_owned()
    }

    fn username(&self) -> Username {
        Username::new(ATTR_USERNAME, "user".to_owned())
    }

    fn realm(&self) -> Realm {
        Realm::new(ATTR_REALM, "realm".to_owned())
    }

    async fn write_to(&self, data: &[u8], _to: &str) -> std::result::Result<usize, util::Error> {
        Ok(data.len())
    }

    async fn perform_transaction(
        &mut self,
        msg: &Message,
        _to: &str,
        _ignore_result: bool,
    ) -> Result<TransactionResult> {
        let peers = request_peers(msg)?;
        self.requests.push((msg.typ.method, peers.clone()));
        // Permissions are per IP address (RFC 8656 Section 9.1), so the fake keys them by IP.
        let ips: Vec<IpAddr> = peers.iter().map(SocketAddr::ip).collect();
        if ips.iter().any(|ip| self.failing_once.remove(ip)) {
            return Err(Error::ErrAllRetransmissionsFailed);
        }
        if ips.iter().any(|ip| self.stale_once.remove(ip)) {
            return respond(msg, CLASS_ERROR_RESPONSE, Some(CODE_STALE_NONCE));
        }
        if ips.iter().any(|ip| self.refused.contains(ip)) {
            return respond(msg, CLASS_ERROR_RESPONSE, Some(CODE_BAD_REQUEST));
        }
        if msg.typ.method == METHOD_CHANNEL_BIND {
            for peer in peers {
                self.channels
                    .insert(peer, Instant::now() + CHANNEL_LIFETIME);
            }
        } else {
            for ip in ips {
                self.permitted
                    .insert(ip, Instant::now() + PERMISSION_LIFETIME);
            }
        }
        respond(msg, CLASS_SUCCESS_RESPONSE, None)
    }
}

/// The XOR-PEER-ADDRESS values of a request, one per attribute.
fn request_peers(request: &Message) -> Result<Vec<SocketAddr>> {
    request
        .attributes
        .0
        .iter()
        .filter(|attr| attr.typ == ATTR_XOR_PEER_ADDRESS)
        .map(|attr| {
            // XOR-PEER-ADDRESS is decoded with the transaction id of the request.
            let mut one = Message::new();
            one.transaction_id = request.transaction_id;
            one.add(ATTR_XOR_PEER_ADDRESS, &attr.value);
            let mut peer = proto::peeraddr::PeerAddress {
                ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                port: 0,
            };
            peer.get_from(&one)?;
            Ok(SocketAddr::new(peer.ip, peer.port))
        })
        .collect()
}

fn respond(
    request: &Message,
    class: MessageClass,
    error: Option<ErrorCode>,
) -> Result<TransactionResult> {
    let mut setters: Vec<Box<dyn Setter>> = vec![
        Box::new(request.transaction_id),
        Box::new(MessageType::new(request.typ.method, class)),
    ];
    if let Some(code) = error {
        setters.push(Box::new(ErrorCodeAttribute {
            code,
            reason: b"refused".to_vec(),
        }));
    }
    let mut msg = Message::new();
    msg.build(&setters)?;
    Ok(TransactionResult {
        msg,
        ..Default::default()
    })
}

/// A peer in 203.0.113.0/24, the range RFC 5737 reserves for documentation.
fn peer(last_octet: u8) -> SocketAddr {
    SocketAddr::new(Ipv4Addr::new(203, 0, 113, last_octet).into(), 5000)
}

async fn client(server: &Arc<Mutex<FakeServer>>) -> RelayConnInternal<FakeServer> {
    let config = RelayConnConfig {
        relayed_addr: SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0),
        integrity: MessageIntegrity::default(),
        nonce: Nonce::new(ATTR_NONCE, "nonce".to_owned()),
        lifetime: Duration::from_secs(600),
        binding_mgr: Arc::new(Mutex::new(BindingManager::new())),
        read_ch_rx: Arc::new(Mutex::new(mpsc::channel(1).1)),
    };
    RelayConnInternal::new(Arc::clone(server), config)
}

/// Makes a permission the way `send_to` does, and marks it permitted.
async fn permit(client: &mut RelayConnInternal<FakeServer>, peer: SocketAddr) -> Result<()> {
    let perm = Arc::new(Permission::default());
    client.perm_map.insert(&peer, Arc::clone(&perm));
    client.create_permissions(&[peer]).await?;
    perm.set_state(PermState::Permitted);
    Ok(())
}

/// Binds a channel to `peer` the way `send_to` does, and marks the binding ready now.
async fn bind_channel(client: &mut RelayConnInternal<FakeServer>, peer: SocketAddr) -> Result<()> {
    let number = client
        .binding_mgr
        .lock()
        .await
        .create(peer)
        .ok_or(Error::ErrChannelBindNotFound)?
        .number;
    RelayConnInternal::bind(
        Arc::clone(&client.obs),
        peer,
        number,
        client.nonce.clone(),
        client.integrity.clone(),
    )
    .await?;
    let mut bm = client.binding_mgr.lock().await;
    let binding = bm.get_by_addr(&peer).ok_or(Error::ErrChannelBindNotFound)?;
    binding.set_state(BindingState::Ready);
    binding.set_refreshed_at(Instant::now());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_refused_peer_is_dropped_and_the_others_are_refreshed() -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let mut client = client(&server).await;
    let (a, b, c) = (peer(1), peer(2), peer(3));
    for p in [a, b, c] {
        permit(&mut client, p).await?;
    }
    server.lock().await.refused.insert(c.ip());
    tokio::time::advance(Duration::from_secs(120)).await;
    let before = server.lock().await.requests.len();

    client.on_timeout(TimerIdRefresh::Perms).await;

    assert!(client.perm_map.find(&a).is_some() && client.perm_map.find(&b).is_some());
    assert!(
        client.perm_map.find(&c).is_none(),
        "the refused peer is dropped"
    );
    let s = server.lock().await;
    assert_eq!(s.requests.len() - before, 3, "one request per peer");
    assert_eq!(s.permitted[&a.ip()], Instant::now() + PERMISSION_LIFETIME);
    assert_eq!(s.permitted[&b.ip()], Instant::now() + PERMISSION_LIFETIME);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_peer_refused_later_does_not_take_the_others_permissions_away() -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let mut client = client(&server).await;
    let (a, b, c) = (peer(1), peer(2), peer(3));
    for p in [a, b, c] {
        permit(&mut client, p).await?;
    }
    server.lock().await.refused.insert(c.ip());
    for _ in 0..2 {
        tokio::time::advance(Duration::from_secs(120)).await;
        client.on_timeout(TimerIdRefresh::Perms).await;
    }
    tokio::time::advance(Duration::from_secs(120)).await;

    let s = server.lock().await;
    assert!(
        s.is_permitted(a.ip()),
        "A is still permitted 360 s after the start"
    );
    assert!(
        s.is_permitted(b.ip()),
        "B is still permitted 360 s after the start"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_peer_whose_request_gets_no_answer_is_kept_and_refreshed_next_time() -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let mut client = client(&server).await;
    let (a, b) = (peer(1), peer(2));
    for p in [a, b] {
        permit(&mut client, p).await?;
    }
    server.lock().await.failing_once.insert(a.ip());
    tokio::time::advance(Duration::from_secs(120)).await;

    client.on_timeout(TimerIdRefresh::Perms).await;

    assert!(
        client.perm_map.find(&a).is_some(),
        "a lost request keeps the peer"
    );
    assert_eq!(
        server.lock().await.permitted[&b.ip()],
        Instant::now() + PERMISSION_LIFETIME,
        "the other peer is refreshed in the same period"
    );
    tokio::time::advance(Duration::from_secs(120)).await;

    client.on_timeout(TimerIdRefresh::Perms).await;

    assert_eq!(
        server.lock().await.permitted[&a.ip()],
        Instant::now() + PERMISSION_LIFETIME,
        "and the peer is refreshed in the next period"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_stale_nonce_is_answered_by_the_same_peer_again() -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let mut client = client(&server).await;
    let (a, b) = (peer(1), peer(2));
    for p in [a, b] {
        permit(&mut client, p).await?;
    }
    server.lock().await.stale_once.insert(a.ip());
    tokio::time::advance(Duration::from_secs(120)).await;
    let before = server.lock().await.requests.len();

    client.on_timeout(TimerIdRefresh::Perms).await;

    let s = server.lock().await;
    let asked_about_a = s.requests[before..]
        .iter()
        .filter(|(_, peers)| peers.iter().any(|p| p.ip() == a.ip()))
        .count();
    assert_eq!(asked_about_a, 2, "A is asked again after the stale nonce");
    assert_eq!(s.permitted[&a.ip()], Instant::now() + PERMISSION_LIFETIME);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_channel_bound_more_than_five_minutes_ago_is_bound_again_before_it_expires() -> Result<()>
{
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let mut client = client(&server).await;
    let a = peer(1);
    bind_channel(&mut client, a).await?;
    tokio::time::advance(Duration::from_secs(301)).await;

    client.on_timeout(TimerIdRefresh::Perms).await;
    tokio::time::advance(Duration::from_secs(300)).await;

    assert!(
        server.lock().await.is_channel_bound(a),
        "the channel is bound again before the first binding ran out"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_recently_bound_channel_is_not_bound_again() -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let mut client = client(&server).await;
    bind_channel(&mut client, peer(1)).await?;
    tokio::time::advance(Duration::from_secs(120)).await;

    client.on_timeout(TimerIdRefresh::Perms).await;

    assert_eq!(
        server.lock().await.channel_requests(),
        1,
        "only the first bind"
    );
    Ok(())
}
