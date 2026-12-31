use std::net::SocketAddr;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::{SinkExt as _, StreamExt as _};
use hmac::{Hmac, Mac as _};
use openuu_core::protocol::SignalMessage;
use openuu_server::testsupport::TestDatabase;
use openuu_server::{
    AppState, IceConfigResponse, Liveness, SignalConfig, build_router, mint_turn_credentials,
};
use sha1::Sha1;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;

fn test_config(database_url: String) -> SignalConfig {
    SignalConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        stun_urls: vec!["stun:stun.openuu.test:3478".into()],
        turn_urls: vec!["turns:turn.openuu.test:5349?transport=tcp".into()],
        turn_shared_secret: Some("super-secret-coturn-key".into()),
        turn_ttl_secs: 3600,
        database_url,
        webauthn: openuu_server::webauthn::WebAuthnConfig::default(),
        allow_legacy_mode: true,
        trust_proxy_headers: false,
    }
}

async fn spawn_server() -> (SocketAddr, TestDatabase) {
    spawn_server_with(Liveness::default()).await
}

async fn spawn_server_with(liveness: Liveness) -> (SocketAddr, TestDatabase) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let test_db = TestDatabase::new().await;
    let mut state = AppState::new(test_config(test_db.database_url().to_string()))
        .await
        .unwrap();
    state.liveness = liveness;
    let router = build_router(state);
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (addr, test_db)
}

#[tokio::test]
async fn unkeyed_legacy_router_keeps_host_listing_without_private_pairing() {
    let (addr, _db) = spawn_server().await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let hosts = client
        .get(format!("http://{addr}/v1/hosts"))
        .send()
        .await
        .unwrap();
    assert_eq!(hosts.status(), 200);
    for request in [
        client.get(format!("http://{addr}/v1/service")),
        client.post(format!("http://{addr}/v1/pair/resolve")),
    ] {
        assert_eq!(request.send().await.unwrap().status(), 404);
    }
}

#[test]
fn coturn_hmac_credential_matches_rfc_format() {
    let creds = mint_turn_credentials("super-secret-coturn-key", "iphone-17", 1_700_000_000, 3600);
    assert_eq!(creds.username, "1700003600:iphone-17");
    assert_eq!(creds.ttl_secs, 3600);

    let mut mac = Hmac::<Sha1>::new_from_slice(b"super-secret-coturn-key").unwrap();
    mac.update(creds.username.as_bytes());
    let expected = STANDARD.encode(mac.finalize().into_bytes());
    assert_eq!(creds.credential, expected);
}

