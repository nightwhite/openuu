use std::io;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tokio::net::UdpSocket;
use tokio::time::Duration;
use util::vnet::net::*;

use super::*;
use crate::auth::*;
use crate::relay::relay_static::*;
use crate::server::config::*;
use crate::server::*;

async fn create_listening_test_client(rto_in_ms: u16) -> Result<Client> {
    let conn = UdpSocket::bind("0.0.0.0:0").await?;

    let c = Client::new(ClientConfig {
        stun_serv_addr: String::new(),
        turn_serv_addr: String::new(),
        username: String::new(),
        password: String::new(),
        realm: String::new(),
        software: "TEST SOFTWARE".to_owned(),
        rto_in_ms,
        conn: Arc::new(conn),
        vnet: None,
    })
    .await?;

    c.listen().await?;

    Ok(c)
}

async fn create_listening_test_client_with_stun_serv() -> Result<Client> {
    let conn = UdpSocket::bind("0.0.0.0:0").await?;

    let c = Client::new(ClientConfig {
        stun_serv_addr: "stun1.l.google.com:19302".to_owned(),
        turn_serv_addr: String::new(),
        username: String::new(),
        password: String::new(),
        realm: String::new(),
        software: "TEST SOFTWARE".to_owned(),
        rto_in_ms: 0,
        conn: Arc::new(conn),
        vnet: None,
    })
    .await?;

    c.listen().await?;

    Ok(c)
}

#[tokio::test]
async fn test_client_with_stun_send_binding_request() -> Result<()> {
    //env_logger::init();

    let c = create_listening_test_client_with_stun_serv().await?;

    let resp = c.send_binding_request().await?;
    log::debug!("mapped-addr: {resp}");
    {
        let tm = c.client_internal.tr_map.lock().await;
        assert_eq!(0, tm.size(), "should be no transaction left");
    }

    c.close().await?;

    Ok(())
}

#[tokio::test]
async fn test_client_with_stun_send_binding_request_to_parallel() -> Result<()> {
    env_logger::init();

    let c1 = create_listening_test_client(0).await?;
    let c2 = c1.clone();

    let (stared_tx, mut started_rx) = mpsc::channel::<()>(1);
    let (finished_tx, mut finished_rx) = mpsc::channel::<()>(1);

    let to = lookup_host(true, "stun1.l.google.com:19302").await?;

    tokio::spawn(async move {
        drop(stared_tx);
        if let Ok(resp) = c2.send_binding_request_to(&to.to_string()).await {
            log::debug!("mapped-addr: {resp}");
        }
        drop(finished_tx);
    });

    let _ = started_rx.recv().await;

    let resp = c1.send_binding_request_to(&to.to_string()).await?;
    log::debug!("mapped-addr: {resp}");

    let _ = finished_rx.recv().await;

    c1.close().await?;

    Ok(())
}

#[tokio::test]
async fn test_client_with_stun_send_binding_request_to_timeout() -> Result<()> {
    //env_logger::init();

    let c = create_listening_test_client(10).await?;

    let to = lookup_host(true, "127.0.0.1:9").await?;

    let result = c.send_binding_request_to(&to.to_string()).await;
    assert!(result.is_err(), "expected error, but got ok");

    c.close().await?;

    Ok(())
}

struct TestAuthHandler;
impl AuthHandler for TestAuthHandler {
    fn auth_handle(&self, username: &str, realm: &str, _src_addr: SocketAddr) -> Result<Vec<u8>> {
        Ok(generate_auth_key(username, realm, "pass"))
    }
}

// Create an allocation, and then delete all nonces
// The subsequent Write on the allocation will cause a CreatePermission
// which will be forced to handle a stale nonce response
#[tokio::test]
async fn test_client_nonce_expiration() -> Result<()> {
    // env_logger::init();

    // here, it should use static port, like "0.0.0.0:3478",
    // but, due to different test environment, let's fake it by using "0.0.0.0:0"
    // to auto assign a "static" port
    let conn = Arc::new(UdpSocket::bind("0.0.0.0:0").await?);
    let server_port = conn.local_addr()?.port();

    let server = Server::new(ServerConfig {
        conn_configs: vec![ConnConfig {
            conn,
            relay_addr_generator: Box::new(RelayAddressGeneratorStatic {
                relay_address: IpAddr::from_str("127.0.0.1")?,
                address: "0.0.0.0".to_owned(),
                net: Arc::new(Net::new(None)),
            }),
        }],
        realm: "webrtc.rs".to_owned(),
        auth_handler: Arc::new(TestAuthHandler {}),
        channel_bind_timeout: Duration::from_secs(0),
        alloc_close_notify: None,
    })
    .await?;

    let conn = Arc::new(UdpSocket::bind("0.0.0.0:0").await?);

    let client = Client::new(ClientConfig {
        stun_serv_addr: format!("127.0.0.1:{server_port}"),
        turn_serv_addr: format!("127.0.0.1:{server_port}"),
        username: "foo".to_owned(),
        password: "pass".to_owned(),
        realm: String::new(),
        software: String::new(),
        rto_in_ms: 0,
        conn,
        vnet: None,
    })
    .await?;

    client.listen().await?;

    let allocation = client.allocate().await?;

    {
        let mut nonces = server.nonces.lock().await;
        nonces.clear();
    }

    allocation
        .send_to(&[0x00], SocketAddr::from_str("127.0.0.1:8080")?)
        .await?;

    // Shutdown
    client.close().await?;
    server.close().await?;

    Ok(())
}

