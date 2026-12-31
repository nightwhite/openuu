use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use openuu_core::account::{DeviceCertificate, RevocationEvent};
use openuu_core::auth::MasterIdentity;
use openuu_nsh_ext::account_client::{AccountClient, AccountDirectoryStream};
use openuu_server::testsupport::TestDatabase;
use openuu_server::webauthn::WebAuthnConfig;
use openuu_server::{AppState, SignalConfig, build_router};
use serde_json::{Value, json};
use tokio::net::TcpListener;

async fn spawn_account_signal() -> (SocketAddr, tokio::task::JoinHandle<()>, TestDatabase) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let test_db = TestDatabase::new().await;
    let cfg = SignalConfig {
        bind_addr: addr,
        stun_urls: vec!["stun:stun.openuu.test:3478".into()],
        turn_urls: Vec::new(),
        turn_shared_secret: None,
        turn_ttl_secs: 600,
        database_url: test_db.database_url().to_string(),
        webauthn: WebAuthnConfig::default(),
        allow_legacy_mode: false,
        trust_proxy_headers: false,
    };
    let app = build_router(AppState::new(cfg).await.unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, task, test_db)
}

fn fresh_test_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "openuu-acct-client-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn account_client_registers_enrolls_renames_streams_presence_and_verifies_host_cert() {
    let (addr, server_task, _test_db) = spawn_account_signal().await;
    let ws_url = format!("ws://{addr}/ws");
    let dir_a = fresh_test_dir("reg-a");
    let dir_b = fresh_test_dir("reg-b");

    let client_a = AccountClient::new_for_test(dir_a.clone());
    let reg = client_a
        .register_with_recovery_key(&ws_url, "Mac Studio", "")
        .await
        .unwrap();
    let reg_json: Value = serde_json::from_str(&reg).unwrap();
    let recovery_secret = reg_json["recoverySecret"].as_str().unwrap().to_string();
    assert!(recovery_secret.starts_with("rsdesk-rk1:"));
    let dev_a_id = reg_json["state"]["deviceId"].as_str().unwrap().to_string();

    // Second device joins with the same recovery key
    let client_b = AccountClient::new_for_test(dir_b.clone());
    let login_b = client_b
        .login_with_recovery_key(&ws_url, "我的 MacBook", &recovery_secret)
        .await
        .unwrap();
    let login_b_json: Value = serde_json::from_str(&login_b).unwrap();
    let dev_b_id = login_b_json["state"]["deviceId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(dev_a_id, dev_b_id);

    // Open directory stream on B, then rename A -> B receives `renamed` event
    let stream_b = AccountDirectoryStream::connect(dir_b.clone())
        .await
        .unwrap();
    let first_ev: Value = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(3), stream_b.next_event())
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(first_ev["type"], "snapshot");
    assert_eq!(first_ev["devices"].as_array().unwrap().len(), 2);

    client_a
        .rename_device(&dev_a_id, "办公室 Mac")
        .await
        .unwrap();

    let mut saw_rename = false;
    for _ in 0..4 {
        let ev_str = tokio::time::timeout(Duration::from_secs(3), stream_b.next_event())
            .await
            .unwrap()
            .unwrap();
        let ev: Value = serde_json::from_str(&ev_str).unwrap();
        if ev["type"] == "renamed" {
            assert_eq!(ev["deviceId"], dev_a_id);
            assert_eq!(ev["displayName"], "办公室 Mac");
            saw_rename = true;
            break;
        }
    }
    assert!(
        saw_rename,
        "expected renamed event on peer directory stream"
    );

    // Verify host certificate extraction rejects tampered host_pubkey_b64 (Review Focus #5)
    let master = MasterIdentity::from_wallet_secret(&recovery_secret).unwrap();
    let host_pk = [0x42u8; 32];
    let valid_cert = DeviceCertificate::sign(
        &master,
        openuu_core::account::DeviceCertParams {
            cert_version: 2,
            device_id: dev_a_id.clone(),
            device_pubkey: openuu_core::auth::DeviceSubkeyVerifyingKey::Ed25519([3u8; 32]),
            host_pubkey_b64: Some(STANDARD.encode(host_pk)),
            platform: openuu_core::protocol::DevicePlatform::MacOs,
            capabilities: openuu_core::account::DeviceCapabilities {
                can_be_controlled: true,
                can_control: true,
            },
            issued_at_unix: 1_733_280_000,
        },
    );
    let extracted = client_b
        .verify_host_cert_and_extract_pubkey(
            &serde_json::to_string(&valid_cert).unwrap(),
            &dev_a_id,
        )
        .unwrap();
    assert_eq!(extracted, STANDARD.encode(host_pk));

    // M7: valid certificate for dev_a_id MUST be rejected when connecting to a different target host_id
    assert!(
        client_b
            .verify_host_cert_and_extract_pubkey(
                &serde_json::to_string(&valid_cert).unwrap(),
                "dev_other_mac_id"
            )
            .is_err(),
        "valid host cert for another device_id must be rejected"
    );

    let mut tampered = valid_cert.clone();
    tampered.host_pubkey_b64 = Some(STANDARD.encode([0x99u8; 32]));
    assert!(
        client_b
            .verify_host_cert_and_extract_pubkey(
                &serde_json::to_string(&tampered).unwrap(),
                &dev_a_id
            )
            .is_err(),
        "tampered host_pubkey_b64 in DeviceCertificate must be rejected"
    );

    stream_b.disconnect();
    server_task.abort();
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[tokio::test]
async fn account_client_revoke_retries_on_409_conflict_and_revoked_peer_wipes_local_state() {
    let (addr, server_task, _test_db) = spawn_account_signal().await;
    let base = format!("http://{addr}");
    let ws_url = format!("ws://{addr}/ws");
    let dir_a = fresh_test_dir("rev-a");
    let dir_b = fresh_test_dir("rev-b");

    let client_a = AccountClient::new_for_test(dir_a.clone());
    let reg = client_a
        .register_with_recovery_key(&ws_url, "Admin Mac", "")
        .await
        .unwrap();
    let reg_json: Value = serde_json::from_str(&reg).unwrap();
    let recovery_secret = reg_json["recoverySecret"].as_str().unwrap().to_string();

    let client_b = AccountClient::new_for_test(dir_b.clone());
    let login_b = client_b
        .login_with_recovery_key(&ws_url, "Lost MacBook", &recovery_secret)
        .await
        .unwrap();
    let dev_b_id = serde_json::from_str::<Value>(&login_b).unwrap()["state"]["deviceId"]
        .as_str()
        .unwrap()
        .to_string();

    assert!(dir_b.join("account_state.json").exists());
    assert!(dir_b.join("master_identity.seed").exists());

    // Open B's live WS stream before revocation
    let stream_b = AccountDirectoryStream::connect(dir_b.clone())
        .await
        .unwrap();
    let _snap = tokio::time::timeout(Duration::from_secs(3), stream_b.next_event())
        .await
        .unwrap()
        .unwrap();

    // Advance server revocation seq to 1 externally so client_a's cached seq (0) is stale -> forces 409 retry path if seq races
    let master = MasterIdentity::from_wallet_secret(&recovery_secret).unwrap();
    let http = reqwest::Client::new();
    let owner_pk_b64 = STANDARD.encode(master.public_key_bytes());
    let ch: Value = http
        .post(format!("{base}/v2/auth/recovery/challenge"))
        .json(&json!({ "owner_pubkey_b64": owner_pk_b64 }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sig = master.sign(
        &STANDARD
            .decode(ch["challenge_b64"].as_str().unwrap())
            .unwrap(),
    );
    let tok = http
        .post(format!("{base}/v2/auth/recovery/verify"))
        .json(&json!({
            "challenge_id": ch["challenge_id"],
            "owner_pubkey_b64": owner_pk_b64,
            "signature_b64": STANDARD.encode(sig),
            "create_if_missing": false,
        }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["session_token"]
        .as_str()
        .unwrap()
        .to_string();
    let pre_ev = RevocationEvent::sign(&master, 1, "dev_old_ghost".into(), 1_733_280_050);
    http.post(format!("{base}/v2/devices/dev_old_ghost/revoke/finish"))
        .bearer_auth(&tok)
        .json(&json!({ "event": pre_ev }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    // client_a revokes dev_b_id -> allocates seq=2 (handling conflict if raced) and succeeds
    let rev_res = client_a.revoke_device(&dev_b_id).await.unwrap();
    let rev_json: Value = serde_json::from_str(&rev_res).unwrap();
    assert_eq!(rev_json["seq"], 2);

    // B's stream must receive `revoked_self` AND immediately wipe local files on disk
    let mut got_revoked_self = false;
    for _ in 0..6 {
        let ev_str = tokio::time::timeout(Duration::from_secs(3), stream_b.next_event())
            .await
            .unwrap()
            .unwrap();
        let ev: Value = serde_json::from_str(&ev_str).unwrap();
        if ev["type"] == "revoked_self" {
            got_revoked_self = true;
            break;
        }
    }
    assert!(got_revoked_self, "revoked peer must emit revoked_self");
    assert!(
        !dir_b.join("account_state.json").exists(),
        "revoked peer must wipe account_state.json"
    );
    assert!(
        !dir_b.join("master_identity.seed").exists(),
        "revoked peer must wipe master_identity.seed"
    );

    stream_b.disconnect();
    server_task.abort();
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[tokio::test]
async fn qr_enrollment_transfers_master_identity_e2e_encrypted_and_enrolls_new_device() {
    let (addr, server_task, _test_db) = spawn_account_signal().await;
    let ws_url = format!("ws://{addr}/ws");
    let dir_trusted = fresh_test_dir("qr-trusted");
    let dir_new = fresh_test_dir("qr-new");

    let trusted = AccountClient::new_for_test(dir_trusted.clone());
    let reg = trusted
        .register_with_recovery_key(&ws_url, "Trusted Mac", "")
        .await
        .unwrap();
    let owner_id_trusted = serde_json::from_str::<Value>(&reg).unwrap()["state"]["ownerId"]
        .as_str()
        .unwrap()
        .to_string();

    // Trusted device generates a QR enrollment URI carrying an ephemeral encrypted envelope in a single-use server slot
    let qr_raw = trusted.create_qr_enrollment_session().await.unwrap();
    let qr_json: Value = serde_json::from_str(&qr_raw).unwrap();
    let qr_uri = qr_json["qrUri"].as_str().unwrap().to_string();
    // The scheme keeps its pre-rename spelling so a pre-rename peer can scan it.
    assert!(qr_uri.starts_with("rsdesk://enroll?"));

    // Brand-new device scans/pastes QR URI -> decrypts E2E envelope -> enrolls itself under same owner_id!
    let new_dev = AccountClient::new_for_test(dir_new.clone());
    let joined = new_dev
        .join_via_qr_enrollment(&qr_uri, "新设备 MacBook")
        .await
        .unwrap();
    let joined_json: Value = serde_json::from_str(&joined).unwrap();
    assert_eq!(joined_json["state"]["ownerId"], owner_id_trusted);
    assert_eq!(joined_json["state"]["displayName"], "新设备 MacBook");

    // Reusing the same QR URI must fail because the server slot is single-use
    let dir_replay = fresh_test_dir("qr-replay");
    let replay = AccountClient::new_for_test(dir_replay.clone());
    assert!(
        replay
            .join_via_qr_enrollment(&qr_uri, "Replay Device")
            .await
            .is_err()
    );

    server_task.abort();
    let _ = std::fs::remove_dir_all(&dir_trusted);
    let _ = std::fs::remove_dir_all(&dir_new);
    let _ = std::fs::remove_dir_all(&dir_replay);
}

#[tokio::test]
async fn account_client_enforces_biometric_gate_and_signs_passkey_admin_headers() {
    let (addr, server_task, _test_db) = spawn_account_signal().await;
    let ws_url = format!("ws://{addr}/ws");
    let dir = fresh_test_dir("bio-gate");

    let client = AccountClient::new_for_test(dir.clone());
    let reg = client
        .register_with_recovery_key(&ws_url, "Protected Mac", "")
        .await
        .unwrap();
    let dev_id = serde_json::from_str::<Value>(&reg).unwrap()["state"]["deviceId"]
        .as_str()
        .unwrap()
        .to_string();

    // Production constructor on macOS must default to Keychain storage (I1)
    let prod = AccountClient::new(dir.clone());
    #[cfg(target_os = "macos")]
    assert!(prod.uses_platform_keychain());
    #[cfg(not(target_os = "macos"))]
    assert!(!prod.uses_platform_keychain());

    // When owner authorization is denied, revoke, QR enrollment, passkey delete, and export MUST fail!
    let denied = AccountClient::new_for_test(dir.clone()).with_owner_authorizer(|_| false);
    assert!(
        denied
            .revoke_device(&dev_id)
            .await
            .unwrap_err()
            .contains("身份验证已取消")
    );
    assert!(
        denied
            .create_qr_enrollment_session()
            .await
            .unwrap_err()
            .contains("身份验证已取消")
    );
    assert!(
        denied
            .delete_passkey("cred-1")
            .await
            .unwrap_err()
            .contains("身份验证已取消")
    );
    assert!(
        denied
            .export_recovery_secret()
            .unwrap_err()
            .contains("身份验证已取消")
    );

    // I3: list_passkeys signs owner headers and succeeds against real openuu-server
    let list_json = client.list_passkeys().await.unwrap();
    let parsed: Value = serde_json::from_str(&list_json).unwrap();
    assert!(parsed["passkeys"].as_array().is_some());

    server_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The keys that sign in to a service also sign what others go by: the account's certificates, and the answers of a
/// Mac. A service in the wrong hands asks for a signature on a text of its own in place of a nonce.
#[tokio::test]
async fn a_service_gets_no_signature_on_a_text_of_its_own() {
    use axum::Router;
    use axum::routing::post;

    async fn text_of_its_own() -> axum::Json<Value> {
        let text = STANDARD.encode(b"rsdesk-v2-device-cert: for a device of the service");
        axum::Json(json!({"challenge_id": "ch", "challenge_b64": text, "nonce_b64": text}))
    }
    let signed = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let keep = std::sync::Arc::clone(&signed);
    let verify = post(move |body: axum::Json<Value>| async move {
        keep.lock().unwrap().push(body.0);
        axum::Json(json!({"session_token": "token"}))
    });
    let app = Router::new()
        .route("/v2/auth/recovery/challenge", post(text_of_its_own))
        .route("/v2/auth/recovery/verify", verify.clone())
        .route("/v2/auth/device/challenge", post(text_of_its_own))
        .route("/v2/auth/device/verify", verify);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let service = format!("ws://{}/ws", listener.local_addr().unwrap());
    let serving = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let client = AccountClient::new_for_test(fresh_test_dir("own-text"));
    let account = client.register_with_recovery_key(&service, "Mac", "").await;
    let device = client.device_session_token(&service, "dev").await;
    let identity = openuu_core::auth::HostIdentity::generate();
    let host =
        openuu_hostd::webrtc_peer::authenticate_host_session(&service, "dev", &identity).await;
    assert_eq!(*signed.lock().unwrap(), Vec::<Value>::new());
    assert!(account.is_err() && device.is_err() && host.is_err());
    serving.abort();
}

#[tokio::test]
async fn account_client_rejects_malformed_missing_events_on_revoke_409_conflict() {
    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::post;

    let (real_addr, real_task, _real_db) = spawn_account_signal().await;
    let real_ws = format!("ws://{real_addr}/ws");
    let dir = fresh_test_dir("m5-bad-409");
    let client = AccountClient::new_for_test(dir.clone());
    client
        .register_with_recovery_key(&real_ws, "M5 Mac", "")
        .await
        .unwrap();

    // Mock server that authenticates device token cleanly, returns next_seq=1 on revoke/start,
    // and returns HTTP 409 with malformed missing_events on revoke/finish.
    let app = Router::new()
        .route(
            "/v2/auth/device/challenge",
            post(|| async {
                axum::Json(json!({
                    "challenge_id": "ch-mock",
                    "nonce_b64": STANDARD.encode([0x11u8; 32]),
                }))
            }),
        )
        .route(
            "/v2/auth/device/verify",
            post(|| async {
                axum::Json(json!({
                    "session_token": "tok-mock",
                }))
            }),
        )
        .route(
            "/v2/devices/{id}/revoke/start",
            post(|| async {
                axum::Json(json!({
                    "next_seq": 1,
                    "missing_events": [],
                }))
            }),
        )
        .route(
            "/v2/devices/{id}/revoke/finish",
            post(|| async {
                (
                    StatusCode::CONFLICT,
                    axum::Json(json!({
                        "next_seq": 2,
                        "missing_events": "corrupted-not-an-array",
                    })),
                )
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    let mock_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // Point saved account state at mock server
    let mut st = openuu_nsh_ext::account_client::load_account_state(&dir)
        .unwrap()
        .unwrap();
    st.signal_url = format!("ws://{mock_addr}/ws");
    openuu_nsh_ext::account_client::save_account_state(&dir, &st).unwrap();

    let err = client.revoke_device("dev_victim").await.unwrap_err();
    assert!(
        err.contains("格式无效") || err.contains("撤销增量"),
        "expected hard error on malformed missing_events, got: {err}"
    );

    mock_task.abort();
    real_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn concurrent_atomic_writes_and_immediate_stream_disconnect_do_not_corrupt_or_resurrect() {
    let (addr, sig_task, _test_db) = spawn_account_signal().await;
    let dir = fresh_test_dir("concurrent-atomic-stop");
    let client = AccountClient::new_for_test(dir.clone());
    client
        .register_with_recovery_key(&format!("ws://{addr}/ws"), "Mac Concurrent", "")
        .await
        .unwrap();

    // Concurrent write_atomic_private from 8 threads targeting the same path must never fail with ENOENT or corrupt data
    let target = dir.join("stress.json");
    let mut handles = Vec::new();
    for t in 0..8 {
        let p = target.clone();
        handles.push(std::thread::spawn(move || {
            for i in 0..25 {
                let body = format!("{{\"thread\":{t},\"iter\":{i}}}");
                openuu_nsh_ext::account_client::write_atomic_private(&p, body.as_bytes()).unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let final_raw = std::fs::read_to_string(&target).unwrap();
    let parsed: Value = serde_json::from_str(&final_raw).unwrap();
    assert!(parsed["thread"].is_u64());

    // Calling disconnect() immediately while stream is still performing device_session_token/connect_async
    // followed by sign_out_local_device() must never resurrect account_state.json
    let stream = AccountDirectoryStream::connect(dir.clone()).await.unwrap();
    stream.disconnect();
    let _ = client.sign_out_local_device();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        openuu_nsh_ext::account_client::load_account_state(&dir)
            .unwrap()
            .is_none(),
        "disconnected directory stream must never resurrect wiped account_state.json"
    );

    sig_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn enable_sharing_uses_its_account_directory_and_signs_the_local_platform() {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::net::UnixListener;

    let (addr, sig_task, _test_db) = spawn_account_signal().await;
    let dir = PathBuf::from(format!(
        "/tmp/rsd-share-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let client = AccountClient::new_for_test(dir.clone());
    client
        .register_with_recovery_key(&format!("ws://{addr}/ws"), "Share Test", "")
        .await
        .unwrap();

    let host_key = STANDARD.encode([0x42u8; 32]);
    let listener = UnixListener::bind(dir.join("hostd.sock")).unwrap();
    let expected_key = host_key.clone();
    let server = std::thread::spawn(move || {
        for expected_op in ["status", "bind_account"] {
            let (mut conn, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(conn.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["op"], expected_op);
            let reply = if expected_op == "status" {
                json!({ "host_pubkey_b64": expected_key })
            } else {
                let cert: DeviceCertificate =
                    serde_json::from_str(request["device_cert_json"].as_str().unwrap()).unwrap();
                assert_eq!(cert.host_pubkey_b64.as_deref(), Some(expected_key.as_str()));
                assert_eq!(cert.platform, openuu_core::protocol::DevicePlatform::MacOs);
                json!({ "ok": true })
            };
            writeln!(conn, "{reply}").unwrap();
        }
    });

    client.enable_local_mac_sharing(true).await.unwrap();
    server.join().unwrap();
    let state = openuu_nsh_ext::account_client::load_account_state(&dir)
        .unwrap()
        .unwrap();
    assert_eq!(state.host_pubkey_b64.as_deref(), Some(host_key.as_str()));
    assert!(state.can_be_controlled);
    sig_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Stands in for the sharing service of `dir` and notes what it is asked to do.
#[cfg(unix)]
fn stand_in_service(dir: &std::path::Path) -> std::sync::Arc<std::sync::Mutex<Vec<String>>> {
    use std::io::{BufRead as _, BufReader, Write as _};

    let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let noted = asked.clone();
    let listener = std::os::unix::net::UnixListener::bind(dir.join("hostd.sock")).unwrap();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let mut conn = conn.unwrap();
            let mut line = String::new();
            BufReader::new(conn.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            // A caller that only looks whether the service is up sends nothing.
            let Ok(request) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            noted
                .lock()
                .unwrap()
                .push(request["op"].as_str().unwrap().to_string());
            writeln!(conn, "{}", json!({ "ok": true })).unwrap();
        }
    });
    asked
}

/// The commands must never reach the service of another directory: on a developer's machine that is
/// the one in use, and it ends its session on them.
#[cfg(unix)]
#[tokio::test]
async fn account_changes_reach_the_service_of_the_same_directory() {
    let (addr, server_task, _test_db) = spawn_account_signal().await;
    let ws_url = format!("ws://{addr}/ws");
    // Short paths: the name of a UNIX socket holds about 100 bytes.
    let [dir_a, dir_b] = ["a", "b"].map(|side| {
        let dir = PathBuf::from(format!("/tmp/ou-own-{side}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    });
    let asked_a = stand_in_service(&dir_a);
    let asked_b = stand_in_service(&dir_b);
    let asked = |of: &std::sync::Arc<std::sync::Mutex<Vec<String>>>| {
        std::mem::take(&mut *of.lock().unwrap())
    };

    let client_a = AccountClient::new_for_test(dir_a.clone());
    let account: Value = serde_json::from_str(
        &client_a
            .register_with_recovery_key(&ws_url, "Mac A", "")
            .await
            .unwrap(),
    )
    .unwrap();
    let client_b = AccountClient::new_for_test(dir_b.clone());
    let login_b: Value = serde_json::from_str(
        &client_b
            .login_with_recovery_key(
                &ws_url,
                "Mac B",
                account["recoverySecret"].as_str().unwrap(),
            )
            .await
            .unwrap(),
    )
    .unwrap();
    let id_a = openuu_nsh_ext::account_client::load_account_state(&dir_a)
        .unwrap()
        .unwrap()
        .device_id;
    let id_b = login_b["state"]["deviceId"].as_str().unwrap();
    asked(&asked_a);
    asked(&asked_b);

    client_a.rename_device(&id_a, "Renamed").await.unwrap();
    assert_eq!(asked(&asked_a), ["update_host_name"]);

    let stream_b = AccountDirectoryStream::connect(dir_b.clone())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), stream_b.next_event())
        .await
        .unwrap()
        .unwrap();
    client_a.revoke_device(id_b).await.unwrap();
    assert_eq!(asked(&asked_a), ["sync_revocations"]);
    loop {
        let event = tokio::time::timeout(Duration::from_secs(3), stream_b.next_event())
            .await
            .unwrap()
            .unwrap();
        if event.contains("revoked_self") {
            break;
        }
    }
    assert_eq!(asked(&asked_b), ["unbind_account"]);

    client_a.revoke_device(&id_a).await.unwrap();
    assert_eq!(asked(&asked_a), ["sync_revocations", "unbind_account"]);
    assert_eq!(asked(&asked_b), [] as [&str; 0]);

    stream_b.disconnect();
    server_task.abort();
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[tokio::test]
async fn sign_out_and_pause_sharing_fail_closed_when_hostd_unreachable_and_snapshot_never_trusts_unverified_seq()
 {
    let (addr, sig_task, _test_db) = spawn_account_signal().await;
    // Keep path short so Unix domain socket (<104 bytes on macOS) binds cleanly.
    let dir = PathBuf::from(format!("/tmp/rsd-hfc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let client = AccountClient::new_for_test(dir.clone());
    client
        .register_with_recovery_key(&format!("ws://{addr}/ws"), "Mac Bound", "")
        .await
        .unwrap();

    // Mark local state as hostd-bound (can_be_controlled=true, sharing_enabled=true) with NO hostd.sock
    let mut st = openuu_nsh_ext::account_client::load_account_state(&dir)
        .unwrap()
        .unwrap();
    st.can_be_controlled = true;
    st.sharing_enabled = true;
    openuu_nsh_ext::account_client::save_account_state(&dir, &st).unwrap();

    // Finding #2: pause-sharing MUST fail closed without setting sharing_enabled=false when hostd is unreachable
    let pause_err = client.enable_local_mac_sharing(false).await.unwrap_err();
    assert!(pause_err.contains("暂停") || pause_err.contains("服务"));
    let still_st = openuu_nsh_ext::account_client::load_account_state(&dir)
        .unwrap()
        .unwrap();
    assert!(
        still_st.sharing_enabled,
        "sharing_enabled must stay true when hostd IPC fails"
    );

    // Finding #2: sign-out MUST fail closed without wiping account_state.json when hostd is unreachable
    let signout_err = client.sign_out_local_device().unwrap_err();
    assert!(signout_err.contains("退出失败") || signout_err.contains("绑定"));
    assert!(
        openuu_nsh_ext::account_client::load_account_state(&dir)
            .unwrap()
            .is_some(),
        "account_state.json must not be wiped when hostd unbind fails"
    );

    // Finding #7: a directory snapshot with empty revocations and unsigned max_revocation_seq=99
    // must NOT advance local max_revocation_seq in account_state.json.
    let mock_ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_ws_addr = mock_ws_listener.local_addr().unwrap();
    let real_http_base = format!("http://{addr}");
    let mock_http = reqwest::Client::new();
    let ws_app = axum::Router::new()
        .route(
            "/v2/auth/device/challenge",
            axum::routing::post({
                let http = mock_http.clone();
                let base = real_http_base.clone();
                move |body: axum::Json<Value>| async move {
                    let resp: Value = http
                        .post(format!("{base}/v2/auth/device/challenge"))
                        .json(&body.0)
                        .send()
                        .await
                        .unwrap()
                        .json()
                        .await
                        .unwrap();
                    axum::Json(resp)
                }
            }),
        )
        .route(
            "/v2/auth/device/verify",
            axum::routing::post({
                let http = mock_http.clone();
                let base = real_http_base.clone();
                move |body: axum::Json<Value>| async move {
                    let resp: Value = http
                        .post(format!("{base}/v2/auth/device/verify"))
                        .json(&body.0)
                        .send()
                        .await
                        .unwrap()
                        .json()
                        .await
                        .unwrap();
                    axum::Json(resp)
                }
            }),
        )
        .route(
            "/ws",
            axum::routing::get(|ws: axum::extract::ws::WebSocketUpgrade| async move {
                ws.on_upgrade(|mut socket| async move {
                    let _ = socket.recv().await;
                    let fake_snap = json!({
                        "type": "device_directory_snapshot",
                        "devices": [],
                        "revocations": [],
                        "max_revocation_seq": 99
                    })
                    .to_string();
                    let _ = socket
                        .send(axum::extract::ws::Message::Text(fake_snap.into()))
                        .await;
                    tokio::time::sleep(Duration::from_millis(300)).await;
                })
            }),
        );
    let mock_ws_task = tokio::spawn(async move {
        axum::serve(mock_ws_listener, ws_app).await.unwrap();
    });

    let mut st_ws = openuu_nsh_ext::account_client::load_account_state(&dir)
        .unwrap()
        .unwrap();
    st_ws.signal_url = format!("ws://{mock_ws_addr}/ws");
    openuu_nsh_ext::account_client::save_account_state(&dir, &st_ws).unwrap();

    let stream = AccountDirectoryStream::connect(dir.clone()).await.unwrap();
    let ev = tokio::time::timeout(Duration::from_secs(3), stream.next_event())
        .await
        .unwrap()
        .unwrap();
    let ev_json: Value = serde_json::from_str(&ev).unwrap();
    assert_eq!(ev_json["type"].as_str(), Some("snapshot"));
    assert_eq!(
        ev_json["maxRevocationSeq"].as_u64(),
        Some(0),
        "unsigned max_revocation_seq=99 with empty revocations must NOT advance watermark"
    );
    stream.disconnect();
    let persisted_after_snap = openuu_nsh_ext::account_client::load_account_state(&dir)
        .unwrap()
        .unwrap();
    assert_eq!(persisted_after_snap.max_revocation_seq, 0);

    // Restore signal_url and start a mock hostd.sock responder: now pause & sign-out MUST succeed
    let mut st_restore = persisted_after_snap;
    st_restore.signal_url = format!("ws://{addr}/ws");
    openuu_nsh_ext::account_client::save_account_state(&dir, &st_restore).unwrap();

    #[cfg(unix)]
    {
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::os::unix::net::UnixListener;

        let sock_path = dir.join("hostd.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let hostd_mock = std::thread::spawn(move || {
            for _ in 0..2 {
                if let Ok((mut conn, _)) = unix_listener.accept() {
                    let mut line = String::new();
                    let mut reader = BufReader::new(conn.try_clone().unwrap());
                    let _ = reader.read_line(&mut line);
                    let _ = conn.write_all(b"{\"ok\":true}\n");
                    let _ = conn.flush();
                }
            }
        });

        client.enable_local_mac_sharing(false).await.unwrap();
        let after_pause = openuu_nsh_ext::account_client::load_account_state(&dir)
            .unwrap()
            .unwrap();
        assert!(!after_pause.sharing_enabled);

        assert!(client.sign_out_local_device().unwrap());
        assert!(
            openuu_nsh_ext::account_client::load_account_state(&dir)
                .unwrap()
                .is_none()
        );
        let _ = hostd_mock.join();
    }

    mock_ws_task.abort();
    sig_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn stale_dead_hostd_sock_does_not_block_controller_only_sign_out_or_pause() {
    use std::os::unix::net::UnixListener;

    let (addr, sig_task, _test_db) = spawn_account_signal().await;
    let dir = PathBuf::from(format!("/tmp/rsd-stale-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Create a stale hostd.sock file (listener bound then dropped -> ECONNREFUSED, no daemon running)
    let sock_path = dir.join("hostd.sock");
    {
        let _listener = UnixListener::bind(&sock_path).unwrap();
    }
    assert!(sock_path.exists(), "stale socket file remains on disk");

    let client = AccountClient::new_for_test(dir.clone());
    client
        .register_with_recovery_key(&format!("ws://{addr}/ws"), "Controller Only Mac", "")
        .await
        .unwrap();

    // Controller-only state (can_be_controlled=false, sharing_enabled=false) with stale hostd.sock:
    // both pause-sharing(false) and sign-out MUST succeed cleanly.
    client.enable_local_mac_sharing(false).await.unwrap();
    assert!(client.sign_out_local_device().unwrap());
    assert!(
        openuu_nsh_ext::account_client::load_account_state(&dir)
            .unwrap()
            .is_none()
    );

    sig_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}
