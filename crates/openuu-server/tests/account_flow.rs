use std::net::SocketAddr;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ciborium::Value as CborValue;
use ed25519_dalek::{Signer as _, SigningKey};
use futures_util::{SinkExt as _, StreamExt as _};
use openuu_core::account::{
    DeviceCapabilities, DeviceCertParams, DeviceCertificate, EncryptedMasterVault, OwnerId,
    RevocationEvent, sign_passkey_admin, sign_passkey_bind, webauthn_prf_eval_first,
};
use openuu_core::auth::{DeviceSubkeyVerifyingKey, HostIdentity, MasterIdentity};
use openuu_core::protocol::{
    DeviceActor, DevicePlatform, SignalMessage, WINDOWS_PLATFORM_CAPABILITY_HEADER,
};
use openuu_server::testsupport::TestDatabase;
use openuu_server::webauthn::WebAuthnConfig;
use openuu_server::{AppState, SignalConfig, build_router};
use p256::ecdsa::SigningKey as P256SigningKey;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

async fn spawn_account_server(
    webauthn: WebAuthnConfig,
    allow_legacy_mode: bool,
) -> (SocketAddr, TestDatabase) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let test_db = TestDatabase::new().await;
    let cfg = SignalConfig {
        bind_addr: addr,
        stun_urls: vec!["stun:stun.openuu.test:3478".into()],
        turn_urls: vec!["turns:turn.openuu.test:5349?transport=tcp".into()],
        turn_shared_secret: Some("test-turn-secret".into()),
        turn_ttl_secs: 3600,
        database_url: test_db.database_url().to_string(),
        webauthn,
        allow_legacy_mode,
        trust_proxy_headers: false,
    };
    let router = build_router(AppState::new(cfg).await.unwrap());
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    (addr, test_db)
}