#[tokio::test]
async fn ice_config_separates_stun_and_turn_without_leaking_secret() {
    let (addr, _db) = spawn_server().await;
    let url = format!("ws://{addr}/ws");
    let (mut host_ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let reg = SignalMessage::RegisterHost {
        host_id: "mac-studio".into(),
        host_name: "Mac Studio".into(),
        host_pubkey_b64: "AAAA".into(),
    };
    host_ws
        .send(Message::Text(serde_json::to_string(&reg).unwrap().into()))
        .await
        .unwrap();
    let _ = host_ws.next().await.unwrap().unwrap();

    // Unauthenticated/unknown host must not mint TURN credentials.
    let mut denied_stream = TcpStream::connect(addr).await.unwrap();
    denied_stream
        .write_all(
            format!("GET /v1/ice-config?user=iphone-17&host_id=missing HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    let mut denied_raw = String::new();
    denied_stream.read_to_string(&mut denied_raw).await.unwrap();
    assert!(
        denied_raw.starts_with("HTTP/1.1 403 Forbidden"),
        "expected 403: {denied_raw}"
    );

    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(
            format!("GET /v1/ice-config?user=iphone-17&host_id=mac-studio HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.unwrap();
    assert!(
        raw.starts_with("HTTP/1.1 200 OK"),
        "unexpected response: {raw}"
    );
    assert!(!raw.contains("super-secret-coturn-key"));

    let (_, body) = raw.split_once("\r\n\r\n").unwrap();
    let parsed: IceConfigResponse = serde_json::from_str(body).unwrap();
    assert_eq!(parsed.stun, vec!["stun:stun.openuu.test:3478".to_string()]);
    assert_eq!(parsed.turn.len(), 1);
    assert_eq!(
        parsed.turn[0].urls,
        vec!["turns:turn.openuu.test:5349?transport=tcp".to_string()]
    );
    assert!(parsed.turn[0].username.ends_with(":iphone-17"));
}

#[tokio::test]
async fn routes_offer_answer_ice_between_host_and_controller_preserving_pubkey() {
    let (addr, _db) = spawn_server().await;
    let url = format!("ws://{addr}/ws");

    let (mut host_ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let (mut ctrl_ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

    let reg = SignalMessage::RegisterHost {
        host_id: "mac-studio".into(),
        host_name: "Mac Studio".into(),
        host_pubkey_b64: "AAAA".into(),
    };
    host_ws
        .send(Message::Text(serde_json::to_string(&reg).unwrap().into()))
        .await
        .unwrap();
    // Wait until host ack or brief yield ensures registration is processed.
    let ack_msg = host_ws.next().await.unwrap().unwrap();
    assert!(ack_msg.to_text().unwrap().contains("register_host"));

    let offer = SignalMessage::Offer {
        host_id: "mac-studio".into(),
        device_id: "iphone-17".into(),
        sdp: "v=0\r\n".into(),
    };
    ctrl_ws
        .send(Message::Text(serde_json::to_string(&offer).unwrap().into()))
        .await
        .unwrap();

    let received = host_ws.next().await.unwrap().unwrap();
    let decoded: SignalMessage = serde_json::from_str(received.to_text().unwrap()).unwrap();
    assert_eq!(decoded, offer);

    let answer = SignalMessage::Answer {
        host_id: "mac-studio".into(),
        device_id: "iphone-17".into(),
        sdp: "v=0\r\na=setup:active\r\n".into(),
        answer_sig_b64: Some("c2ln".into()),
    };
    host_ws
        .send(Message::Text(
            serde_json::to_string(&answer).unwrap().into(),
        ))
        .await
        .unwrap();

    let ctrl_recv = ctrl_ws.next().await.unwrap().unwrap();
    let ctrl_decoded: SignalMessage = serde_json::from_str(ctrl_recv.to_text().unwrap()).unwrap();
    assert_eq!(ctrl_decoded, answer);

    let unknown_offer = SignalMessage::Offer {
        host_id: "missing-mac".into(),
        device_id: "iphone-17".into(),
        sdp: "v=0\r\n".into(),
    };
    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&unknown_offer).unwrap().into(),
        ))
        .await
        .unwrap();
    let err_msg = ctrl_ws.next().await.unwrap().unwrap();
    let err_decoded: SignalMessage = serde_json::from_str(err_msg.to_text().unwrap()).unwrap();
    assert!(matches!(err_decoded, SignalMessage::Error { code, .. } if code == "host_offline"));
}

#[tokio::test]
async fn rejects_controller_spoofing_host_responses_and_duplicate_host_hijack() {
    let (addr, _db) = spawn_server().await;
    let url = format!("ws://{addr}/ws");

    let (mut host_ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let (mut rogue_ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let (mut ctrl_ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

    host_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::RegisterHost {
                host_id: "mac-studio".into(),
                host_name: "Mac Studio".into(),
                host_pubkey_b64: "AAAA".into(),
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let _ = host_ws.next().await.unwrap().unwrap();

    // Duplicate registration from another socket with same host_id must be rejected.
    rogue_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::RegisterHost {
                host_id: "mac-studio".into(),
                host_name: "Evil Mac".into(),
                host_pubkey_b64: "BBBB".into(),
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    // The real host answers the server's ping because it keeps reading.
    let reply = tokio::select! {
        reply = rogue_ws.next() => reply,
        () = async { while host_ws.next().await.is_some() {} } => panic!("a live host was closed"),
    };
    let rogue_err: SignalMessage =
        serde_json::from_str(reply.unwrap().unwrap().to_text().unwrap()).unwrap();
    assert!(matches!(rogue_err, SignalMessage::Error { code, .. } if code == "host_conflict"));

    // Controller attempting to send PairApprove / Answer must be rejected as unauthorized.
    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::ConnectHello {
                host_id: "mac-studio".into(),
                device_id: "iphone-17".into(),
                device_cert_json: None,
                known_revocation_seq: None,
                resume: false,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let hello_on_host: SignalMessage =
        serde_json::from_str(host_ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
    assert!(matches!(hello_on_host, SignalMessage::ConnectHello { .. }));

    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::PairApprove {
                host_id: "mac-studio".into(),
                device_id: "iphone-17".into(),
                approved: true,
                host_pubkey_b64: "EVIL".into(),
                reason: None,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let ctrl_err: SignalMessage =
        serde_json::from_str(ctrl_ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
    assert!(matches!(ctrl_err, SignalMessage::Error { code, .. } if code == "unauthorized"));
}

#[tokio::test]
async fn a_reconnecting_legacy_host_takes_over_its_dead_socket() {
    let (addr, _db) = spawn_server_with(Liveness {
        host_probe: Duration::from_millis(500),
        ..Liveness::default()
    })
    .await;
    let url = format!("ws://{addr}/ws");
    let registration = serde_json::to_string(&SignalMessage::RegisterHost {
        host_id: "mac-studio".into(),
        host_name: "Mac Studio".into(),
        host_pubkey_b64: "AAAA".into(),
    })
    .unwrap();
    let mut sockets = Vec::new();
    // Nobody reads the first socket again, like after a change of network.
    for _ in 0..2 {
        let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        ws.send(Message::Text(registration.clone().into()))
            .await
            .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(3), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(reply.to_text().unwrap(), registration);
        sockets.push(ws);
    }
}

#[test]
fn a_start_without_a_udp_turn_relay_is_warned_about() {
    let warned = |secret: &str, urls: &str| {
        // The unusable database URL stops the server right after its settings.
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_openuu-server"))
            .env_clear()
            .env("OPENUU_DATABASE_URL", "invalid")
            .env("OPENUU_TURN_SECRET", secret)
            .env("OPENUU_TURN_URLS", urls)
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stderr).contains("no UDP TURN relay")
    };
    let udp = "turn:relay.openuu.test:3478?transport=udp";
    let tcp_only =
        "turns:relay.openuu.test:5349?transport=tcp,turn:relay.openuu.test?transport=tcp";
    assert!(warned("secret", ""));
    assert!(warned("secret", tcp_only));
    assert!(warned("", udp));
    assert!(!warned("secret", udp));
    assert!(!warned("secret", "turn:relay.openuu.test"));
}
