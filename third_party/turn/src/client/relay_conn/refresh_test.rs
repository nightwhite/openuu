// The permission and channel refresh of the client, against a fake server that answers the way
// RFC 8656 describes: a request that names a refused peer fails as a whole. The answers are built
// with the stun crate. The clock is tokio's, paused, so the lifetimes of the fake server and of the
// client move together.
//
// A request that got no answer comes back from the fake as Ok with an error inside, as the client's
// transactions return it. Only a request that could not be sent is an Err.
//
// The fake sits behind a lock, so that the test can look at it. It releases the lock while it holds
// a request, so that the test sees what the client does in the meantime.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};

use tokio::sync::Notify;

use super::*;
use crate::client::ClientInternal;
use crate::error::Result;
use crate::proto::chandata::ChannelData;
use crate::proto::channum::ChannelNumber;

/// RFC 8656 Section 9.2: a permission lasts five minutes.
const PERMISSION_LIFETIME: Duration = Duration::from_secs(300);
/// RFC 8656 Section 12: a channel binding lasts ten minutes.
const CHANNEL_LIFETIME: Duration = Duration::from_secs(600);

/// What the fake answers to one request.
#[derive(Clone, Copy)]
enum Answer {
    /// The success response.
    Success,
    /// An error response, with its code if it has one.
    Error(Option<ErrorCode>),
    /// No response: the transaction runs out of retransmissions.
    NoAnswer,
    /// The request cannot be sent.
    NotSent,
}

/// A request the test holds: the fake reports that it has arrived, then waits until it is released.
#[derive(Default)]
struct Hold {
    arrived: Notify,
    released: Notify,
}

#[derive(Default)]
struct FakeServer {
    /// Answers to the CreatePermission requests that name a peer, in order. The last one repeats.
    permission_answers: HashMap<IpAddr, Vec<Answer>>,
    /// Answers to the ChannelBind requests that name a peer, in order. The last one repeats.
    bind_answers: HashMap<IpAddr, Vec<Answer>>,
    /// Answers to the Refresh requests, in order. The last one repeats.
    refresh_answers: Vec<Answer>,
    /// The nonce a request has to carry, if the server looks at it. It answers another one with 438 and this one.
    nonce: Option<String>,
    /// Holds the next CreatePermission that names a peer.
    hold_permission: HashMap<IpAddr, Arc<Hold>>,
    /// Holds the next ChannelBind that names a peer.
    hold_bind: HashMap<IpAddr, Arc<Hold>>,
    /// Holds the next Refresh.
    hold_refresh: Option<Arc<Hold>>,
    permitted: HashMap<IpAddr, Instant>,
    channels: HashMap<SocketAddr, Instant>,
    requests: Vec<(Method, Vec<SocketAddr>)>,
    /// The datagrams the client wrote to the server: Send indications and channel data.
    writes: std::sync::Mutex<Vec<Vec<u8>>>,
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

/// The next answer of a list: the first ones in order, then the last one for ever.
fn next_answer(answers: &mut Vec<Answer>) -> Answer {
    if answers.len() > 1 {
        answers.remove(0)
    } else {
        answers[0]
    }
}

#[async_trait]
impl RelayConnObserver for Mutex<FakeServer> {
    fn turn_server_addr(&self) -> String {
        "192.0.2.1:3478".to_owned()
    }

    fn username(&self) -> Username {
        Username::new(ATTR_USERNAME, "user".to_owned())
    }

    async fn realm(&self) -> Realm {
        Realm::new(ATTR_REALM, "realm".to_owned())
    }

    async fn write_to(&self, data: &[u8], _to: &str) -> std::result::Result<usize, util::Error> {
        self.lock().await.writes.lock().unwrap().push(data.to_vec());
        Ok(data.len())
    }