/// A UDP socket whose reads and sends can be made to fail, as a datagram socket's can after an ICMP
/// error on Windows.
struct FlakyConn {
    socket: UdpSocket,
    failing_reads: AtomicUsize,
    failing_sends: AtomicBool,
}

impl FlakyConn {
    async fn bind() -> io::Result<Self> {
        Ok(FlakyConn {
            socket: UdpSocket::bind("127.0.0.1:0").await?,
            failing_reads: AtomicUsize::new(0),
            failing_sends: AtomicBool::new(false),
        })
    }

    fn fail_reads(&self, count: usize) {
        self.failing_reads.store(count, Ordering::SeqCst);
    }

    fn fail_sends(&self, fail: bool) {
        self.failing_sends.store(fail, Ordering::SeqCst);
    }
}

#[async_trait]
impl Conn for FlakyConn {
    async fn connect(&self, addr: SocketAddr) -> std::result::Result<(), util::Error> {
        Ok(self.socket.connect(addr).await?)
    }

    async fn recv(&self, buf: &mut [u8]) -> std::result::Result<usize, util::Error> {
        Ok(self.socket.recv(buf).await?)
    }

    async fn recv_from(
        &self,
        buf: &mut [u8],
    ) -> std::result::Result<(usize, SocketAddr), util::Error> {
        if self.failing_reads.load(Ordering::SeqCst) > 0 {
            self.failing_reads.fetch_sub(1, Ordering::SeqCst);
            return Err(io::Error::new(io::ErrorKind::ConnectionReset, "injected").into());
        }
        Ok(self.socket.recv_from(buf).await?)
    }

    async fn send(&self, buf: &[u8]) -> std::result::Result<usize, util::Error> {
        Ok(self.socket.send(buf).await?)
    }

    async fn send_to(
        &self,
        buf: &[u8],
        target: SocketAddr,
    ) -> std::result::Result<usize, util::Error> {
        if self.failing_sends.load(Ordering::SeqCst) {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "injected").into());
        }
        Ok(self.socket.send_to(buf, target).await?)
    }

    fn local_addr(&self) -> std::result::Result<SocketAddr, util::Error> {
        Ok(self.socket.local_addr()?)
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        self.socket.peer_addr().ok()
    }

    async fn close(&self) -> std::result::Result<(), util::Error> {
        Ok(())
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

/// A TURN server on loopback, with the credentials that the clients below use.
async fn turn_server() -> Result<(Server, u16)> {
    let conn = Arc::new(UdpSocket::bind("0.0.0.0:0").await?);
    let port = conn.local_addr()?.port();
    let server = Server::new(ServerConfig {
        conn_configs: vec![ConnConfig {
            conn,
            relay_addr_generator: Box::new(RelayAddressGeneratorStatic {
                relay_address: IpAddr::from_str("127.0.0.1")?,
                address: "0.0.0.0".to_owned(),
                net: Arc::new(Net::new(None)),
            }),
        }],
        realm: "webrtc.rs".to_owned(),
        auth_handler: Arc::new(TestAuthHandler {}),
        channel_bind_timeout: Duration::from_secs(0),
        alloc_close_notify: None,
    })
    .await?;
    Ok((server, port))
}

/// A listening client of the TURN server on `port`, sending through `conn`.
async fn listening_client(conn: Arc<dyn Conn + Send + Sync>, port: u16) -> Result<Client> {
    let client = Client::new(ClientConfig {
        stun_serv_addr: format!("127.0.0.1:{port}"),
        turn_serv_addr: format!("127.0.0.1:{port}"),
        username: "foo".to_owned(),
        password: "pass".to_owned(),
        realm: String::new(),
        software: String::new(),
        rto_in_ms: 0,
        conn,
        vnet: None,
    })
    .await?;
    client.listen().await?;
    Ok(client)
}

/// A Data indication from `peer` with `payload`, the way the server passes on inbound data.
fn data_indication(peer: SocketAddr, payload: &[u8]) -> Result<Vec<u8>> {
    let setters: Vec<Box<dyn Setter>> = vec![
        Box::new(TransactionId::new()),
        Box::new(MessageType::new(METHOD_DATA, CLASS_INDICATION)),
        Box::new(PeerAddress {
            ip: peer.ip(),
            port: peer.port(),
        }),
        Box::new(Data(payload.to_vec())),
    ];
    let mut msg = Message::new();
    msg.build(&setters)?;
    Ok(msg.raw)
}

/// Lets a peer send `payload` to the relayed connection, through the server.
async fn send_through_the_server(allocation: &impl Conn, payload: &[u8]) -> Result<()> {
    let peer = UdpSocket::bind("127.0.0.1:0").await?;
    // The server lets in only a peer that has been written to.
    allocation.send_to(&[0], peer.local_addr()?).await?;
    peer.send_to(payload, allocation.local_addr()?).await?;
    Ok(())
}

/// The next datagram of a relayed connection, or a failed test if none comes within two seconds.
async fn receive(allocation: &impl Conn) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; 1500];
    let (n, _from) = tokio::time::timeout(Duration::from_secs(2), allocation.recv_from(&mut buf))
        .await
        .expect("no datagram was delivered")?;
    Ok(buf[..n].to_vec())
}

