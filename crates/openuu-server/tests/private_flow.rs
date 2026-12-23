use std::net::SocketAddr;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::{SinkExt as _, StreamExt as _};
use openuu_core::auth::{HostIdentity, MasterIdentity, device_auth_transcript};
use openuu_core::protocol::{DevicePlatform, SignalMessage as Signal};
use openuu_core::service::{SERVICE_KEY_HEADER, private_host_id};
use openuu_server::account_api::now_unix;
use openuu_server::testsupport::TestDatabase;
use openuu_server::{AppState, HostPresence, SignalConfig, build_private_router};
use p256::pkcs8::EncodePublicKey as _;
use reqwest::{Client, StatusCode};
use serde_json::json;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::Request;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use uuid::Uuid;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Service {
    addr: SocketAddr,
    key: String,
    http: Client,
    _db: TestDatabase,
}

impl Service {
    async fn start(allow_legacy_mode: bool, proxy: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let db = TestDatabase::new().await;
        let state = AppState::new(SignalConfig {
            bind_addr: if proxy {
                "0.0.0.0:8443".parse().unwrap()
            } else {
                addr
            },
            stun_urls: vec![],
            turn_urls: vec![],
            turn_shared_secret: None,
            turn_ttl_secs: 3600,
            database_url: db.database_url().into(),
            webauthn: Default::default(),
            allow_legacy_mode,
            trust_proxy_headers: proxy,
        })
        .await
        .unwrap();
        let key = Uuid::new_v4().simple().to_string();
        let router = build_private_router(state, key.clone());
        tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let http = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        Self {
            addr,
            key,
            http,
            _db: db,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn ws(&self, key: Option<&str>) -> Request<()> {
        let mut req = format!("ws://{}/ws", self.addr)
            .into_client_request()
            .unwrap();
        if let Some(value) = key {
            req.headers_mut()
                .insert(SERVICE_KEY_HEADER, value.parse().unwrap());
        }
        req
    }

    async fn socket(&self) -> Socket {
        connect_async(self.ws(Some(&self.key))).await.unwrap().0
    }

    async fn get(&self, path: &str) -> reqwest::Response {
        self.http
            .get(self.url(path))
            .header(SERVICE_KEY_HEADER, &self.key)
            .send()
            .await
            .unwrap()
    }

    async fn resolve(&self, code: &str) -> reqwest::Response {
        self.http
            .post(self.url("/v1/pair/resolve"))
            .header(SERVICE_KEY_HEADER, &self.key)
            .json(&json!({"code": code}))
            .send()
            .await
            .unwrap()
    }

    async fn host(&self, identity: &HostIdentity, name: &str) -> (Socket, HostPresence) {
        let mut ws = self.socket().await;
        let key = identity.public_key_bytes();
        let presence = HostPresence {
            host_id: private_host_id(&key),
            host_name: name.into(),
            host_pubkey_b64: STANDARD.encode(key),
        };
        echo_signal(&mut ws, registration(&presence)).await;
        (ws, presence)
    }
}

fn registration(host: &HostPresence) -> Signal {
    Signal::RegisterHost {
        host_id: host.host_id.clone(),
        host_name: host.host_name.clone(),
        host_pubkey_b64: host.host_pubkey_b64.clone(),
    }
}

fn publish(host: &HostPresence, code: &str, expires_at_unix: i64) -> Signal {
    Signal::PublishPairing {
        host_id: host.host_id.clone(),
        code: code.into(),
        expires_at_unix,
    }
}

fn pair(host: &HostPresence, device: &MasterIdentity, code: &str) -> Signal {
    Signal::PairRequest {
        host_id: host.host_id.clone(),
        device_id: "controller".into(),
        device_name: "MacBook".into(),
        platform: DevicePlatform::MacOs,
        device_pubkey_b64: STANDARD.encode(device.public_key_bytes()),
        code_6digit: code.into(),
    }
}

fn approve(host: &HostPresence) -> Signal {
    Signal::PairApprove {
        host_id: host.host_id.clone(),
        device_id: "controller".into(),
        approved: true,
        host_pubkey_b64: host.host_pubkey_b64.clone(),
        reason: None,
    }
}

async fn send(ws: &mut Socket, signal: &Signal) {
    ws.send(Message::Text(serde_json::to_string(signal).unwrap().into()))
        .await
        .unwrap();
}

async fn receive(ws: &mut Socket) -> Signal {
    let msg = timeout(Duration::from_secs(3), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    serde_json::from_str(msg.to_text().unwrap()).unwrap()
}

async fn echo_signal(ws: &mut Socket, signal: Signal) {
    send(ws, &signal).await;
    assert_eq!(receive(ws).await, signal);
}

async fn rejected(ws: &mut Socket, signal: Signal, expected: &str) {
    send(ws, &signal).await;
    assert!(matches!(receive(ws).await, Signal::Error { code, .. } if code == expected));
}

async fn relayed(from: &mut Socket, to: &mut Socket, signal: Signal) {
    send(from, &signal).await;
    assert_eq!(receive(to).await, signal);
}

async fn denied_upgrade(request: Request<()>) {
    assert!(
        matches!(connect_async(request).await, Err(WsError::Http(response)) if response.status() == StatusCode::UNAUTHORIZED)
    );
}

#[test]
fn missing_or_invalid_service_key_never_enables_an_open_private_server() {
    for value in [None, Some(""), Some("short")] {
        let mut process = std::process::Command::new(env!("CARGO_BIN_EXE_openuu-server"));
        process
            .env("OPENUU_PRIVATE_SERVICE", "1")
            .env("OPENUU_ALLOW_LEGACY_MODE", "1")
            .env("OPENUU_DATABASE_URL", "invalid")
            .env_remove("OPENUU_SERVICE_KEY");
        if let Some(value) = value {
            process.env("OPENUU_SERVICE_KEY", value);
        }
        let result = process.output().unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("OPENUU_SERVICE_KEY"));
    }
}

#[tokio::test]
async fn only_get_health_is_public_and_the_key_is_checked_before_upgrade() {
    let service = Service::start(true, false).await;
    let http = &service.http;
    assert_eq!(
        http.get(service.url("/healthz"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let wrong = Uuid::new_v4().simple().to_string();
    for req in [
        http.head(service.url("/healthz")),
        http.get(service.url("/v1/service")),
        http.get(service.url("/v1/service"))
            .header(SERVICE_KEY_HEADER, &wrong),
        http.get(service.url("/v1/service"))
            .header(SERVICE_KEY_HEADER, &service.key)
            .header(SERVICE_KEY_HEADER, &wrong),
        http.post(service.url("/v1/pair/resolve")),
        http.get(service.url("/v1/ice-config")),
        http.get(service.url("/v1/hosts")),
        http.get(service.url("/v2/server-info")),
        http.get(service.url("/.well-known/assetlinks.json")),
    ] {
        assert_eq!(req.send().await.unwrap().status(), 401);
    }
    denied_upgrade(service.ws(None)).await;
    denied_upgrade(service.ws(Some(&wrong))).await;
    assert_eq!(
        service
            .get("/v1/service")
            .await
            .json::<serde_json::Value>()
            .await
            .unwrap(),
        json!({"pairing_version": 1})
    );
    assert_eq!(service.get("/v1/hosts").await.status(), 404);
    assert_eq!(service.get("/v2/server-info").await.status(), 200);
    assert_eq!(service.get("/v2/devices").await.status(), 401);
    assert_eq!(
        service.get("/v1/ice-config?host_id=missing").await.status(),
        403
    );
    let (_socket, host) = service.host(&HostIdentity::generate(), "Mac").await;
    assert_eq!(
        service
            .get(&format!("/v1/ice-config?host_id={}", host.host_id))
            .await
            .status(),
        200
    );
}

#[tokio::test]
async fn proxy_requires_https_for_wss_and_a_key_alone_does_not_enable_pairing() {
    let service = Service::start(false, true).await;
    denied_upgrade(service.ws(Some(&service.key))).await;
    let proxied = |key| {
        let mut req = service.ws(key);
        req.headers_mut()
            .insert("x-forwarded-proto", "https".parse().unwrap());
        req
    };
    denied_upgrade(proxied(None)).await;
    let (mut ws, _) = connect_async(proxied(Some(&service.key))).await.unwrap();
    rejected(
        &mut ws,
        Signal::RegisterHost {
            host_id: "old".into(),
            host_name: "Mac".into(),
            host_pubkey_b64: String::new(),
        },
        "auth_required",
    )
    .await;
    for req in [
        service.http.get(service.url("/v1/service")),
        service.http.post(service.url("/v1/pair/resolve")),
    ] {
        let entry = req
            .header(SERVICE_KEY_HEADER, &service.key)
            .header("x-forwarded-proto", "https");
        assert_eq!(entry.send().await.unwrap().status(), 404);
    }
}

#[tokio::test]
async fn publication_is_bound_to_one_host_socket_and_limited_to_five_minutes() {
    let service = Service::start(true, false).await;
    let identity = HostIdentity::generate();
    let (mut a, first) = service.host(&identity, "First").await;
    let (mut b, second) = service.host(&HostIdentity::generate(), "Second").await;
    let mut stranger = service.socket().await;
    let expires = now_unix() + 300;
    let original = publish(&first, "00001111", expires);
    rejected(&mut stranger, original.clone(), "unauthorized").await;
    rejected(&mut stranger, registration(&first), "host_conflict").await;
    let mut mismatch = second.clone();
    mismatch.host_id = first.host_id.clone();
    rejected(&mut stranger, registration(&mismatch), "invalid_host").await;
    rejected(&mut b, original.clone(), "unauthorized").await;
    rejected(&mut a, registration(&second), "unauthorized").await;
    for (code, expiry) in [
        ("123456", expires),
        ("1234567a", expires),
        ("00001111", now_unix()),
        ("00001111", now_unix() + 600),
    ] {
        rejected(&mut a, publish(&first, code, expiry), "invalid_pairing").await;
    }
    echo_signal(&mut a, original).await;
    rejected(
        &mut b,
        publish(&second, "00001111", expires),
        "pairing_conflict",
    )
    .await;
    assert_eq!(
        service
            .resolve("00001111")
            .await
            .json::<HostPresence>()
            .await
            .unwrap(),
        first
    );
    echo_signal(&mut a, publish(&first, "00002222", expires)).await;
    assert_eq!(service.resolve("00001111").await.status(), 404);
    echo_signal(&mut a, publish(&first, "", 0)).await;
    assert_eq!(service.resolve("00002222").await.status(), 404);
    echo_signal(&mut a, publish(&first, "00004444", now_unix() + 2)).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(service.resolve("00004444").await.status(), 404);
    rejected(
        &mut stranger,
        pair(&first, &MasterIdentity::generate(), "00004444"),
        "invalid_pairing",
    )
    .await;
    echo_signal(&mut a, publish(&first, "00003333", expires)).await;
    a.close(None).await.unwrap();
    let _ = timeout(Duration::from_secs(3), a.next()).await.unwrap();
    assert_eq!(service.resolve("00003333").await.status(), 404);
    let (_new_socket, _) = service.host(&identity, "Reconnected").await;
    assert_eq!(service.resolve("00003333").await.status(), 404);
}

#[tokio::test]
async fn pairing_consumes_before_approval_and_routes_only_to_the_matching_socket() {
    let service = Service::start(true, false).await;
    let (mut a, first) = service.host(&HostIdentity::generate(), "First").await;
    let (mut b, second) = service.host(&HostIdentity::generate(), "Second").await;
    let device = MasterIdentity::generate();
    let mut controller = service.socket().await;
    let mut other = service.socket().await;
    let expires = now_unix() + 120;
    let publication = publish(&first, "00001234", expires);
    let request = pair(&first, &device, "00001234");
    rejected(&mut controller, request.clone(), "invalid_pairing").await;
    echo_signal(&mut a, publication.clone()).await;
    echo_signal(&mut b, publish(&second, "00005678", expires)).await;
    rejected(
        &mut controller,
        pair(&second, &device, "00001234"),
        "invalid_pairing",
    )
    .await;
    assert_eq!(
        service
            .resolve("00001234")
            .await
            .json::<HostPresence>()
            .await
            .unwrap(),
        first
    );
    relayed(&mut controller, &mut a, request.clone()).await;
    assert_eq!(service.resolve("00001234").await.status(), 404);
    rejected(&mut other, request, "invalid_pairing").await;
    rejected(&mut a, publication, "pairing_conflict").await;
    rejected(&mut b, approve(&first), "unauthorized").await;
    rejected(
        &mut controller,
        pair(&second, &device, "00005678"),
        "unauthorized",
    )
    .await;
    relayed(&mut other, &mut b, pair(&second, &device, "00005678")).await;
    let mut wrong = first.clone();
    wrong.host_pubkey_b64 = second.host_pubkey_b64.clone();
    rejected(&mut a, approve(&wrong), "unauthorized").await;
    relayed(&mut a, &mut controller, approve(&first)).await;
    relayed(&mut b, &mut other, approve(&second)).await;
    rejected(&mut a, approve(&first), "controller_offline").await;
    echo_signal(&mut a, publish(&first, "00009876", expires)).await;
    assert_eq!(service.resolve("00009876").await.status(), 200);
}

#[tokio::test]
async fn only_one_ipad_request_can_consume_a_code_and_a_bad_key_does_not_spend_it() {
    let service = Service::start(true, false).await;
    let (mut host, presence) = service.host(&HostIdentity::generate(), "Mac").await;
    echo_signal(&mut host, publish(&presence, "00001122", now_unix() + 120)).await;
    let mut a = service.socket().await;
    let mut b = service.socket().await;
    let request = |device_pubkey_b64| Signal::PairRequest {
        host_id: presence.host_id.clone(),
        device_id: "controller".into(),
        device_name: "iPad".into(),
        platform: DevicePlatform::IpadOs,
        device_pubkey_b64,
        code_6digit: "00001122".into(),
    };
    rejected(
        &mut a,
        request(STANDARD.encode([1, 2, 3])),
        "invalid_pairing",
    )
    .await;
    let device = p256::ecdsa::SigningKey::random(&mut rand::rngs::OsRng);
    let der = device.verifying_key().to_public_key_der().unwrap();
    let valid = request(STANDARD.encode(der.as_bytes()));
    tokio::join!(send(&mut a, &valid), send(&mut b, &valid));
    assert_eq!(receive(&mut host).await, valid);
    let approval = approve(&presence);
    send(&mut host, &approval).await;
    let replies = [receive(&mut a).await, receive(&mut b).await];
    assert!(replies.contains(&approval));
    assert!(
        replies
            .iter()
            .any(|msg| matches!(msg, Signal::Error { code, .. } if code == "invalid_pairing"))
    );
    echo_signal(&mut host, publish(&presence, "", 0)).await;
}

#[tokio::test]
async fn a_late_approval_cannot_reach_a_replacement_controller() {
    let service = Service::start(true, false).await;
    let (mut host, presence) = service.host(&HostIdentity::generate(), "Mac").await;
    let device = MasterIdentity::generate();
    let expires = now_unix() + 120;
    let mut original = service.socket().await;
    echo_signal(&mut host, publish(&presence, "00112233", expires)).await;
    relayed(
        &mut original,
        &mut host,
        pair(&presence, &device, "00112233"),
    )
    .await;
    original.close(None).await.unwrap();
    let _ = timeout(Duration::from_secs(3), original.next())
        .await
        .unwrap();

    let mut replacement = service.socket().await;
    echo_signal(&mut host, publish(&presence, "44556677", expires)).await;
    let request = pair(&presence, &device, "44556677");
    rejected(&mut replacement, request.clone(), "controller_conflict").await;
    rejected(&mut host, approve(&presence), "peer_unavailable").await;
    relayed(&mut replacement, &mut host, request).await;
    relayed(&mut host, &mut replacement, approve(&presence)).await;
}

#[tokio::test]
async fn fresh_control_socket_must_complete_the_same_host_and_device_challenge() {
    let service = Service::start(true, false).await;
    let identity = HostIdentity::generate();
    let (mut host, presence) = service.host(&identity, "Mac").await;
    let host_id = presence.host_id.clone();
    let device = MasterIdentity::generate();
    let device_id = "controller".to_string();
    let mut pairing = service.socket().await;
    echo_signal(&mut host, publish(&presence, "00112233", now_unix() + 120)).await;
    relayed(
        &mut pairing,
        &mut host,
        pair(&presence, &device, "00112233"),
    )
    .await;
    relayed(&mut host, &mut pairing, approve(&presence)).await;
    let mut control = service.socket().await;
    let hello = Signal::ConnectHello {
        host_id: host_id.clone(),
        device_id: device_id.clone(),
        device_cert_json: None,
        known_revocation_seq: None,
    };
    relayed(&mut control, &mut host, hello.clone()).await;
    rejected(&mut pairing, hello, "controller_conflict").await;
    let offer = Signal::Offer {
        host_id: host_id.clone(),
        device_id: device_id.clone(),
        sdp: "v=0".into(),
    };
    rejected(&mut control, offer.clone(), "unauthorized").await;
    let nonce = rand::random::<[u8; 32]>();
    relayed(
        &mut host,
        &mut control,
        Signal::ConnectChallenge {
            host_id: host_id.clone(),
            device_id: device_id.clone(),
            nonce_b64: STANDARD.encode(nonce),
            host_pubkey_b64: presence.host_pubkey_b64.clone(),
            host_sig_b64: STANDARD.encode(identity.sign_handshake_nonce(&nonce, &device_id)),
        },
    )
    .await;
    let response = Signal::ConnectResponse {
        host_id: host_id.clone(),
        device_id: device_id.clone(),
        nonce_b64: STANDARD.encode(nonce),
        device_sig_b64: STANDARD.encode(device.sign(&device_auth_transcript(&device_id, &nonce))),
    };
    rejected(&mut pairing, response.clone(), "unauthorized").await;
    relayed(&mut control, &mut host, response).await;
    relayed(&mut control, &mut host, offer).await;
    relayed(
        &mut host,
        &mut control,
        Signal::Answer {
            host_id,
            device_id,
            sdp: "v=0".into(),
        },
    )
    .await;
}

#[tokio::test]
async fn direct_pair_requests_and_http_lookups_share_a_limit_across_sockets() {
    let service = Service::start(true, false).await;
    let (mut host, presence) = service.host(&HostIdentity::generate(), "Mac").await;
    let device = MasterIdentity::generate();
    let mut ws = service.socket().await;
    for _ in 0..14 {
        rejected(
            &mut ws,
            pair(&presence, &device, "12345678"),
            "invalid_pairing",
        )
        .await;
    }
    assert_eq!(service.resolve("12345678").await.status(), 404);
    assert_eq!(service.resolve("12345678").await.status(), 429);
    let mut next = service.socket().await;
    rejected(
        &mut next,
        pair(&presence, &device, "12345678"),
        "rate_limited",
    )
    .await;
    // Ordering barrier: no failed attempt was enqueued to the host.
    echo_signal(&mut host, publish(&presence, "87654321", now_unix() + 120)).await;
}