    async fn perform_transaction(
        &self,
        msg: &Message,
        _to: &str,
        _ignore_result: bool,
    ) -> Result<TransactionResult> {
        let peers = request_peers(msg)?;
        // Permissions are per IP address (RFC 8656 Section 9.1), so the fake keys them by IP.
        let ip = peers.first().map(SocketAddr::ip);
        let hold = {
            let mut server = self.lock().await;
            server.requests.push((msg.typ.method, peers.clone()));
            match (msg.typ.method, ip) {
                (METHOD_CREATE_PERMISSION, Some(ip)) => server.hold_permission.remove(&ip),
                (METHOD_CHANNEL_BIND, Some(ip)) => server.hold_bind.remove(&ip),
                (METHOD_REFRESH, _) => server.hold_refresh.take(),
                _ => None,
            }
        };
        if let Some(hold) = hold {
            hold.arrived.notify_one();
            hold.released.notified().await;
        }

        let mut server = self.lock().await;
        if let Some(nonce) = server.nonce.clone() {
            if Nonce::get_from_as(msg, ATTR_NONCE)?.text != nonce {
                return respond(
                    msg,
                    CLASS_ERROR_RESPONSE,
                    Some(CODE_STALE_NONCE),
                    Some(nonce),
                );
            }
        }
        let answers = match (msg.typ.method, ip) {
            (METHOD_CREATE_PERMISSION, Some(ip)) => server.permission_answers.get_mut(&ip),
            (METHOD_CHANNEL_BIND, Some(ip)) => server.bind_answers.get_mut(&ip),
            (METHOD_REFRESH, _) if !server.refresh_answers.is_empty() => {
                Some(&mut server.refresh_answers)
            }
            _ => None,
        };
        match answers.map_or(Answer::Success, next_answer) {
            Answer::NotSent => Err(Error::Util(util::Error::Other(
                "the request was not sent".to_owned(),
            ))),
            Answer::NoAnswer => Ok(TransactionResult {
                err: Some(Error::ErrAllRetransmissionsFailed),
                ..Default::default()
            }),
            Answer::Error(code) => respond(msg, CLASS_ERROR_RESPONSE, code, None),
            Answer::Success => {
                if msg.typ.method == METHOD_CHANNEL_BIND {
                    for peer in &peers {
                        server
                            .channels
                            .insert(*peer, Instant::now() + CHANNEL_LIFETIME);
                    }
                } else if msg.typ.method == METHOD_CREATE_PERMISSION {
                    for peer in &peers {
                        server
                            .permitted
                            .insert(peer.ip(), Instant::now() + PERMISSION_LIFETIME);
                    }
                }
                respond(msg, CLASS_SUCCESS_RESPONSE, None, None)
            }
        }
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
    nonce: Option<String>,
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
    if let Some(nonce) = nonce {
        setters.push(Box::new(Nonce::new(ATTR_NONCE, nonce)));
    }
    if request.typ.method == METHOD_REFRESH && class == CLASS_SUCCESS_RESPONSE {
        setters.push(Box::new(proto::lifetime::Lifetime(Duration::from_secs(
            600,
        ))));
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

fn config(binding_mgr: Arc<Mutex<BindingManager>>) -> RelayConnConfig {
    RelayConnConfig {
        relayed_addr: SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0),
        integrity: MessageIntegrity::default(),
        nonce: Nonce::new(ATTR_NONCE, "nonce".to_owned()),
        lifetime: Duration::from_secs(600),
        binding_mgr,
        read_ch_rx: Arc::new(Mutex::new(mpsc::channel(1).1)),
    }
}

/// A relay connection without timers, which the test refreshes by calling its handler.
async fn client(server: &Arc<Mutex<FakeServer>>) -> Arc<RelayConnInternal<Mutex<FakeServer>>> {
    Arc::new(RelayConnInternal::new(
        Arc::clone(server),
        config(Arc::new(Mutex::new(BindingManager::new()))),
    ))
}

/// A relay connection with its timers running, and the binding table the test can look at.
async fn relay_conn(
    server: &Arc<Mutex<FakeServer>>,
) -> (RelayConn<Mutex<FakeServer>>, Arc<Mutex<BindingManager>>) {
    let bindings = Arc::new(Mutex::new(BindingManager::new()));
    let rc = RelayConn::new(Arc::clone(server), config(Arc::clone(&bindings))).await;
    (rc, bindings)
}

/// Sends `p` to `peer`. The send must finish while the server is still holding a request of the
/// test, so it fails if it has not finished within a second of paused time.
async fn send(
    rc: &RelayConn<Mutex<FakeServer>>,
    p: &[u8],
    peer: SocketAddr,
) -> std::result::Result<usize, util::Error> {
    tokio::time::timeout(Duration::from_secs(1), rc.send_to(p, peer))
        .await
        .expect("the send did not finish within a second")
}

/// Waits until the held request has reached the server.
async fn arrived(hold: &Hold) {
    tokio::time::timeout(Duration::from_secs(1), hold.arrived.notified())
        .await
        .expect("the held request never reached the server")
}

/// Lets the tasks that are ready run to their next wait. Unlike a sleep, this does not move the
/// paused clock.
async fn settle() {
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
}

/// How many requests of `method` the server has received.
async fn requests(server: &Arc<Mutex<FakeServer>>, method: Method) -> usize {
    server
        .lock()
        .await
        .requests
        .iter()
        .filter(|(m, _)| *m == method)
        .count()
}

/// The channel number and state of the binding of `addr`, if there is one.
async fn binding_of(
    bindings: &Arc<Mutex<BindingManager>>,
    addr: SocketAddr,
) -> Option<(u16, BindingState)> {
    let bm = bindings.lock().await;
    bm.find_by_addr(&addr).map(|b| (b.number, b.state()))
}

/// Whether the client holds a permission for the peer of `addr`.
async fn has_permission(client: &RelayConnInternal<Mutex<FakeServer>>, addr: SocketAddr) -> bool {
    client.perm_map.lock().await.find(&addr).is_some()
}

/// Makes a permission the way `send_to` does, and marks it permitted.
async fn permit(client: &RelayConnInternal<Mutex<FakeServer>>, peer: SocketAddr) -> Result<()> {
    let perm = Arc::new(Permission::default());
    client
        .perm_map
        .lock()
        .await
        .insert(&peer, Arc::clone(&perm));
    client.create_permissions(peer).await?;
    perm.set_state(PermState::Permitted);
    Ok(())
}

/// Binds a channel to `peer` the way `send_to` does, and marks the binding ready now.
async fn bind_channel(
    client: &RelayConnInternal<Mutex<FakeServer>>,
    peer: SocketAddr,
) -> Result<()> {
    let number = client
        .binding_mgr
        .lock()
        .await
        .create(peer)
        .ok_or(Error::ErrChannelBindNotFound)?
        .number;
    client.bind(peer, number).await?;
    let mut bm = client.binding_mgr.lock().await;
    let binding = bm.get_by_addr(&peer).ok_or(Error::ErrChannelBindNotFound)?;
    binding.set_state(BindingState::Ready);
    binding.set_refreshed_at(Instant::now());
    Ok(())
}

/// Asks for a permission that the server answers with `answer`, in two periods. The peer stays in
/// the permissions, and is asked again in each period.
async fn kept_and_asked_each_period(answer: Answer) -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let client = client(&server).await;
    let a = peer(1);
    permit(&client, a).await?;
    server
        .lock()
        .await
        .permission_answers
        .insert(a.ip(), vec![answer]);
    let before = requests(&server, METHOD_CREATE_PERMISSION).await;

    for _ in 0..2 {
        tokio::time::advance(Duration::from_secs(120)).await;
        client.on_timeout(TimerIdRefresh::Perms).await;
        assert!(
            has_permission(&client, a).await,
            "the peer stays in the permissions"
        );
    }

    assert_eq!(
        requests(&server, METHOD_CREATE_PERMISSION).await - before,
        2,
        "and is asked again in each period"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_refused_peer_is_dropped_and_the_others_are_refreshed() -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let client = client(&server).await;
    let (a, b, c) = (peer(1), peer(2), peer(3));
    for p in [a, b, c] {
        permit(&client, p).await?;
    }
    server
        .lock()
        .await
        .permission_answers
        .insert(c.ip(), vec![Answer::Error(Some(CODE_BAD_REQUEST))]);
    tokio::time::advance(Duration::from_secs(120)).await;
    let before = server.lock().await.requests.len();

    client.on_timeout(TimerIdRefresh::Perms).await;

    assert!(has_permission(&client, a).await && has_permission(&client, b).await);
    assert!(
        !has_permission(&client, c).await,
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
    let client = client(&server).await;
    let (a, b, c) = (peer(1), peer(2), peer(3));
    for p in [a, b, c] {
        permit(&client, p).await?;
    }
    server
        .lock()
        .await
        .permission_answers
        .insert(c.ip(), vec![Answer::Error(Some(CODE_BAD_REQUEST))]);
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
    let client = client(&server).await;
    let (a, b) = (peer(1), peer(2));
    for p in [a, b] {
        permit(&client, p).await?;
    }
    server
        .lock()
        .await
        .permission_answers
        .insert(a.ip(), vec![Answer::NoAnswer, Answer::Success]);
    tokio::time::advance(Duration::from_secs(120)).await;

    client.on_timeout(TimerIdRefresh::Perms).await;

    assert!(
        has_permission(&client, a).await,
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
    let client = client(&server).await;
    let (a, b) = (peer(1), peer(2));
    for p in [a, b] {
        permit(&client, p).await?;
    }
    server.lock().await.nonce = Some("fresh".to_owned());
    tokio::time::advance(Duration::from_secs(120)).await;
    let before = server.lock().await.requests.len();

    client.on_timeout(TimerIdRefresh::Perms).await;

    let s = server.lock().await;
    assert_eq!(
        s.requests.len() - before,
        3,
        "the first peer is asked again with the new nonce, which the other one starts with"
    );
    for p in [a, b] {
        assert_eq!(s.permitted[&p.ip()], Instant::now() + PERMISSION_LIFETIME);
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_channel_bind_with_a_stale_nonce_is_asked_again_with_the_new_one() -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let client = client(&server).await;
    let a = peer(1);
    permit(&client, a).await?;
    bind_channel(&client, a).await?;
    tokio::time::advance(Duration::from_secs(301)).await;
    server.lock().await.nonce = Some("fresh".to_owned());
    let before = requests(&server, METHOD_CHANNEL_BIND).await;

    client.send_to(&[1], a).await?;
    settle().await;

    assert_eq!(
        requests(&server, METHOD_CHANNEL_BIND).await - before,
        2,
        "the bind is asked again with the nonce of the answer"
    );
    let (_, state) = binding_of(&client.binding_mgr, a).await.unwrap();
    assert_eq!(state, BindingState::Ready, "and the channel stays in use");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_server_that_finds_every_nonce_stale_is_not_asked_with_each_packet() -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let (rc, bindings) = relay_conn(&server).await;
    let a = peer(1);
    server
        .lock()
        .await
        .bind_answers
        .insert(a.ip(), vec![Answer::Error(Some(CODE_STALE_NONCE))]);

    for n in 0..10 {
        send(&rc, &[n], a).await?;
        settle().await;
    }

    assert_eq!(
        requests(&server, METHOD_CHANNEL_BIND).await,
        usize::from(MAX_RETRY_ATTEMPTS)
    );
    let (_, state) = binding_of(&bindings, a).await.unwrap();
    assert_eq!(state, BindingState::Failed);
    Ok(())
}

/// Lets the allocation refresh run into `first`, and looks at when the server is asked again.
async fn asked_again_soon_after(first: Answer) -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    server.lock().await.refresh_answers = vec![first, first, Answer::Success];
    let (rc, _bindings) = relay_conn(&server).await;

    tokio::time::sleep(Duration::from_secs(301)).await;
    assert_eq!(requests(&server, METHOD_REFRESH).await, 1);
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!(
        requests(&server, METHOD_REFRESH).await,
        3,
        "asked every ten seconds until the refresh succeeds"
    );
    tokio::time::sleep(Duration::from_secs(290)).await;
    assert_eq!(
        requests(&server, METHOD_REFRESH).await,
        3,
        "and then after half the lifetime"
    );
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!(requests(&server, METHOD_REFRESH).await, 4);
    rc.close().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn an_allocation_refresh_without_an_answer_is_asked_again_within_seconds() -> Result<()> {
    asked_again_soon_after(Answer::NoAnswer).await
}

#[tokio::test(start_paused = true)]
async fn a_refused_allocation_refresh_is_not_taken_for_a_done_one() -> Result<()> {
    asked_again_soon_after(Answer::Error(Some(CODE_SERVER_ERROR))).await
}

#[tokio::test(start_paused = true)]
async fn an_allocation_refresh_with_a_stale_nonce_is_asked_again_with_the_new_one() -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let (rc, _bindings) = relay_conn(&server).await;
    server.lock().await.nonce = Some("fresh".to_owned());

    tokio::time::sleep(Duration::from_secs(301)).await;

    assert_eq!(requests(&server, METHOD_REFRESH).await, 2);
    tokio::time::sleep(Duration::from_secs(200)).await;
    assert_eq!(
        requests(&server, METHOD_REFRESH).await,
        2,
        "the second one succeeded"
    );
    rc.close().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_datagram_too_large_for_the_buffer_is_lost_and_the_next_one_is_read() -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let (tx, rx) = mpsc::channel(8);
    let config = RelayConnConfig {
        read_ch_rx: Arc::new(Mutex::new(rx)),
        ..config(Arc::new(Mutex::new(BindingManager::new())))
    };
    let rc = RelayConn::new(server, config).await;
    for len in [100, 3] {
        let datagram = InboundData {
            data: vec![7; len],
            from: peer(1),
        };
        assert!(tx.send(datagram).await.is_ok());
    }

    let mut buf = [0u8; 10];
    let (n, from) = rc.recv_from(&mut buf).await?;

    assert_eq!((n, from), (3, peer(1)));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_send_that_waited_for_a_permission_without_an_answer_asks_for_it_itself() -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let (rc, _bindings) = relay_conn(&server).await;
    let rc = Arc::new(rc);
    let a = peer(1);
    let hold = Arc::new(Hold::default());
    {
        let mut server = server.lock().await;
        server
            .permission_answers
            .insert(a.ip(), vec![Answer::NoAnswer, Answer::Success]);
        server.hold_permission.insert(a.ip(), Arc::clone(&hold));
    }
    let sending = |n: u8| {
        let rc = Arc::clone(&rc);
        tokio::spawn(async move { rc.send_to(&[n], a).await })
    };
    let first = sending(1);
    arrived(&hold).await;
    let second = sending(2);
    settle().await;
    assert_eq!(requests(&server, METHOD_CREATE_PERMISSION).await, 1);
    hold.released.notify_one();

    assert!(first.await.unwrap().is_err(), "the first one got no answer");
    second.await.unwrap()?;
    assert_eq!(requests(&server, METHOD_CREATE_PERMISSION).await, 2);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_channel_bound_more_than_five_minutes_ago_is_bound_again_before_it_expires() -> Result<()>
{
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let client = client(&server).await;
    let a = peer(1);
    bind_channel(&client, a).await?;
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
    let client = client(&server).await;
    bind_channel(&client, peer(1)).await?;
    tokio::time::advance(Duration::from_secs(120)).await;

    client.on_timeout(TimerIdRefresh::Perms).await;

    assert_eq!(
        server.lock().await.channel_requests(),
        1,
        "only the first bind"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_permission_answered_with_a_server_error_is_kept_and_asked_again() -> Result<()> {
    kept_and_asked_each_period(Answer::Error(Some(CODE_SERVER_ERROR))).await
}

#[tokio::test(start_paused = true)]
async fn a_permission_answered_with_401_is_kept_and_asked_again() -> Result<()> {
    kept_and_asked_each_period(Answer::Error(Some(CODE_UNAUTHORIZED))).await
}

#[tokio::test(start_paused = true)]
async fn a_permission_answered_with_an_error_without_a_code_is_kept_and_asked_again() -> Result<()>
{
    kept_and_asked_each_period(Answer::Error(None)).await
}

#[tokio::test(start_paused = true)]
async fn a_permission_refused_with_403_is_dropped() -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let client = client(&server).await;
    let a = peer(1);
    permit(&client, a).await?;
    server
        .lock()
        .await
        .permission_answers
        .insert(a.ip(), vec![Answer::Error(Some(CODE_FORBIDDEN))]);
    tokio::time::advance(Duration::from_secs(120)).await;

    client.on_timeout(TimerIdRefresh::Perms).await;

    assert!(!has_permission(&client, a).await, "a 403 refuses the peer");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_first_permission_answered_with_a_server_error_is_asked_again_by_the_refresh(
) -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let (rc, _bindings) = relay_conn(&server).await;
    let a = peer(1);
    server
        .lock()
        .await
        .permission_answers
        .insert(a.ip(), vec![Answer::Error(Some(CODE_SERVER_ERROR))]);
    assert!(
        send(&rc, &[1], a).await.is_err(),
        "the server's error fails the first send"
    );
    settle().await;

    tokio::time::advance(Duration::from_secs(120)).await;
    settle().await;

    assert_eq!(
        requests(&server, METHOD_CREATE_PERMISSION).await,
        2,
        "the periodic refresh asks for the peer again"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_first_permission_without_an_answer_is_not_taken_for_granted() -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let (rc, _bindings) = relay_conn(&server).await;
    let a = peer(1);
    server
        .lock()
        .await
        .permission_answers
        .insert(a.ip(), vec![Answer::NoAnswer, Answer::Success]);
    assert!(
        send(&rc, &[1], a).await.is_err(),
        "a CreatePermission without an answer fails the send"
    );

    send(&rc, &[2], a).await?;
    settle().await;

    assert_eq!(
        requests(&server, METHOD_CREATE_PERMISSION).await,
        2,
        "the next send asks again"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn concurrent_first_sends_to_a_peer_ask_for_one_permission() -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let (rc, _bindings) = relay_conn(&server).await;
    let rc = Arc::new(rc);
    let a = peer(1);
    let hold = Arc::new(Hold::default());
    server
        .lock()
        .await
        .hold_permission
        .insert(a.ip(), Arc::clone(&hold));

    let first = {
        let rc = Arc::clone(&rc);
        tokio::spawn(async move { rc.send_to(&[1], a).await })
    };
    arrived(&hold).await;
    let second = {
        let rc = Arc::clone(&rc);
        tokio::spawn(async move { rc.send_to(&[2], a).await })
    };
    settle().await;
    hold.released.notify_one();

    first.await.expect("the first send ran")?;
    second.await.expect("the second send ran")?;
    assert_eq!(
        requests(&server, METHOD_CREATE_PERMISSION).await,
        1,
        "one CreatePermission for the peer"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_refused_channel_bind_is_asked_again_by_the_periodic_refresh_and_not_by_each_packet(
) -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let (rc, _bindings) = relay_conn(&server).await;
    let a = peer(1);
    server
        .lock()
        .await
        .bind_answers
        .insert(a.ip(), vec![Answer::Error(Some(CODE_BAD_REQUEST))]);
    send(&rc, &[1], a).await?;
    settle().await;

    send(&rc, &[2], a).await?;
    send(&rc, &[3], a).await?;
    settle().await;
    assert_eq!(
        requests(&server, METHOD_CHANNEL_BIND).await,
        1,
        "a refused bind is not asked again with every packet"
    );

    tokio::time::advance(Duration::from_secs(120)).await;
    settle().await;
    assert_eq!(
        requests(&server, METHOD_CHANNEL_BIND).await,
        2,
        "the periodic refresh asks again"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_channel_bind_without_an_answer_keeps_its_number_and_the_next_send_binds_again(
) -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let (rc, bindings) = relay_conn(&server).await;
    let a = peer(1);
    server
        .lock()
        .await
        .bind_answers
        .insert(a.ip(), vec![Answer::NoAnswer, Answer::Success]);
    send(&rc, &[1], a).await?;
    settle().await;
    let (number, state) = binding_of(&bindings, a).await.expect("the binding is kept");
    assert_eq!(
        state,
        BindingState::Idle,
        "the binding waits for the next send"
    );

    send(&rc, &[2], a).await?;
    settle().await;

    assert_eq!(
        requests(&server, METHOD_CHANNEL_BIND).await,
        2,
        "the next send binds the channel again"
    );
    assert_eq!(
        binding_of(&bindings, a).await,
        Some((number, BindingState::Ready)),
        "under the same number"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_refresh_does_not_ask_again_while_a_send_is_creating_the_permission() -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let (rc, _bindings) = relay_conn(&server).await;
    let rc = Arc::new(rc);
    let a = peer(1);
    let hold = Arc::new(Hold::default());
    server
        .lock()
        .await
        .hold_permission
        .insert(a.ip(), Arc::clone(&hold));

    let creating = {
        let rc = Arc::clone(&rc);
        tokio::spawn(async move { rc.send_to(&[1], a).await })
    };
    arrived(&hold).await;

    // The refresh of the permissions comes while the first CreatePermission is still unanswered.
    tokio::time::advance(Duration::from_secs(120)).await;
    settle().await;
    assert_eq!(
        requests(&server, METHOD_CREATE_PERMISSION).await,
        1,
        "the refresh waits for the permission that is being created"
    );

    hold.released.notify_one();
    creating.await.expect("the first send ran")?;
    settle().await;
    assert_eq!(
        requests(&server, METHOD_CREATE_PERMISSION).await,
        2,
        "and asks after that"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_channel_bind_that_cannot_be_sent_keeps_the_binding() -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let (rc, bindings) = relay_conn(&server).await;
    let a = peer(1);
    server
        .lock()
        .await
        .bind_answers
        .insert(a.ip(), vec![Answer::NotSent, Answer::Success]);
    send(&rc, &[1], a).await?;
    settle().await;

    let (_, state) = binding_of(&bindings, a)
        .await
        .expect("a bind that could not be sent keeps the binding");
    assert_eq!(state, BindingState::Idle);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_channel_refresh_that_cannot_be_sent_keeps_the_channel_for_inbound_data() -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let client = client(&server).await;
    let a = peer(1);
    server
        .lock()
        .await
        .bind_answers
        .insert(a.ip(), vec![Answer::Success, Answer::NotSent]);
    bind_channel(&client, a).await?;
    let number = client
        .binding_mgr
        .lock()
        .await
        .find_by_addr(&a)
        .expect("the binding exists")
        .number;
    tokio::time::advance(Duration::from_secs(361)).await;

    client.on_timeout(TimerIdRefresh::Perms).await;

    let mut inbound = ChannelData {
        data: b"inbound".to_vec(),
        number: ChannelNumber(number),
        ..Default::default()
    };
    inbound.encode();
    let (tx, mut rx) = mpsc::channel(8);
    let read_ch_tx = Arc::new(Mutex::new(Some(tx)));
    ClientInternal::handle_channel_data(&client.binding_mgr, &read_ch_tx, &inbound.raw).await?;
    let delivered = rx.try_recv().expect("the inbound data is delivered");
    assert_eq!(delivered.data, b"inbound".to_vec());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn inbound_channel_data_is_delivered_while_a_channel_refresh_waits_for_the_server(
) -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let (rc, bindings) = relay_conn(&server).await;
    let a = peer(1);
    send(&rc, &[1], a).await?;
    settle().await;
    let (number, _) = binding_of(&bindings, a)
        .await
        .expect("the channel is bound");
    let hold = Arc::new(Hold::default());
    server
        .lock()
        .await
        .hold_bind
        .insert(a.ip(), Arc::clone(&hold));

    // The binding is more than five minutes old at the next periodic refresh, which holds the bind.
    tokio::time::advance(Duration::from_secs(361)).await;
    arrived(&hold).await;

    let mut inbound = ChannelData {
        data: b"inbound".to_vec(),
        number: ChannelNumber(number),
        ..Default::default()
    };
    inbound.encode();
    let (tx, mut rx) = mpsc::channel(8);
    let read_ch_tx = Arc::new(Mutex::new(Some(tx)));
    tokio::time::timeout(
        Duration::from_secs(1),
        ClientInternal::handle_channel_data(&bindings, &read_ch_tx, &inbound.raw),
    )
    .await
    .expect("the inbound data waits for the refresh")?;
    let delivered = rx.try_recv().expect("the inbound data is delivered");
    assert_eq!(delivered.data, b"inbound".to_vec());

    hold.released.notify_one();
    settle().await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn packets_go_out_at_once_while_a_bind_waits_for_the_server_and_no_second_bind_starts(
) -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let (rc, _bindings) = relay_conn(&server).await;
    let a = peer(1);
    let hold = Arc::new(Hold::default());
    server
        .lock()
        .await
        .hold_bind
        .insert(a.ip(), Arc::clone(&hold));

    send(&rc, &[1], a).await?;
    arrived(&hold).await;
    send(&rc, &[2], a).await?;
    send(&rc, &[3], a).await?;
    hold.released.notify_one();
    settle().await;

    assert_eq!(
        requests(&server, METHOD_CHANNEL_BIND).await,
        1,
        "one bind for the binding"
    );
    let writes = server.lock().await.writes.lock().unwrap().clone();
    assert_eq!(writes.len(), 3, "the three packets went out");
    assert!(
        writes.iter().all(|w| !ChannelData::is_channel_data(w)),
        "as Send indications, since the channel is not bound yet"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_send_to_a_permitted_peer_goes_out_while_a_permission_refresh_waits_for_the_server(
) -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let (rc, _bindings) = relay_conn(&server).await;
    let (a, b) = (peer(1), peer(2));
    send(&rc, &[1], a).await?;
    send(&rc, &[2], b).await?;
    settle().await;
    let hold = Arc::new(Hold::default());
    server
        .lock()
        .await
        .hold_permission
        .insert(a.ip(), Arc::clone(&hold));

    tokio::time::advance(Duration::from_secs(120)).await;
    arrived(&hold).await;
    send(&rc, &[3], b).await?;
    hold.released.notify_one();
    settle().await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_first_permission_being_created_does_not_hold_up_a_permitted_peer() -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let (rc, _bindings) = relay_conn(&server).await;
    let rc = Arc::new(rc);
    let (a, b) = (peer(1), peer(2));
    send(&rc, &[1], b).await?;
    settle().await;
    let hold = Arc::new(Hold::default());
    server
        .lock()
        .await
        .hold_permission
        .insert(a.ip(), Arc::clone(&hold));

    let creating = {
        let rc = Arc::clone(&rc);
        tokio::spawn(async move { rc.send_to(&[2], a).await })
    };
    arrived(&hold).await;
    send(&rc, &[3], b).await?;
    hold.released.notify_one();

    creating.await.expect("the first send ran")?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_send_goes_out_while_the_allocation_refresh_waits_for_the_server() -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let (rc, _bindings) = relay_conn(&server).await;
    let b = peer(2);
    send(&rc, &[1], b).await?;
    settle().await;
    let hold = Arc::new(Hold::default());
    server.lock().await.hold_refresh = Some(Arc::clone(&hold));

    // The allocation is refreshed at half its lifetime, which is 300 s here.
    tokio::time::advance(Duration::from_secs(300)).await;
    arrived(&hold).await;
    send(&rc, &[2], b).await?;
    hold.released.notify_one();
    settle().await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn closing_the_relay_connection_stops_its_refresh_timers() -> Result<()> {
    let server = Arc::new(Mutex::new(FakeServer::default()));
    let (rc, _bindings) = relay_conn(&server).await;
    send(&rc, &[1], peer(1)).await?;
    rc.close().await?;
    settle().await;

    let before = server.lock().await.requests.len();
    tokio::time::advance(Duration::from_secs(600)).await;
    settle().await;

    assert_eq!(
        server.lock().await.requests.len(),
        before,
        "no refresh runs after the close"
    );
    Ok(())
}