async fn recovery_login(
    http: &reqwest::Client,
    base: &str,
    owner: &MasterIdentity,
    create_if_missing: bool,
) -> (String, Value) {
    let owner_pk_b64 = STANDARD.encode(owner.public_key_bytes());
    let ch: Value = http
        .post(format!("{base}/v2/auth/recovery/challenge"))
        .json(&json!({ "owner_pubkey_b64": owner_pk_b64 }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let challenge_id = ch["challenge_id"].as_str().unwrap().to_string();
    let challenge_b64 = ch["challenge_b64"].as_str().unwrap().to_string();
    let challenge_bytes = STANDARD.decode(&challenge_b64).unwrap();
    let sig = owner.sign(&challenge_bytes);

    let resp = http
        .post(format!("{base}/v2/auth/recovery/verify"))
        .json(&json!({
            "challenge_id": challenge_id,
            "owner_pubkey_b64": owner_pk_b64,
            "signature_b64": STANDARD.encode(sig),
            "create_if_missing": create_if_missing,
            "display_name": "测试账户",
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let token = resp["session_token"].as_str().unwrap().to_string();
    (token, resp)
}

async fn device_login(
    http: &reqwest::Client,
    base: &str,
    device_id: &str,
    actor: &str,
    signing_key: &SigningKey,
) -> reqwest::Response {
    let ch: Value = http
        .post(format!("{base}/v2/auth/device/challenge"))
        .json(&json!({ "device_id": device_id, "actor": actor }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let challenge_id = ch["challenge_id"].as_str().unwrap().to_string();
    let nonce_bytes = STANDARD.decode(ch["nonce_b64"].as_str().unwrap()).unwrap();
    let sig = signing_key.sign(&nonce_bytes);
    http.post(format!("{base}/v2/auth/device/verify"))
        .json(&json!({
            "challenge_id": challenge_id,
            "device_id": device_id,
            "actor": actor,
            "signature_b64": STANDARD.encode(sig.to_bytes()),
        }))
        .send()
        .await
        .unwrap()
}

fn build_es256_cose_key(sk: &P256SigningKey) -> Vec<u8> {
    let ep = sk.verifying_key().to_encoded_point(false);
    let x = ep.x().unwrap()[..].to_vec();
    let y = ep.y().unwrap()[..].to_vec();
    let map = CborValue::Map(vec![
        (CborValue::Integer(1.into()), CborValue::Integer(2.into())),
        (
            CborValue::Integer(3.into()),
            CborValue::Integer((-7).into()),
        ),
        (
            CborValue::Integer((-1).into()),
            CborValue::Integer(1.into()),
        ),
        (CborValue::Integer((-2).into()), CborValue::Bytes(x)),
        (CborValue::Integer((-3).into()), CborValue::Bytes(y)),
    ]);
    let mut out = Vec::new();
    ciborium::into_writer(&map, &mut out).unwrap();
    out
}

fn build_attestation(rp_id: &str, cred_id: &[u8], cose_key: &[u8]) -> Vec<u8> {
    let mut auth_data = Vec::new();
    auth_data.extend_from_slice(&Sha256::digest(rp_id.as_bytes()));
    auth_data.push(0x45); // UP | UV | AT
    auth_data.extend_from_slice(&1u32.to_be_bytes());
    auth_data.extend_from_slice(&[0u8; 16]);
    auth_data.extend_from_slice(&(cred_id.len() as u16).to_be_bytes());
    auth_data.extend_from_slice(cred_id);
    auth_data.extend_from_slice(cose_key);
    let att = CborValue::Map(vec![
        (
            CborValue::Text("fmt".into()),
            CborValue::Text("none".into()),
        ),
        (
            CborValue::Text("authData".into()),
            CborValue::Bytes(auth_data),
        ),
        (CborValue::Text("attStmt".into()), CborValue::Map(vec![])),
    ]);
    let mut out = Vec::new();
    ciborium::into_writer(&att, &mut out).unwrap();
    out
}

#[tokio::test]
async fn directory_filters_windows_for_legacy_clients_without_losing_revocations() {
    let (addr, _db) = spawn_account_server(WebAuthnConfig::default(), false).await;
    let base = format!("http://{addr}");
    let ws_url = format!("ws://{addr}/ws");
    let http = reqwest::Client::new();
    let owner = MasterIdentity::generate();
    let (owner_token, _) = recovery_login(&http, &base, &owner, true).await;
    let phone_key = SigningKey::generate(&mut rand::rngs::OsRng);
    let host_key = HostIdentity::generate();
    for (id, platform, host_pk) in [
        ("compat-phone", DevicePlatform::Ios, None),
        (
            "compat-windows",
            DevicePlatform::Windows,
            Some(STANDARD.encode(host_key.public_key_bytes())),
        ),
        ("compat-revoked", DevicePlatform::Android, None),
    ] {
        let cert = DeviceCertificate::sign(
            &owner,
            DeviceCertParams {
                cert_version: 1,
                device_id: id.into(),
                device_pubkey: DeviceSubkeyVerifyingKey::Ed25519(
                    phone_key.verifying_key().to_bytes(),
                ),
                host_pubkey_b64: host_pk,
                platform,
                capabilities: DeviceCapabilities {
                    can_be_controlled: platform == DevicePlatform::Windows,
                    can_control: true,
                },
                issued_at_unix: 1_733_280_000,
            },
        );
        http.post(format!("{base}/v2/devices/enroll"))
            .bearer_auth(&owner_token)
            .json(&json!({ "display_name": id, "device_cert": cert }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }
    let revocation = RevocationEvent::sign(&owner, 1, "compat-revoked".into(), 1_733_280_010);
    http.post(format!("{base}/v2/devices/compat-revoked/revoke/finish"))
        .bearer_auth(&owner_token)
        .json(&json!({ "event": revocation }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    for supports_windows in [false, true] {
        let mut request = http
            .get(format!("{base}/v2/devices"))
            .bearer_auth(&owner_token);
        if supports_windows {
            request = request.header(WINDOWS_PLATFORM_CAPABILITY_HEADER, "1");
        }
        let body: Value = request
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let devices = body["devices"].as_array().unwrap();
        assert_eq!(devices.len(), if supports_windows { 2 } else { 1 });
        assert_eq!(
            devices.iter().any(|d| d["platform"] == "windows"),
            supports_windows
        );
        assert_eq!(body["revocations"].as_array().unwrap().len(), 1);
    }

    let token = device_login(&http, &base, "compat-phone", "controller", &phone_key)
        .await
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["session_token"]
        .as_str()
        .unwrap()
        .to_string();
    let (mut legacy, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let mut request = ws_url.as_str().into_client_request().unwrap();
    request
        .headers_mut()
        .insert(WINDOWS_PLATFORM_CAPABILITY_HEADER, "1".parse().unwrap());
    let (mut current, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    let auth = serde_json::to_string(&SignalMessage::AuthSession {
        session_token: token,
        device_id: "compat-phone".into(),
        actor: DeviceActor::Controller,
        last_revocation_seq: 0,
    })
    .unwrap();
    for ws in [&mut legacy, &mut current] {
        ws.send(Message::Text(auth.clone().into())).await.unwrap();
    }
    for (ws, supports_windows) in [(&mut legacy, false), (&mut current, true)] {
        let message = tokio::time::timeout(Duration::from_secs(3), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let snapshot: Value = serde_json::from_str(&message.into_text().unwrap()).unwrap();
        assert_eq!(snapshot["type"], "device_directory_snapshot");
        let devices = snapshot["devices"].as_array().unwrap();
        assert_eq!(
            devices.iter().any(|d| d["platform"] == "windows"),
            supports_windows
        );
        assert_eq!(snapshot["revocations"].as_array().unwrap().len(), 1);
    }

    let extra = DeviceCertificate::sign(
        &owner,
        DeviceCertParams {
            cert_version: 1,
            device_id: "compat-extra".into(),
            device_pubkey: DeviceSubkeyVerifyingKey::Ed25519(phone_key.verifying_key().to_bytes()),
            host_pubkey_b64: None,
            platform: DevicePlatform::MacOs,
            capabilities: DeviceCapabilities {
                can_be_controlled: false,
                can_control: true,
            },
            issued_at_unix: 1_733_280_000,
        },
    );
    http.post(format!("{base}/v2/devices/enroll"))
        .bearer_auth(&owner_token)
        .json(&json!({ "display_name": "extra", "device_cert": extra }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    for (ws, supports_windows) in [(&mut legacy, false), (&mut current, true)] {
        let snapshot = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let message = ws.next().await.unwrap().unwrap();
                let Ok(text) = message.into_text() else {
                    continue;
                };
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if value["type"] == "device_directory_snapshot"
                    && value["devices"]
                        .as_array()
                        .is_some_and(|ds| ds.iter().any(|d| d["device_id"] == "compat-extra"))
                {
                    break value;
                }
            }
        })
        .await
        .unwrap();
        let devices = snapshot["devices"].as_array().unwrap();
        assert_eq!(
            devices.iter().any(|d| d["platform"] == "windows"),
            supports_windows
        );
        assert_eq!(snapshot["revocations"].as_array().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn recovery_key_creates_account_enrolls_mac_and_phone_and_streams_presence_and_rename() {
    let (addr, _db) = spawn_account_server(WebAuthnConfig::default(), false).await;
    let base = format!("http://{addr}");
    let ws_url = format!("ws://{addr}/ws");
    let http = reqwest::Client::new();

    let owner = MasterIdentity::generate();
    let (owner_tok, _) = recovery_login(&http, &base, &owner, true).await;

    let mac_ctrl_sk = SigningKey::generate(&mut rand::rngs::OsRng);
    let mac_host = HostIdentity::generate();
    let mac_cert = DeviceCertificate::sign(
        &owner,
        DeviceCertParams {
            cert_version: 1,
            device_id: "dev_mac_1".into(),
            device_pubkey: DeviceSubkeyVerifyingKey::Ed25519(
                mac_ctrl_sk.verifying_key().to_bytes(),
            ),
            host_pubkey_b64: Some(STANDARD.encode(mac_host.public_key_bytes())),
            platform: DevicePlatform::MacOs,
            capabilities: DeviceCapabilities {
                can_be_controlled: true,
                can_control: true,
            },
            issued_at_unix: 1_733_280_000,
        },
    );
    let phone_sk = SigningKey::generate(&mut rand::rngs::OsRng);
    let phone_cert = DeviceCertificate::sign(
        &owner,
        DeviceCertParams {
            cert_version: 1,
            device_id: "dev_phone_1".into(),
            device_pubkey: DeviceSubkeyVerifyingKey::Ed25519(phone_sk.verifying_key().to_bytes()),
            host_pubkey_b64: None,
            platform: DevicePlatform::Ios,
            capabilities: DeviceCapabilities {
                can_be_controlled: false,
                can_control: true,
            },
            issued_at_unix: 1_733_280_001,
        },
    );

    for (name, cert) in [("Mac Studio", &mac_cert), ("我的 iPhone", &phone_cert)] {
        http.post(format!("{base}/v2/devices/enroll"))
            .bearer_auth(&owner_tok)
            .json(&json!({ "display_name": name, "device_cert": cert }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }

    // Phone connects over WS using its own device session token
    let phone_tok = device_login(&http, &base, "dev_phone_1", "controller", &phone_sk)
        .await
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["session_token"]
        .as_str()
        .unwrap()
        .to_string();

    let (mut phone_ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    phone_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::AuthSession {
                session_token: phone_tok.clone(),
                device_id: "dev_phone_1".into(),
                actor: DeviceActor::Controller,
                last_revocation_seq: 0,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();

    let snap_txt = tokio::time::timeout(Duration::from_secs(3), phone_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    let snap: SignalMessage = serde_json::from_str(&snap_txt).unwrap();
    assert!(
        matches!(snap, SignalMessage::DeviceDirectorySnapshot { devices, .. } if devices.len() == 2)
    );

    // Rename Mac Studio via PATCH -> phone WS must receive DeviceRenamed live
    http.patch(format!("{base}/v2/devices/dev_mac_1"))
        .bearer_auth(&phone_tok)
        .json(&json!({ "display_name": "工作室 Mac" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let renamed_txt = tokio::time::timeout(Duration::from_secs(3), phone_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    let renamed: SignalMessage = serde_json::from_str(&renamed_txt).unwrap();
    assert_eq!(
        renamed,
        SignalMessage::DeviceRenamed {
            device_id: "dev_mac_1".into(),
            display_name: "工作室 Mac".into(),
        }
    );

    // Bearer-authenticated /v1/ice-config works for account session
    let ice_resp = http
        .get(format!("{base}/v1/ice-config"))
        .bearer_auth(&phone_tok)
        .send()
        .await
        .unwrap();
    assert_eq!(ice_resp.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn passkey_register_vault_wrap_and_login_returns_ciphertext_and_isolates_accounts() {
    let rp_id = "openuu.example.com";
    let cfg = WebAuthnConfig {
        rp_id: Some(rp_id.into()),
        rp_origins: vec![format!("https://{rp_id}")],
        apple_app_ids: vec!["TEAM1.dev.openuu.app".into()],
        android_package_name: "dev.openuu.app".into(),
        android_cert_sha256: vec!["11:22".into()],
    };
    let (addr, _db) = spawn_account_server(cfg, false).await;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    let owner_a = MasterIdentity::generate();
    let owner_b = MasterIdentity::generate();
    let p256_sk = P256SigningKey::random(&mut rand::rngs::OsRng);
    let cose = build_es256_cose_key(&p256_sk);
    let cred_id = b"cred-apple-01";
    let cred_id_b64 = URL_SAFE_NO_PAD.encode(cred_id);

    let reg_start: Value = http
        .post(format!("{base}/v2/auth/passkey/register/start"))
        .json(&json!({ "owner_pubkey_b64": STANDARD.encode(owner_a.public_key_bytes()), "label": "iCloud 通行密钥" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let reg_ch_id = reg_start["challenge_id"].as_str().unwrap();
    let reg_ch = reg_start["challenge_b64url"].as_str().unwrap();
    assert_eq!(
        STANDARD
            .decode(reg_start["prf_eval_first_b64"].as_str().unwrap())
            .unwrap(),
        webauthn_prf_eval_first().to_vec()
    );

    let reg_cdj = serde_json::to_vec(&json!({
        "type": "webauthn.create",
        "challenge": reg_ch,
        "origin": format!("https://{rp_id}"),
    }))
    .unwrap();
    let att_obj = build_attestation(rp_id, cred_id, &cose);
    let vault = EncryptedMasterVault::seal(
        &owner_a.seed_bytes(),
        &owner_a.public_key_bytes(),
        cred_id,
        &[0x77u8; 32],
        [0x12u8; 32],
        [0x34u8; 12],
    )
    .unwrap();

    let bind_sig = sign_passkey_bind(&owner_a, reg_ch_id, &cred_id_b64);
    http.post(format!("{base}/v2/auth/passkey/register/finish"))
        .json(&json!({
            "challenge_id": reg_ch_id,
            "owner_pubkey_b64": STANDARD.encode(owner_a.public_key_bytes()),
            "owner_sig_b64": STANDARD.encode(&bind_sig),
            "display_name": "账户 A",
            "label": "iCloud 通行密钥",
            "client_data_json_b64": URL_SAFE_NO_PAD.encode(&reg_cdj),
            "attestation_object_b64": URL_SAFE_NO_PAD.encode(&att_obj),
            "supports_prf": true,
            "vault_wrap": vault,
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    // Login with Passkey returns vault_wrap ciphertext
    let login_start: Value = http
        .post(format!("{base}/v2/auth/passkey/login/start"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let login_ch_id = login_start["challenge_id"].as_str().unwrap();
    let login_ch = login_start["challenge_b64url"].as_str().unwrap();
    let login_cdj = serde_json::to_vec(&json!({
        "type": "webauthn.get",
        "challenge": login_ch,
        "origin": format!("https://{rp_id}"),
    }))
    .unwrap();
    let mut auth_data = Vec::new();
    auth_data.extend_from_slice(&Sha256::digest(rp_id.as_bytes()));
    auth_data.push(0x05); // UP | UV
    auth_data.extend_from_slice(&2u32.to_be_bytes());
    let mut to_sign = auth_data.clone();
    to_sign.extend_from_slice(&Sha256::digest(&login_cdj));
    let sig: p256::ecdsa::Signature = p256_sk.sign(&to_sign);

    let login_resp: Value = http
        .post(format!("{base}/v2/auth/passkey/login/finish"))
        .json(&json!({
            "challenge_id": login_ch_id,
            "credential_id_b64": cred_id_b64,
            "client_data_json_b64": URL_SAFE_NO_PAD.encode(&login_cdj),
            "authenticator_data_b64": URL_SAFE_NO_PAD.encode(&auth_data),
            "signature_b64": URL_SAFE_NO_PAD.encode(sig.to_der().as_bytes()),
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();

    let returned_vault: EncryptedMasterVault =
        serde_json::from_value(login_resp["vault_wrap"].clone()).unwrap();
    let decrypted = returned_vault
        .open(&owner_a.public_key_bytes(), cred_id, &[0x77u8; 32])
        .unwrap();
    assert_eq!(decrypted, owner_a.seed_bytes());

    // Owner B is isolated from Owner A (both REST directory and WS ConnectHello routing)
    let (tok_a, _) = recovery_login(&http, &base, &owner_a, false).await;
    let mac_a_sk = SigningKey::generate(&mut rand::rngs::OsRng);
    let mac_a_host = HostIdentity::generate();
    let mac_a_cert = DeviceCertificate::sign(
        &owner_a,
        DeviceCertParams {
            cert_version: 1,
            device_id: "dev_owner_a_mac".into(),
            device_pubkey: DeviceSubkeyVerifyingKey::Ed25519(mac_a_sk.verifying_key().to_bytes()),
            host_pubkey_b64: Some(STANDARD.encode(mac_a_host.public_key_bytes())),
            platform: DevicePlatform::MacOs,
            capabilities: DeviceCapabilities {
                can_be_controlled: true,
                can_control: true,
            },
            issued_at_unix: 1_733_280_000,
        },
    );
    http.post(format!("{base}/v2/devices/enroll"))
        .bearer_auth(&tok_a)
        .json(&json!({ "display_name": "Owner A Mac", "device_cert": mac_a_cert }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let mac_a_host_sk = SigningKey::from_bytes(&mac_a_host.seed_bytes());
    let mac_a_host_tok = device_login(&http, &base, "dev_owner_a_mac", "host", &mac_a_host_sk)
        .await
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["session_token"]
        .as_str()
        .unwrap()
        .to_string();
    let ws_url = format!("ws://{addr}/ws");
    let (mut host_a_ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    host_a_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::AuthSession {
                session_token: mac_a_host_tok,
                device_id: "dev_owner_a_mac".into(),
                actor: DeviceActor::Host,
                last_revocation_seq: 0,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let _ = host_a_ws.next().await.unwrap().unwrap();

    let (tok_b, _) = recovery_login(&http, &base, &owner_b, true).await;
    let devs_b: Value = http
        .get(format!("{base}/v2/devices"))
        .bearer_auth(&tok_b)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(devs_b["devices"].as_array().unwrap().len(), 0);

    let phone_b_sk = SigningKey::generate(&mut rand::rngs::OsRng);
    let phone_b_cert = DeviceCertificate::sign(
        &owner_b,
        DeviceCertParams {
            cert_version: 1,
            device_id: "dev_owner_b_phone".into(),
            device_pubkey: DeviceSubkeyVerifyingKey::Ed25519(phone_b_sk.verifying_key().to_bytes()),
            host_pubkey_b64: None,
            platform: DevicePlatform::Ios,
            capabilities: DeviceCapabilities {
                can_be_controlled: false,
                can_control: true,
            },
            issued_at_unix: 1_733_280_002,
        },
    );
    http.post(format!("{base}/v2/devices/enroll"))
        .bearer_auth(&tok_b)
        .json(&json!({ "display_name": "Owner B Phone", "device_cert": phone_b_cert }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let phone_b_tok = device_login(&http, &base, "dev_owner_b_phone", "controller", &phone_b_sk)
        .await
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["session_token"]
        .as_str()
        .unwrap()
        .to_string();
    let (mut ctrl_b_ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    ctrl_b_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::AuthSession {
                session_token: phone_b_tok,
                device_id: "dev_owner_b_phone".into(),
                actor: DeviceActor::Controller,
                last_revocation_seq: 0,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let _ = ctrl_b_ws.next().await.unwrap().unwrap();
    ctrl_b_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::ConnectHello {
                host_id: "dev_owner_a_mac".into(),
                device_id: "dev_owner_b_phone".into(),
                device_cert_json: Some(serde_json::to_string(&phone_b_cert).unwrap()),
                known_revocation_seq: Some(0),
                resume: false,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let cross_txt = tokio::time::timeout(Duration::from_secs(2), ctrl_b_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    let cross_msg: SignalMessage = serde_json::from_str(&cross_txt).unwrap();
    assert!(
        matches!(cross_msg, SignalMessage::Error { ref code, .. } if code == "host_offline"),
        "cross-owner ConnectHello must not see Owner A's host: got {cross_msg:?}"
    );
}

#[tokio::test]
async fn host_reconnect_withholds_connect_hello_until_revocation_ack_matches_max_seq() {
    let (addr, _db) = spawn_account_server(WebAuthnConfig::default(), false).await;
    let base = format!("http://{addr}");
    let ws_url = format!("ws://{addr}/ws");
    let http = reqwest::Client::new();

    let owner = MasterIdentity::generate();
    let (owner_tok, _) = recovery_login(&http, &base, &owner, true).await;

    let mac_ctrl_sk = SigningKey::generate(&mut rand::rngs::OsRng);
    let mac_host = HostIdentity::generate();
    let mac_cert = DeviceCertificate::sign(
        &owner,
        DeviceCertParams {
            cert_version: 1,
            device_id: "dev_mac_sleep".into(),
            device_pubkey: DeviceSubkeyVerifyingKey::Ed25519(
                mac_ctrl_sk.verifying_key().to_bytes(),
            ),
            host_pubkey_b64: Some(STANDARD.encode(mac_host.public_key_bytes())),
            platform: DevicePlatform::MacOs,
            capabilities: DeviceCapabilities {
                can_be_controlled: true,
                can_control: true,
            },
            issued_at_unix: 1_733_280_000,
        },
    );
    let phone_sk = SigningKey::generate(&mut rand::rngs::OsRng);
    let phone_cert = DeviceCertificate::sign(
        &owner,
        DeviceCertParams {
            cert_version: 1,
            device_id: "dev_phone_ok".into(),
            device_pubkey: DeviceSubkeyVerifyingKey::Ed25519(phone_sk.verifying_key().to_bytes()),
            host_pubkey_b64: None,
            platform: DevicePlatform::Ios,
            capabilities: DeviceCapabilities {
                can_be_controlled: false,
                can_control: true,
            },
            issued_at_unix: 1_733_280_001,
        },
    );
    for (n, c) in [("Sleepy Mac", &mac_cert), ("iPhone", &phone_cert)] {
        http.post(format!("{base}/v2/devices/enroll"))
            .bearer_auth(&owner_tok)
            .json(&json!({ "display_name": n, "device_cert": c }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }

    // Revoke another device while Mac is offline -> max_revocation_seq = 1
    let rev = RevocationEvent::sign(&owner, 1, "dev_stolen".into(), 1_733_280_010);
    http.post(format!("{base}/v2/devices/dev_stolen/revoke/finish"))
        .bearer_auth(&owner_tok)
        .json(&json!({ "event": rev }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    // Host connects with last_revocation_seq = 0 (NOT acked yet)
    let host_sk = SigningKey::from_bytes(&mac_host.seed_bytes());
    let host_tok = device_login(&http, &base, "dev_mac_sleep", "host", &host_sk)
        .await
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["session_token"]
        .as_str()
        .unwrap()
        .to_string();
    let (mut host_ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    host_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::AuthSession {
                session_token: host_tok,
                device_id: "dev_mac_sleep".into(),
                actor: DeviceActor::Host,
                last_revocation_seq: 0,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let _snap = host_ws.next().await.unwrap().unwrap();

    // Controller connects and tries ConnectHello BEFORE host sends RevocationAck
    let phone_tok = device_login(&http, &base, "dev_phone_ok", "controller", &phone_sk)
        .await
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["session_token"]
        .as_str()
        .unwrap()
        .to_string();
    let (mut ctrl_ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::AuthSession {
                session_token: phone_tok,
                device_id: "dev_phone_ok".into(),
                actor: DeviceActor::Controller,
                last_revocation_seq: 1,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let _ctrl_snap = ctrl_ws.next().await.unwrap().unwrap();

    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::ConnectHello {
                host_id: "dev_mac_sleep".into(),
                device_id: "dev_phone_ok".into(),
                device_cert_json: Some(serde_json::to_string(&phone_cert).unwrap()),
                known_revocation_seq: Some(1),
                resume: false,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();

    let ctrl_reply_txt = tokio::time::timeout(Duration::from_secs(2), ctrl_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    let ctrl_reply: SignalMessage = serde_json::from_str(&ctrl_reply_txt).unwrap();
    assert!(
        matches!(ctrl_reply, SignalMessage::Error { ref code, .. } if code == "host_syncing"),
        "expected host_syncing before RevocationAck, got {ctrl_reply:?}"
    );

    // Once host sends RevocationAck(1), ConnectHello is forwarded
    host_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::RevocationAck { applied_seq: 1 })
                .unwrap()
                .into(),
        ))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    ctrl_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::ConnectHello {
                host_id: "dev_mac_sleep".into(),
                device_id: "dev_phone_ok".into(),
                device_cert_json: Some(serde_json::to_string(&phone_cert).unwrap()),
                known_revocation_seq: Some(1),
                resume: false,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();

    // Drain any presence notification until ConnectHello reaches host
    let mut got_hello = false;
    for _ in 0..4 {
        let msg_txt = tokio::time::timeout(Duration::from_secs(2), host_ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap();
        let parsed: SignalMessage = serde_json::from_str(&msg_txt).unwrap();
        if matches!(parsed, SignalMessage::ConnectHello { .. }) {
            got_hello = true;
            break;
        }
    }
    assert!(
        got_hello,
        "host must receive ConnectHello after RevocationAck"
    );
}

#[tokio::test]
async fn concurrent_revoke_returns_409_delta_and_revoked_device_ws_is_kicked_with_device_revoked() {
    let (addr, _db) = spawn_account_server(WebAuthnConfig::default(), false).await;
    let base = format!("http://{addr}");
    let ws_url = format!("ws://{addr}/ws");
    let http = reqwest::Client::new();

    let owner = MasterIdentity::generate();
    let (owner_tok, _) = recovery_login(&http, &base, &owner, true).await;
    let lost_sk = SigningKey::generate(&mut rand::rngs::OsRng);
    let lost_cert = DeviceCertificate::sign(
        &owner,
        DeviceCertParams {
            cert_version: 1,
            device_id: "dev_lost_phone".into(),
            device_pubkey: DeviceSubkeyVerifyingKey::Ed25519(lost_sk.verifying_key().to_bytes()),
            host_pubkey_b64: None,
            platform: DevicePlatform::Android,
            capabilities: DeviceCapabilities {
                can_be_controlled: false,
                can_control: true,
            },
            issued_at_unix: 1_733_280_000,
        },
    );
    http.post(format!("{base}/v2/devices/enroll"))
        .bearer_auth(&owner_tok)
        .json(&json!({ "display_name": "Lost Phone", "device_cert": lost_cert }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let lost_tok = device_login(&http, &base, "dev_lost_phone", "controller", &lost_sk)
        .await
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["session_token"]
        .as_str()
        .unwrap()
        .to_string();
    let (mut lost_ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    lost_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::AuthSession {
                session_token: lost_tok,
                device_id: "dev_lost_phone".into(),
                actor: DeviceActor::Controller,
                last_revocation_seq: 0,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let _ = lost_ws.next().await.unwrap().unwrap();

    let ev1 = RevocationEvent::sign(&owner, 1, "dev_lost_phone".into(), 1_733_280_010);
    let ev1_conflict = RevocationEvent::sign(&owner, 1, "dev_other".into(), 1_733_280_011);
    http.post(format!("{base}/v2/devices/dev_lost_phone/revoke/finish"))
        .bearer_auth(&owner_tok)
        .json(&json!({ "event": ev1 }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    // Concurrent seq=1 returns 409 with next_seq=2 and missing_events
    let conflict_resp = http
        .post(format!("{base}/v2/devices/dev_other/revoke/finish"))
        .bearer_auth(&owner_tok)
        .json(&json!({ "event": ev1_conflict }))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict_resp.status(), reqwest::StatusCode::CONFLICT);
    let conflict_body: Value = conflict_resp.json().await.unwrap();
    assert_eq!(conflict_body["next_seq"], 2);
    assert_eq!(conflict_body["missing_events"].as_array().unwrap().len(), 1);

    // Lost phone receives signed RevocationSync BEFORE device_revoked close frame
    let first_txt = tokio::time::timeout(Duration::from_secs(2), lost_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    let first_msg: SignalMessage = serde_json::from_str(&first_txt).unwrap();
    match first_msg {
        SignalMessage::RevocationSync { events } => {
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].revoked_device_id, "dev_lost_phone");
            assert!(events[0].verify(&owner.public_key_bytes()).is_ok());
        }
        other => panic!("expected signed RevocationSync before close frame, got {other:?}"),
    }

    let kick_txt = tokio::time::timeout(Duration::from_secs(2), lost_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    let kick_msg: SignalMessage = serde_json::from_str(&kick_txt).unwrap();
    assert!(matches!(kick_msg, SignalMessage::Error { ref code, .. } if code == "device_revoked"));

    let reauth = device_login(&http, &base, "dev_lost_phone", "controller", &lost_sk).await;
    assert_eq!(reauth.status(), reqwest::StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn legacy_hosts_endpoint_is_disabled_by_default_and_isolated_when_enabled() {
    let (addr, _db) = spawn_account_server(WebAuthnConfig::default(), false).await;
    let http = reqwest::Client::new();
    let resp = http
        .get(format!("http://{addr}/v1/hosts"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);

    // Unauthenticated legacy RegisterHost over /ws is rejected when allow_legacy_mode == false
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .unwrap();
    ws.send(Message::Text(
        serde_json::to_string(&SignalMessage::RegisterHost {
            host_id: "mac-legacy".into(),
            host_name: "Legacy Mac".into(),
            host_pubkey_b64: "AAAA".into(),
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let reply_txt = tokio::time::timeout(Duration::from_secs(2), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    let reply: SignalMessage = serde_json::from_str(&reply_txt).unwrap();
    assert!(matches!(reply, SignalMessage::Error { ref code, .. } if code == "auth_required"));
}

#[tokio::test]
async fn well_known_aasa_assetlinks_and_server_info_reflect_env_config() {
    let (addr_disabled, _db_disabled) =
        spawn_account_server(WebAuthnConfig::default(), false).await;
    let http = reqwest::Client::new();
    let info: Value = http
        .get(format!("http://{addr_disabled}/v2/server-info"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(info["passkey_enabled"], false);
    let uncfg = http
        .post(format!(
            "http://{addr_disabled}/v2/auth/passkey/login/start"
        ))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(uncfg.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);

    let cfg = WebAuthnConfig {
        rp_id: Some("openuu.example.com".into()),
        rp_origins: vec!["https://openuu.example.com".into()],
        apple_app_ids: vec!["TEAM1.dev.openuu.app".into()],
        android_package_name: "dev.openuu.app".into(),
        android_cert_sha256: vec!["AA:BB".into()],
    };
    let (addr, _db) = spawn_account_server(cfg, false).await;
    let aasa: Value = http
        .get(format!(
            "http://{addr}/.well-known/apple-app-site-association"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(aasa["webcredentials"]["apps"][0], "TEAM1.dev.openuu.app");
    let assetlinks: Value = http
        .get(format!("http://{addr}/.well-known/assetlinks.json"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(assetlinks[0]["target"]["package_name"], "dev.openuu.app");
    let owner_check = OwnerId::from_owner_pubkey(&[1u8; 32]);
    assert_eq!(owner_check.as_str().len(), 32);
}

#[tokio::test]
async fn passkey_register_start_allows_unauthenticated_new_account_and_enforces_owner_proof_and_120s_ttl()
 {
    let rp_id = "openuu.example.com";
    let cfg = WebAuthnConfig {
        rp_id: Some(rp_id.into()),
        rp_origins: vec![format!("https://{rp_id}")],
        apple_app_ids: vec!["TEAM1.dev.openuu.app".into()],
        android_package_name: "dev.openuu.app".into(),
        android_cert_sha256: vec!["11:22".into()],
    };
    let (addr, _db) = spawn_account_server(cfg, false).await;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    // C1 + M2: unauthenticated {} must succeed and issue a <=120s challenge
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let start_resp = http
        .post(format!("{base}/v2/auth/passkey/register/start"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(start_resp.status(), reqwest::StatusCode::OK);
    let start: Value = start_resp.json().await.unwrap();
    let ch_id = start["challenge_id"].as_str().unwrap();
    let ch_b64url = start["challenge_b64url"].as_str().unwrap();
    assert!(!start["user_id_b64url"].as_str().unwrap().is_empty());
    let expires_at = start["expires_at"].as_i64().unwrap();
    assert!(
        expires_at - now <= 125,
        "challenge TTL must be 120s, got {}s",
        expires_at - now
    );

    // I2: finish WITHOUT owner_sig_b64 or master Bearer must be rejected (blocks squatting!)
    let victim = MasterIdentity::generate();
    let attacker = MasterIdentity::generate();
    let p256_sk = P256SigningKey::random(&mut rand::rngs::OsRng);
    let cose = build_es256_cose_key(&p256_sk);
    let cred_id = b"cred-squat-attempt";
    let cred_id_b64 = URL_SAFE_NO_PAD.encode(cred_id);
    let cdj = serde_json::to_vec(&json!({
        "type": "webauthn.create",
        "challenge": ch_b64url,
        "origin": format!("https://{rp_id}"),
    }))
    .unwrap();
    let att_obj = build_attestation(rp_id, cred_id, &cose);

    let squat_resp = http
        .post(format!("{base}/v2/auth/passkey/register/finish"))
        .json(&json!({
            "challenge_id": ch_id,
            "owner_pubkey_b64": STANDARD.encode(victim.public_key_bytes()),
            "client_data_json_b64": URL_SAFE_NO_PAD.encode(&cdj),
            "attestation_object_b64": URL_SAFE_NO_PAD.encode(&att_obj),
            "supports_prf": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(squat_resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    // I2: finish with forged signature from attacker's key must also be rejected
    let start2: Value = http
        .post(format!("{base}/v2/auth/passkey/register/start"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let ch2_id = start2["challenge_id"].as_str().unwrap();
    let ch2 = start2["challenge_b64url"].as_str().unwrap();
    let cdj2 = serde_json::to_vec(&json!({
        "type": "webauthn.create",
        "challenge": ch2,
        "origin": format!("https://{rp_id}"),
    }))
    .unwrap();
    let forged_sig = sign_passkey_bind(&attacker, ch2_id, &cred_id_b64);
    let forged_resp = http
        .post(format!("{base}/v2/auth/passkey/register/finish"))
        .json(&json!({
            "challenge_id": ch2_id,
            "owner_pubkey_b64": STANDARD.encode(victim.public_key_bytes()),
            "owner_sig_b64": STANDARD.encode(&forged_sig),
            "client_data_json_b64": URL_SAFE_NO_PAD.encode(&cdj2),
            "attestation_object_b64": URL_SAFE_NO_PAD.encode(&att_obj),
            "supports_prf": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(forged_resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Legitimate owner proof succeeds
    let start3: Value = http
        .post(format!("{base}/v2/auth/passkey/register/start"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let ch3_id = start3["challenge_id"].as_str().unwrap();
    let ch3 = start3["challenge_b64url"].as_str().unwrap();
    let cdj3 = serde_json::to_vec(&json!({
        "type": "webauthn.create",
        "challenge": ch3,
        "origin": format!("https://{rp_id}"),
    }))
    .unwrap();
    let valid_sig = sign_passkey_bind(&victim, ch3_id, &cred_id_b64);
    let ok_resp = http
        .post(format!("{base}/v2/auth/passkey/register/finish"))
        .json(&json!({
            "challenge_id": ch3_id,
            "owner_pubkey_b64": STANDARD.encode(victim.public_key_bytes()),
            "owner_sig_b64": STANDARD.encode(&valid_sig),
            "client_data_json_b64": URL_SAFE_NO_PAD.encode(&cdj3),
            "attestation_object_b64": URL_SAFE_NO_PAD.encode(&att_obj),
            "supports_prf": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn passkey_list_and_delete_reject_ordinary_device_and_host_tokens_and_require_owner_auth() {
    let rp_id = "openuu.example.com";
    let cfg = WebAuthnConfig {
        rp_id: Some(rp_id.into()),
        rp_origins: vec![format!("https://{rp_id}")],
        apple_app_ids: vec![],
        android_package_name: "dev.openuu.app".into(),
        android_cert_sha256: vec![],
    };
    let (addr, _db) = spawn_account_server(cfg, false).await;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    let owner = MasterIdentity::generate();
    let (owner_tok, _) = recovery_login(&http, &base, &owner, true).await;

    // Register a passkey under owner
    let p256_sk = P256SigningKey::random(&mut rand::rngs::OsRng);
    let cose = build_es256_cose_key(&p256_sk);
    let cred_id = b"cred-i3-guard";
    let cred_id_b64 = URL_SAFE_NO_PAD.encode(cred_id);
    let start: Value = http
        .post(format!("{base}/v2/auth/passkey/register/start"))
        .bearer_auth(&owner_tok)
        .json(&json!({ "label": "MacBook" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let ch_id = start["challenge_id"].as_str().unwrap();
    let ch = start["challenge_b64url"].as_str().unwrap();
    let cdj = serde_json::to_vec(&json!({
        "type": "webauthn.create",
        "challenge": ch,
        "origin": format!("https://{rp_id}"),
    }))
    .unwrap();
    let att_obj = build_attestation(rp_id, cred_id, &cose);
    http.post(format!("{base}/v2/auth/passkey/register/finish"))
        .bearer_auth(&owner_tok)
        .json(&json!({
            "challenge_id": ch_id,
            "owner_pubkey_b64": STANDARD.encode(owner.public_key_bytes()),
            "client_data_json_b64": URL_SAFE_NO_PAD.encode(&cdj),
            "attestation_object_b64": URL_SAFE_NO_PAD.encode(&att_obj),
            "supports_prf": false,
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    // Enroll a Mac (both host and controller actors)
    let ctrl_sk = SigningKey::generate(&mut rand::rngs::OsRng);
    let host_id_key = HostIdentity::generate();
    let mac_cert = DeviceCertificate::sign(
        &owner,
        DeviceCertParams {
            cert_version: 1,
            device_id: "dev_mac_i3".into(),
            device_pubkey: DeviceSubkeyVerifyingKey::Ed25519(ctrl_sk.verifying_key().to_bytes()),
            host_pubkey_b64: Some(STANDARD.encode(host_id_key.public_key_bytes())),
            platform: DevicePlatform::MacOs,
            capabilities: DeviceCapabilities {
                can_be_controlled: true,
                can_control: true,
            },
            issued_at_unix: 1_733_280_000,
        },
    );
    http.post(format!("{base}/v2/devices/enroll"))
        .bearer_auth(&owner_tok)
        .json(&json!({ "display_name": "Mac", "device_cert": mac_cert }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let host_sk = SigningKey::from_bytes(&host_id_key.seed_bytes());
    let host_tok = device_login(&http, &base, "dev_mac_i3", "host", &host_sk)
        .await
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["session_token"]
        .as_str()
        .unwrap()
        .to_string();
    let ctrl_tok = device_login(&http, &base, "dev_mac_i3", "controller", &ctrl_sk)
        .await
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["session_token"]
        .as_str()
        .unwrap()
        .to_string();

    // Host actor must NEVER list or delete passkeys
    assert_eq!(
        http.get(format!("{base}/v2/account/passkeys"))
            .bearer_auth(&host_tok)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::FORBIDDEN
    );
    assert_eq!(
        http.delete(format!("{base}/v2/account/passkeys/{cred_id_b64}"))
            .bearer_auth(&host_tok)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::FORBIDDEN
    );

    // Ordinary controller device token without owner signature cannot list or delete passkeys
    assert_eq!(
        http.get(format!("{base}/v2/account/passkeys"))
            .bearer_auth(&ctrl_tok)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        http.delete(format!("{base}/v2/account/passkeys/{cred_id_b64}"))
            .bearer_auth(&ctrl_tok)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );

    // Controller token WITH valid owner signature succeeds for list and delete
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let list_sig = sign_passkey_admin(&owner, "list", "", ts);
    // The clients send the pre-rename header spelling (it is the frozen wire
    // name); the server accepts both, so the delete below uses the renamed
    // spelling to cover the other branch.
    let list_ok = http
        .get(format!("{base}/v2/account/passkeys"))
        .bearer_auth(&ctrl_tok)
        .header("X-rsdesk-Timestamp", ts.to_string())
        .header("X-rsdesk-Owner-Sig", STANDARD.encode(&list_sig))
        .send()
        .await
        .unwrap();
    assert_eq!(list_ok.status(), reqwest::StatusCode::OK);

    let del_sig = sign_passkey_admin(&owner, "delete", &cred_id_b64, ts);
    let del_ok = http
        .delete(format!("{base}/v2/account/passkeys/{cred_id_b64}"))
        .bearer_auth(&ctrl_tok)
        // The renamed spelling is accepted too, for clients built after the
        // rename that were not switched to the frozen one.
        .header("X-openuu-Timestamp", ts.to_string())
        .header("X-openuu-Owner-Sig", STANDARD.encode(&del_sig))
        .send()
        .await
        .unwrap();
    assert_eq!(del_ok.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn ws_auth_session_rejects_master_token_without_device_binding() {
    let (addr, _db) = spawn_account_server(WebAuthnConfig::default(), false).await;
    let base = format!("http://{addr}");
    let ws_url = format!("ws://{addr}/ws");
    let http = reqwest::Client::new();

    let owner = MasterIdentity::generate();
    let (master_tok, _) = recovery_login(&http, &base, &owner, true).await;

    let ctrl_sk = SigningKey::generate(&mut rand::rngs::OsRng);
    let host_key = HostIdentity::generate();
    let mac_cert = DeviceCertificate::sign(
        &owner,
        DeviceCertParams {
            cert_version: 1,
            device_id: "dev_real_mac".into(),
            device_pubkey: DeviceSubkeyVerifyingKey::Ed25519(ctrl_sk.verifying_key().to_bytes()),
            host_pubkey_b64: Some(STANDARD.encode(host_key.public_key_bytes())),
            platform: DevicePlatform::MacOs,
            capabilities: DeviceCapabilities {
                can_be_controlled: true,
                can_control: true,
            },
            issued_at_unix: 1_733_280_000,
        },
    );
    http.post(format!("{base}/v2/devices/enroll"))
        .bearer_auth(&master_tok)
        .json(&json!({ "display_name": "Real Mac", "device_cert": mac_cert }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    // Master token (device_id: None, actor: None) MUST NOT be allowed to claim host identity over WS
    let (mut hijack_ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    hijack_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::AuthSession {
                session_token: master_tok,
                device_id: "dev_real_mac".into(),
                actor: DeviceActor::Host,
                last_revocation_seq: 0,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();

    let reply_txt = tokio::time::timeout(Duration::from_secs(2), hijack_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    let reply: SignalMessage = serde_json::from_str(&reply_txt).unwrap();
    assert!(
        matches!(reply, SignalMessage::Error { ref code, .. } if code == "device_token_required"),
        "expected device_token_required when using master token on /ws, got {reply:?}"
    );
}

#[tokio::test]
async fn device_challenge_caps_size_revocations_route_works_and_enroll_broadcasts_snapshot() {
    let (addr, _db) = spawn_account_server(WebAuthnConfig::default(), false).await;
    let base = format!("http://{addr}");
    let ws_url = format!("ws://{addr}/ws");
    let http = reqwest::Client::new();

    // Finding #2: oversized device_id on unauthenticated device/challenge is rejected (400/413)
    let oversized_id = "x".repeat(256);
    let bad_ch = http
        .post(format!("{base}/v2/auth/device/challenge"))
        .json(&json!({ "device_id": oversized_id, "actor": "controller" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_ch.status(), reqwest::StatusCode::BAD_REQUEST);

    let owner = MasterIdentity::generate();
    let (owner_tok, _) = recovery_login(&http, &base, &owner, true).await;

    // Finding #2: oversized QR enrollment envelope (>16 KiB) is rejected with 413
    let huge_env = http
        .post(format!("{base}/v2/enroll-qr/slot"))
        .bearer_auth(&owner_tok)
        .json(&json!({ "envelope": { "ciphertext_b64": "A".repeat(20_000) } }))
        .send()
        .await
        .unwrap();
    assert_eq!(huge_env.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);

    // Enroll Device A and open its directory WS
    let dev_a_sk = SigningKey::generate(&mut rand::rngs::OsRng);
    let cert_a = DeviceCertificate::sign(
        &owner,
        DeviceCertParams {
            cert_version: 1,
            device_id: "dev_peer_a".into(),
            device_pubkey: DeviceSubkeyVerifyingKey::Ed25519(dev_a_sk.verifying_key().to_bytes()),
            host_pubkey_b64: None,
            platform: DevicePlatform::MacOs,
            capabilities: DeviceCapabilities {
                can_be_controlled: false,
                can_control: true,
            },
            issued_at_unix: 1_733_280_000,
        },
    );
    http.post(format!("{base}/v2/devices/enroll"))
        .bearer_auth(&owner_tok)
        .json(&json!({ "display_name": "Mac A", "device_cert": cert_a }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let tok_a_resp: Value = device_login(&http, &base, "dev_peer_a", "controller", &dev_a_sk)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let tok_a = tok_a_resp["session_token"].as_str().unwrap().to_string();

    let (mut ws_a, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    ws_a.send(Message::Text(
        serde_json::to_string(&SignalMessage::AuthSession {
            session_token: tok_a.clone(),
            device_id: "dev_peer_a".into(),
            actor: DeviceActor::Controller,
            last_revocation_seq: 0,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    // Consume initial snapshot (only dev_peer_a)
    let first_txt = tokio::time::timeout(Duration::from_secs(2), ws_a.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    let first_msg: SignalMessage = serde_json::from_str(&first_txt).unwrap();
    assert!(matches!(
        first_msg,
        SignalMessage::DeviceDirectorySnapshot { ref devices, .. } if devices.len() == 1
    ));

    // Finding #14: enrolling Device B broadcasts updated DeviceDirectorySnapshot to online Device A
    let dev_b_sk = SigningKey::generate(&mut rand::rngs::OsRng);
    let cert_b = DeviceCertificate::sign(
        &owner,
        DeviceCertParams {
            cert_version: 1,
            device_id: "dev_peer_b".into(),
            device_pubkey: DeviceSubkeyVerifyingKey::Ed25519(dev_b_sk.verifying_key().to_bytes()),
            host_pubkey_b64: None,
            platform: DevicePlatform::Ios,
            capabilities: DeviceCapabilities {
                can_be_controlled: false,
                can_control: true,
            },
            issued_at_unix: 1_733_280_010,
        },
    );
    http.post(format!("{base}/v2/devices/enroll"))
        .bearer_auth(&owner_tok)
        .json(&json!({ "display_name": "Phone B", "device_cert": cert_b }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let push_txt = tokio::time::timeout(Duration::from_secs(2), ws_a.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    let push_msg: SignalMessage = serde_json::from_str(&push_txt).unwrap();
    match push_msg {
        SignalMessage::DeviceDirectorySnapshot { devices, .. } => {
            assert!(
                devices.iter().any(|d| d.device_id == "dev_peer_b"),
                "newly enrolled dev_peer_b must be pushed to already-connected peer A"
            );
        }
        other => panic!("expected DeviceDirectorySnapshot broadcast on enroll, got {other:?}"),
    }

    // Finding #5: GET /v2/revocations?since_seq=0 returns signed revocation events
    let rev_ev = RevocationEvent::sign(&owner, 1, "dev_peer_b".into(), 1_733_280_020);
    http.post(format!("{base}/v2/devices/dev_peer_b/revoke/finish"))
        .bearer_auth(&owner_tok)
        .json(&json!({ "event": rev_ev }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let revs_resp: Value = http
        .get(format!("{base}/v2/revocations?since_seq=0"))
        .bearer_auth(&tok_a)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(revs_resp["max_revocation_seq"].as_u64(), Some(1));
    assert_eq!(
        revs_resp["revocations"][0]["revoked_device_id"].as_str(),
        Some("dev_peer_b")
    );
}

#[tokio::test]
async fn dual_controller_sockets_sharing_default_qr_isolation_session_bounds_and_auth_close() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let test_db = TestDatabase::new().await;
    let cfg = SignalConfig {
        bind_addr: addr,
        stun_urls: vec!["stun:stun.openuu.test:3478".into()],
        turn_urls: vec![],
        turn_shared_secret: None,
        turn_ttl_secs: 3600,
        database_url: test_db.database_url().to_string(),
        webauthn: WebAuthnConfig::default(),
        allow_legacy_mode: false,
        trust_proxy_headers: false,
    };
    let state = AppState::new(cfg).await.unwrap();
    let router = build_router(state.clone());
    let server_task = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let base = format!("http://{addr}");
    let ws_url = format!("ws://{addr}/ws");
    let http = reqwest::Client::new();

    // Finding #6: repeated recovery_verify for the same owner keeps sessions bounded (<= 4)
    let owner = MasterIdentity::generate();
    let mut owner_tok = String::new();
    for _ in 0..8 {
        let (t, _) = recovery_login(&http, &base, &owner, true).await;
        owner_tok = t;
    }
    assert!(
        state.sessions.read().await.len() <= 4,
        "owner bootstrap sessions must be capped, got {}",
        state.sessions.read().await.len()
    );

    // Finding #4: caller-supplied slot_id is rejected; per-owner cap blocks owner A without blocking owner B
    let bad_slot = http
        .post(format!("{base}/v2/enroll-qr/slot"))
        .bearer_auth(&owner_tok)
        .json(&json!({ "slot_id": "attacker-chosen", "envelope": { "v": 1 } }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_slot.status(), reqwest::StatusCode::BAD_REQUEST);

    for _ in 0..8 {
        let ok_slot = http
            .post(format!("{base}/v2/enroll-qr/slot"))
            .bearer_auth(&owner_tok)
            .json(&json!({ "envelope": { "v": 1 } }))
            .send()
            .await
            .unwrap();
        assert_eq!(ok_slot.status(), reqwest::StatusCode::OK);
    }
    let ninth_slot = http
        .post(format!("{base}/v2/enroll-qr/slot"))
        .bearer_auth(&owner_tok)
        .json(&json!({ "envelope": { "v": 1 } }))
        .send()
        .await
        .unwrap();
    assert_eq!(ninth_slot.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);

    let owner_b = MasterIdentity::generate();
    let (owner_b_tok, _) = recovery_login(&http, &base, &owner_b, true).await;
    let owner_b_slot = http
        .post(format!("{base}/v2/enroll-qr/slot"))
        .bearer_auth(&owner_b_tok)
        .json(&json!({ "envelope": { "v": 1 } }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        owner_b_slot.status(),
        reqwest::StatusCode::OK,
        "owner A hitting QR slot cap must not block owner B"
    );

    // Finding #12: enrolling a non-controllable Mac defaults sharing_enabled to false
    let ctrl_sk = SigningKey::generate(&mut rand::rngs::OsRng);
    let ctrl_cert = DeviceCertificate::sign(
        &owner,
        DeviceCertParams {
            cert_version: 1,
            device_id: "dev_ctrl_dual".into(),
            device_pubkey: DeviceSubkeyVerifyingKey::Ed25519(ctrl_sk.verifying_key().to_bytes()),
            host_pubkey_b64: None,
            platform: DevicePlatform::MacOs,
            capabilities: DeviceCapabilities {
                can_be_controlled: false,
                can_control: true,
            },
            issued_at_unix: 1_733_280_100,
        },
    );
    let enroll_ctrl: Value = http
        .post(format!("{base}/v2/devices/enroll"))
        .bearer_auth(&owner_tok)
        .json(&json!({ "display_name": "Viewer Mac", "device_cert": ctrl_cert }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        enroll_ctrl["sharing_enabled"].as_bool(),
        Some(false),
        "non-controllable device must default to sharing_enabled=false"
    );

    // Enroll controllable host Mac (can_be_controlled=true -> sharing_enabled=true)
    let host_sk = SigningKey::generate(&mut rand::rngs::OsRng);
    let host_id_key = HostIdentity::generate();
    let host_cert = DeviceCertificate::sign(
        &owner,
        DeviceCertParams {
            cert_version: 1,
            device_id: "dev_host_dual".into(),
            device_pubkey: DeviceSubkeyVerifyingKey::Ed25519(host_sk.verifying_key().to_bytes()),
            host_pubkey_b64: Some(STANDARD.encode(host_id_key.public_key_bytes())),
            platform: DevicePlatform::MacOs,
            capabilities: DeviceCapabilities {
                can_be_controlled: true,
                can_control: true,
            },
            issued_at_unix: 1_733_280_110,
        },
    );
    let enroll_host: Value = http
        .post(format!("{base}/v2/devices/enroll"))
        .bearer_auth(&owner_tok)
        .json(&json!({ "display_name": "Host Mac", "device_cert": host_cert }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(enroll_host["sharing_enabled"].as_bool(), Some(true));

    // Finding #5: flooding recovery/challenge for one pubkey stays capped and never blocks device/challenge
    let flood_owner = MasterIdentity::generate();
    let flood_pk = STANDARD.encode(flood_owner.public_key_bytes());
    for _ in 0..20 {
        let r = http
            .post(format!("{base}/v2/auth/recovery/challenge"))
            .json(&json!({ "owner_pubkey_b64": flood_pk }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), reqwest::StatusCode::OK);
    }
    assert!(
        state.auth_challenges.read().await.len() <= 8,
        "per-scope challenge cap must evict oldest within same pubkey scope"
    );

    let host_tok_resp: Value = device_login(
        &http,
        &base,
        "dev_host_dual",
        "host",
        &SigningKey::from_bytes(&host_id_key.seed_bytes()),
    )
    .await
    .error_for_status()
    .unwrap()
    .json()
    .await
    .unwrap();
    let host_tok = host_tok_resp["session_token"].as_str().unwrap().to_string();

    let ctrl_tok_resp: Value = device_login(&http, &base, "dev_ctrl_dual", "controller", &ctrl_sk)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let ctrl_tok = ctrl_tok_resp["session_token"].as_str().unwrap().to_string();

    // Connect Host WS
    let (mut host_ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    host_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::AuthSession {
                session_token: host_tok,
                device_id: "dev_host_dual".into(),
                actor: DeviceActor::Host,
                last_revocation_seq: 0,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let _ = host_ws.next().await.unwrap().unwrap(); // initial snapshot

    // Finding #1: open BOTH a directory Controller WS and a control-session Controller WS for dev_ctrl_dual
    let (mut dir_ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    dir_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::AuthSession {
                session_token: ctrl_tok.clone(),
                device_id: "dev_ctrl_dual".into(),
                actor: DeviceActor::Controller,
                last_revocation_seq: 0,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let _ = dir_ws.next().await.unwrap().unwrap(); // dir snapshot

    let (mut sess_ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    sess_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::AuthSession {
                session_token: ctrl_tok.clone(),
                device_id: "dev_ctrl_dual".into(),
                actor: DeviceActor::Controller,
                last_revocation_seq: 0,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let _ = sess_ws.next().await.unwrap().unwrap(); // sess snapshot

    // Consume presence broadcast on dir_ws from sess_ws connect
    let _ = tokio::time::timeout(Duration::from_millis(200), dir_ws.next()).await;

    // Control session sends ConnectHello -> binds control_target_host = dev_host_dual
    sess_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::ConnectHello {
                host_id: "dev_host_dual".into(),
                device_id: "dev_ctrl_dual".into(),
                device_cert_json: None,
                known_revocation_seq: Some(0),
                resume: false,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();

    // Host receives ConnectHello (skip any prior presence frames)
    let mut got_hello = false;
    for _ in 0..5 {
        let txt = tokio::time::timeout(Duration::from_secs(2), host_ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap();
        if matches!(
            serde_json::from_str::<SignalMessage>(&txt).unwrap(),
            SignalMessage::ConnectHello { .. }
        ) {
            got_hello = true;
            break;
        }
    }
    assert!(got_hello, "host must receive ConnectHello");

    // Host replies ConnectChallenge -> must route to sess_ws (NOT dir_ws) even if a 2nd dir WS exists
    host_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::ConnectChallenge {
                host_id: "dev_host_dual".into(),
                device_id: "dev_ctrl_dual".into(),
                nonce_b64: STANDARD.encode([7u8; 32]),
                host_pubkey_b64: STANDARD.encode(host_id_key.public_key_bytes()),
                host_sig_b64: STANDARD.encode([9u8; 64]),
                resume: false,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let chal_txt = tokio::time::timeout(Duration::from_secs(2), sess_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    assert!(
        matches!(
            serde_json::from_str::<SignalMessage>(&chal_txt).unwrap(),
            SignalMessage::ConnectChallenge { .. }
        ),
        "ConnectChallenge must route to control-session WS, got {chal_txt}"
    );

    // Revoke dev_ctrl_dual -> BOTH dir_ws and sess_ws must receive RevocationSync + device_revoked kick
    let rev_ev = RevocationEvent::sign(&owner, 1, "dev_ctrl_dual".into(), 1_733_280_120);
    http.post(format!("{base}/v2/devices/dev_ctrl_dual/revoke/finish"))
        .bearer_auth(&owner_tok)
        .json(&json!({ "event": rev_ev }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    for (label, ws) in [("dir_ws", &mut dir_ws), ("sess_ws", &mut sess_ws)] {
        let mut saw_revoked = false;
        for _ in 0..4 {
            match tokio::time::timeout(Duration::from_secs(2), ws.next()).await {
                Ok(Some(Ok(Message::Text(t)))) => {
                    if matches!(
                        serde_json::from_str::<SignalMessage>(&t),
                        Ok(SignalMessage::Error { ref code, .. }) if code == "device_revoked"
                    ) {
                        saw_revoked = true;
                        break;
                    }
                }
                _ => break,
            }
        }
        assert!(saw_revoked, "{label} must receive device_revoked kick");
    }

    // Finding #7: enrolling a new device while host_ws has acked_seq=0 (< max_revocation_seq=1)
    // must include the missing signed revocation event in host_ws's DeviceDirectorySnapshot.
    let dev_c_sk = SigningKey::generate(&mut rand::rngs::OsRng);
    let cert_c = DeviceCertificate::sign(
        &owner,
        DeviceCertParams {
            cert_version: 1,
            device_id: "dev_peer_c".into(),
            device_pubkey: DeviceSubkeyVerifyingKey::Ed25519(dev_c_sk.verifying_key().to_bytes()),
            host_pubkey_b64: None,
            platform: DevicePlatform::Ios,
            capabilities: DeviceCapabilities {
                can_be_controlled: false,
                can_control: true,
            },
            issued_at_unix: 1_733_280_130,
        },
    );
    http.post(format!("{base}/v2/devices/enroll"))
        .bearer_auth(&owner_tok)
        .json(&json!({ "display_name": "Phone C", "device_cert": cert_c }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let mut saw_snap_with_rev = false;
    for _ in 0..5 {
        let txt = tokio::time::timeout(Duration::from_secs(2), host_ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap();
        if let Ok(SignalMessage::DeviceDirectorySnapshot {
            revocations,
            max_revocation_seq,
            ..
        }) = serde_json::from_str::<SignalMessage>(&txt)
        {
            assert_eq!(max_revocation_seq, 1);
            assert!(
                revocations
                    .iter()
                    .any(|r| r.revoked_device_id == "dev_ctrl_dual" && r.seq == 1),
                "snapshot broadcast must include unacked revocation event"
            );
            saw_snap_with_rev = true;
            break;
        }
    }
    assert!(saw_snap_with_rev);

    // Finding #11: failed re-AuthSession on an authenticated socket closes the socket and removes it from account_peers
    host_ws
        .send(Message::Text(
            serde_json::to_string(&SignalMessage::AuthSession {
                session_token: "rsd_invalid_token".into(),
                device_id: "dev_host_dual".into(),
                actor: DeviceActor::Host,
                last_revocation_seq: 0,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let mut saw_unauth = false;
    let mut saw_closed = false;
    for _ in 0..4 {
        match tokio::time::timeout(Duration::from_secs(2), host_ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => {
                if matches!(
                    serde_json::from_str::<SignalMessage>(&t),
                    Ok(SignalMessage::Error { ref code, .. }) if code == "unauthorized"
                ) {
                    saw_unauth = true;
                }
            }
            Ok(Some(Ok(Message::Close(_)))) | Ok(None) => {
                saw_closed = true;
                break;
            }
            _ => break,
        }
    }
    assert!(
        saw_unauth && saw_closed,
        "failed re-auth must send unauthorized and close WS"
    );

    // Wait briefly for socket cleanup and verify account_peers is empty
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        state
            .account_peers
            .read()
            .await
            .get(OwnerId::from_owner_pubkey(&owner.public_key_bytes()).as_str())
            .is_none_or(|v| v.is_empty()),
        "failed re-auth must remove the peer from account_peers"
    );

    server_task.abort();
}

#[tokio::test]
async fn passkey_challenge_isolation_proxy_ip_sharing_authz_and_slow_peer_eviction() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let test_db = TestDatabase::new().await;
    let cfg = SignalConfig {
        bind_addr: addr,
        stun_urls: vec!["stun:stun.openuu.test:3478".into()],
        turn_urls: vec![],
        turn_shared_secret: None,
        turn_ttl_secs: 3600,
        database_url: test_db.database_url().to_string(),
        webauthn: WebAuthnConfig {
            rp_id: Some("openuu.example.com".into()),
            rp_origins: vec!["https://openuu.example.com".into()],
            apple_app_ids: vec![],
            android_package_name: "dev.openuu.app".into(),
            android_cert_sha256: vec![
                "00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF".into(),
            ],
        },
        allow_legacy_mode: false,
        trust_proxy_headers: true,
    };
    let state = AppState::new(cfg).await.unwrap();
    let router = build_router(state.clone());
    let server_task = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    // Finding #5 & #6: victim from XFF IP 198.51.100.10 starts passkey login & anonymous register.
    // Attacker from XFF IP 203.0.113.99 floods 20 login/register starts -> victim's challenges MUST survive.
    let victim_login: Value = http
        .post(format!("{base}/v2/auth/passkey/login/start"))
        .header("x-forwarded-for", "198.51.100.10")
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let victim_login_id = victim_login["challenge_id"].as_str().unwrap().to_string();

    let victim_reg: Value = http
        .post(format!("{base}/v2/auth/passkey/register/start"))
        .header("x-forwarded-for", "198.51.100.10")
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let victim_reg_id = victim_reg["challenge_id"].as_str().unwrap().to_string();

    for i in 0..16 {
        let r = http
            .post(format!("{base}/v2/auth/passkey/login/start"))
            .header("x-forwarded-for", "203.0.113.99")
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), reqwest::StatusCode::OK, "login flood #{i}");
        let r2 = http
            .post(format!("{base}/v2/auth/passkey/register/start"))
            .header("x-forwarded-for", "203.0.113.99")
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status(), reqwest::StatusCode::OK, "reg flood #{i}");
    }
    // 33rd challenge from attacker IP hits per-IP 429, while victim IP still succeeds & retains challenges
    let over_cap = http
        .post(format!("{base}/v2/auth/passkey/login/start"))
        .header("x-forwarded-for", "203.0.113.99")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(over_cap.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);

    {
        let ch = state.auth_challenges.read().await;
        assert!(
            ch.contains_key(&victim_login_id),
            "attacker flood must never evict victim's passkey login challenge"
        );
        assert!(
            ch.contains_key(&victim_reg_id),
            "attacker flood must never evict victim's passkey register challenge"
        );
    }

    // Finding #6: unrelated owners behind the SAME client IP never evict each other's sessions
    let owner_a = MasterIdentity::generate();
    let (tok_a, _) = recovery_login(&http, &base, &owner_a, true).await;
    for _ in 0..70 {
        let other = MasterIdentity::generate();
        let _ = recovery_login(&http, &base, &other, true).await;
    }
    let check_a = http
        .get(format!("{base}/v2/devices"))
        .bearer_auth(&tok_a)
        .send()
        .await
        .unwrap();
    assert_eq!(
        check_a.status(),
        reqwest::StatusCode::OK,
        "other owners logging in from same proxy/NAT IP must not evict owner A's session"
    );

    // Finding #15: PATCH /v2/devices/{id} sharing_enabled is restricted to that device's own session
    let host_sk = SigningKey::generate(&mut rand::rngs::OsRng);
    let host_id_key = HostIdentity::generate();
    let host_cert = DeviceCertificate::sign(
        &owner_a,
        DeviceCertParams {
            cert_version: 1,
            device_id: "dev_host_authz".into(),
            device_pubkey: DeviceSubkeyVerifyingKey::Ed25519(host_sk.verifying_key().to_bytes()),
            host_pubkey_b64: Some(STANDARD.encode(host_id_key.public_key_bytes())),
            platform: DevicePlatform::MacOs,
            capabilities: DeviceCapabilities {
                can_be_controlled: true,
                can_control: true,
            },
            issued_at_unix: 1_733_280_200,
        },
    );
    http.post(format!("{base}/v2/devices/enroll"))
        .bearer_auth(&tok_a)
        .json(&json!({ "display_name": "Authz Mac", "device_cert": host_cert }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let ctrl_sk = SigningKey::generate(&mut rand::rngs::OsRng);
    let ctrl_cert = DeviceCertificate::sign(
        &owner_a,
        DeviceCertParams {
            cert_version: 1,
            device_id: "dev_phone_authz".into(),
            device_pubkey: DeviceSubkeyVerifyingKey::Ed25519(ctrl_sk.verifying_key().to_bytes()),
            host_pubkey_b64: None,
            platform: DevicePlatform::Ios,
            capabilities: DeviceCapabilities {
                can_be_controlled: false,
                can_control: true,
            },
            issued_at_unix: 1_733_280_201,
        },
    );
    http.post(format!("{base}/v2/devices/enroll"))
        .bearer_auth(&tok_a)
        .json(&json!({ "display_name": "Authz Phone", "device_cert": ctrl_cert }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let phone_tok = device_login(&http, &base, "dev_phone_authz", "controller", &ctrl_sk)
        .await
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["session_token"]
        .as_str()
        .unwrap()
        .to_string();
    let host_tok = device_login(
        &http,
        &base,
        "dev_host_authz",
        "host",
        &SigningKey::from_bytes(&host_id_key.seed_bytes()),
    )
    .await
    .error_for_status()
    .unwrap()
    .json::<Value>()
    .await
    .unwrap()["session_token"]
        .as_str()
        .unwrap()
        .to_string();

    // Another device session MUST get 403 when toggling host's sharing_enabled
    let forbidden_other = http
        .patch(format!("{base}/v2/devices/dev_host_authz"))
        .bearer_auth(&phone_tok)
        .json(&json!({ "sharing_enabled": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden_other.status(), reqwest::StatusCode::FORBIDDEN);

    // Bootstrap owner session (device_id = None) MUST also get 403 for sharing_enabled
    let forbidden_bootstrap = http
        .patch(format!("{base}/v2/devices/dev_host_authz"))
        .bearer_auth(&tok_a)
        .json(&json!({ "sharing_enabled": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden_bootstrap.status(), reqwest::StatusCode::FORBIDDEN);

    // Another device session CAN still rename the host
    let ok_rename = http
        .patch(format!("{base}/v2/devices/dev_host_authz"))
        .bearer_auth(&phone_tok)
        .json(&json!({ "display_name": "Renamed Mac" }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_rename.status(), reqwest::StatusCode::OK);

    // Host's OWN session CAN toggle its own sharing_enabled
    let ok_self_toggle = http
        .patch(format!("{base}/v2/devices/dev_host_authz"))
        .bearer_auth(&host_tok)
        .json(&json!({ "sharing_enabled": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_self_toggle.status(), reqwest::StatusCode::OK);

    // Finding #7: when a peer's outbound channel is saturated and never drains,
    // kick_and_broadcast_revocation triggers force_close_tx instead of silently dropping RevocationSync
    let owner_a_id = OwnerId::from_owner_pubkey(&owner_a.public_key_bytes());
    let (sat_tx, _sat_rx_never_polled) = tokio::sync::mpsc::channel(1);
    sat_tx
        .try_send(openuu_server::WsOut::Text("prefill".into()))
        .unwrap();
    let (force_tx, force_rx) = tokio::sync::watch::channel(None);
    state
        .account_peers
        .write()
        .await
        .entry(owner_a_id.as_str().to_string())
        .or_default()
        .push(openuu_server::AccountPeerEntry {
            conn_id: 99_999,
            device_id: "dev_host_authz".into(),
            actor: DeviceActor::Host,
            supports_windows: false,
            revocation_acked_seq: 0,
            required_revocation_seq: 0,
            control_target_host: None,
            tx: sat_tx,
            force_close_tx: force_tx,
        });
    let rev_ev = RevocationEvent::sign(&owner_a, 1, "dev_phone_authz".into(), 1_733_280_250);
    state
        .kick_and_broadcast_revocation(&owner_a_id, &rev_ev)
        .await;
    assert!(
        force_rx.borrow().is_some(),
        "wedged peer whose outbound queue cannot accept RevocationSync must be force-closed to resync"
    );

    server_task.abort();
}