#[tokio::test]
async fn a_datagram_that_cannot_be_decoded_does_not_stop_the_read_loop() -> Result<()> {
    let (_turn, port) = turn_server().await?;
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
    let client_addr = socket.local_addr()?;
    let client = listening_client(socket, port).await?;
    let allocation = client.allocate().await?;

    // A STUN header that announces 100 bytes of attributes that are not there.
    let mut undecodable = vec![0u8; 20];
    undecodable[1] = 0x01;
    undecodable[2..4].copy_from_slice(&100u16.to_be_bytes());
    undecodable[4..8].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
    let attacker = UdpSocket::bind("127.0.0.1:0").await?;
    attacker.send_to(&undecodable, client_addr).await?;
    send_through_the_server(&allocation, b"after").await?;

    assert_eq!(receive(&allocation).await?, b"after".to_vec());
    client.close().await?;
    Ok(())
}

#[tokio::test]
async fn channel_data_for_an_unknown_channel_does_not_stop_the_read_loop() -> Result<()> {
    let (_turn, port) = turn_server().await?;
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
    let client_addr = socket.local_addr()?;
    let client = listening_client(socket, port).await?;
    let allocation = client.allocate().await?;

    let mut unknown = ChannelData {
        data: b"lost".to_vec(),
        number: crate::proto::channum::ChannelNumber(0x4000),
        ..Default::default()
    };
    unknown.encode();
    let attacker = UdpSocket::bind("127.0.0.1:0").await?;
    attacker.send_to(&unknown.raw, client_addr).await?;
    send_through_the_server(&allocation, b"after").await?;

    assert_eq!(receive(&allocation).await?, b"after".to_vec());
    client.close().await?;
    Ok(())
}

#[tokio::test]
async fn a_stun_request_does_not_stop_the_read_loop() -> Result<()> {
    let (_turn, port) = turn_server().await?;
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
    let client_addr = socket.local_addr()?;
    let client = listening_client(socket, port).await?;
    let allocation = client.allocate().await?;

    // A client never receives a Binding request, and the read loop drops it.
    let mut request = Message::new();
    request.build(&[Box::new(TransactionId::new()), Box::new(BINDING_REQUEST)])?;
    let attacker = UdpSocket::bind("127.0.0.1:0").await?;
    attacker.send_to(&request.raw, client_addr).await?;
    send_through_the_server(&allocation, b"after").await?;

    assert_eq!(receive(&allocation).await?, b"after".to_vec());
    client.close().await?;
    Ok(())
}

#[tokio::test]
async fn nine_failed_reads_in_a_row_do_not_stop_the_read_loop() -> Result<()> {
    let (_turn, port) = turn_server().await?;
    let socket = Arc::new(FlakyConn::bind().await?);
    let client_addr = socket.socket.local_addr()?;
    let client = listening_client(socket.clone(), port).await?;
    let allocation = client.allocate().await?;

    socket.fail_reads(9);
    let attacker = UdpSocket::bind("127.0.0.1:0").await?;
    // A datagram that is not STUN and not channel data wakes the read loop, which then fails nine
    // times before it reads again.
    attacker.send_to(&[0u8; 4], client_addr).await?;
    send_through_the_server(&allocation, b"after").await?;

    assert_eq!(receive(&allocation).await?, b"after".to_vec());
    client.close().await?;
    Ok(())
}

#[tokio::test]
async fn ten_failed_reads_in_a_row_end_the_read_loop_and_fail_the_relayed_receive() -> Result<()> {
    let (_turn, port) = turn_server().await?;
    let socket = Arc::new(FlakyConn::bind().await?);
    let client_addr = socket.socket.local_addr()?;
    let client = listening_client(socket.clone(), port).await?;
    let allocation = client.allocate().await?;

    socket.fail_reads(10);
    let attacker = UdpSocket::bind("127.0.0.1:0").await?;
    attacker.send_to(&[0u8; 4], client_addr).await?;

    let mut buf = vec![0u8; 1500];
    let err = tokio::time::timeout(Duration::from_secs(2), allocation.recv_from(&mut buf))
        .await
        .expect("the relayed receive waits for ever after the read loop ended")
        .expect_err("the relayed receive fails once the read loop has ended");
    assert!(
        err.to_string().contains("already closed"),
        "expected ErrAlreadyClosed, got: {err}"
    );
    client.close().await?;
    Ok(())
}

#[tokio::test]
async fn a_relayed_send_and_receive_are_not_held_up_by_a_stun_request_in_flight() -> Result<()> {
    let (_turn, port) = turn_server().await?;
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
    let client = listening_client(socket, port).await?;
    let allocation = client.allocate().await?;
    let peer = SocketAddr::from_str("203.0.113.9:5000")?;
    // The permission and the binding of the peer exist before the request starts.
    allocation.send_to(&[0], peer).await?;

    // A STUN request to a port that never answers keeps the client busy for seconds.
    let stun = client.clone();
    let request = tokio::spawn(async move { stun.send_binding_request_to("127.0.0.1:9").await });
    tokio::time::sleep(Duration::from_millis(50)).await;

    tokio::time::timeout(Duration::from_millis(500), allocation.send_to(&[1], peer))
        .await
        .expect("the relayed send waited for the STUN request")?;
    send_through_the_server(&allocation, b"inbound").await?;
    assert_eq!(receive(&allocation).await?, b"inbound".to_vec());

    request.abort();
    client.close().await?;
    Ok(())
}

#[tokio::test]
async fn data_that_does_not_come_from_the_server_is_not_taken_for_a_peers() -> Result<()> {
    let (_turn, port) = turn_server().await?;
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
    let client_addr = socket.local_addr()?;
    let client = listening_client(socket, port).await?;
    let allocation = client.allocate().await?;
    let peer = UdpSocket::bind("127.0.0.1:0").await?;
    let peer_addr = peer.local_addr()?;
    allocation.send_to(&[0], peer_addr).await?;
    let number = client
        .client_internal
        .binding_mgr
        .lock()
        .await
        .find_by_addr(&peer_addr)
        .expect("the send binds a channel")
        .number;

    // Both name the peer, one by its address and one by its channel.
    let mut on_channel = ChannelData {
        data: b"forged".to_vec(),
        number: crate::proto::channum::ChannelNumber(number),
        ..Default::default()
    };
    on_channel.encode();
    let attacker = UdpSocket::bind("127.0.0.1:0").await?;
    attacker
        .send_to(&data_indication(peer_addr, b"forged")?, client_addr)
        .await?;
    attacker.send_to(&on_channel.raw, client_addr).await?;
    peer.send_to(b"real", allocation.local_addr()?).await?;

    assert_eq!(receive(&allocation).await?, b"real".to_vec());
    client.close().await?;
    Ok(())
}

#[tokio::test]
async fn an_allocation_that_gets_no_answer_says_so() -> Result<()> {
    let nobody = UdpSocket::bind("127.0.0.1:0").await?;
    let client = Client::new(ClientConfig {
        stun_serv_addr: String::new(),
        turn_serv_addr: nobody.local_addr()?.to_string(),
        username: "foo".to_owned(),
        password: "pass".to_owned(),
        realm: String::new(),
        software: String::new(),
        rto_in_ms: 1,
        conn: Arc::new(UdpSocket::bind("127.0.0.1:0").await?),
        vnet: None,
    })
    .await?;

    let err = client.allocate().await.err().expect("nobody answers");

    assert!(
        err.to_string().contains("ErrAllRetransmissionsFailed"),
        "{err}"
    );
    Ok(())
}

#[tokio::test]
async fn a_request_that_cannot_be_sent_leaves_no_transaction_behind() -> Result<()> {
    let socket = Arc::new(FlakyConn::bind().await?);
    socket.fail_sends(true);
    let client = Client::new(ClientConfig {
        stun_serv_addr: String::new(),
        turn_serv_addr: String::new(),
        username: String::new(),
        password: String::new(),
        realm: String::new(),
        software: String::new(),
        rto_in_ms: 0,
        conn: socket,
        vnet: None,
    })
    .await?;

    assert!(client.send_binding_request_to("127.0.0.1:9").await.is_err());
    let tm = client.client_internal.tr_map.lock().await;
    assert_eq!(
        0,
        tm.size(),
        "no transaction is left for a request not sent"
    );
    Ok(())
}
