//! hostd stays running when its account is unbound, with nothing left to stay awake for.
#![cfg(unix)]

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixStream;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use openuu_core::account::{DeviceCapabilities, DeviceCertParams, DeviceCertificate, OwnerId};
use openuu_core::auth::{DeviceSubkeyVerifyingKey, MasterIdentity};
use openuu_core::protocol::DevicePlatform;
use openuu_hostd::runtime::load_or_create_host_identity;
use serde_json::{Value, json};

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_mac_whose_account_is_unbound_is_let_sleep() {
    let dir = std::env::temp_dir().join(format!("openuu-awake-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let requests = dir.join("requests");
    let bridge = dir.join("bridge.sh");
    std::fs::write(
        &bridge,
        format!(
            "#!/bin/sh\nwhile IFS= read -r line; do\n  printf '%s\\n' \"$line\" >> '{}'\n  id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\\([0-9]*\\).*/\\1/p')\n  printf '{{\"id\":%s,\"ok\":true,\"data\":true,\"error\":null}}\\n' \"$id\"\ndone\n",
            requests.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&bridge, std::fs::Permissions::from_mode(0o755)).unwrap();
    let host = load_or_create_host_identity(&dir).unwrap();
    let _daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_openuu-hostd"))
            .env("HOME", &dir)
            .env("OPENUU_DATA_DIR", &dir)
            .env("OPENUU_SERVER_URL", "ws://127.0.0.1:1/ws")
            .env("OPENUU_BRIDGE_BIN", &bridge)
            .env("OPENUU_HELPER_BIN", &bridge)
            .spawn()
            .unwrap(),
    );
    wait_for("the daemon", || dir.join("hostd.sock").exists());
    let ask = |request: Value| {
        let mut socket = UnixStream::connect(dir.join("hostd.sock")).unwrap();
        writeln!(socket, "{request}").unwrap();
        let mut reply = String::new();
        BufReader::new(socket).read_line(&mut reply).unwrap();
        assert_eq!(reply.trim(), r#"{"ok":true}"#, "{request}");
    };
    let last_told = || {
        let requests = std::fs::read_to_string(&requests).unwrap_or_default();
        (requests.lines())
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|line| line["op"] == "keep_awake")
            .filter_map(|line| line["enabled"].as_bool())
            .next_back()
    };

    let owner = MasterIdentity::generate();
    let owner_pubkey = owner.public_key_bytes();
    let cert = DeviceCertificate::sign(
        &owner,
        DeviceCertParams {
            cert_version: 1,
            device_id: "dev_mac_host".into(),
            device_pubkey: DeviceSubkeyVerifyingKey::Ed25519(host.public_key_bytes()),
            host_pubkey_b64: Some(STANDARD.encode(host.public_key_bytes())),
            platform: DevicePlatform::MacOs,
            capabilities: DeviceCapabilities {
                can_be_controlled: true,
                can_control: true,
            },
            issued_at_unix: 1_733_280_000,
        },
    );
    ask(json!({
        "op": "bind_account",
        "owner_id": OwnerId::from_owner_pubkey(&owner_pubkey).as_str(),
        "owner_pubkey_b64": STANDARD.encode(owner_pubkey),
        "device_id": "dev_mac_host",
        "signal_url": "ws://127.0.0.1:1/ws",
        "display_name": "Studio Mac",
        "device_cert_json": serde_json::to_string(&cert).unwrap(),
    }));
    wait_for("the shared Mac to be kept awake", || {
        last_told() == Some(true)
    });

    ask(json!({"op": "unbind_account"}));
    wait_for("the unbound Mac to be let sleep", || {
        last_told() == Some(false)
    });
    std::fs::remove_dir_all(&dir).unwrap();
}
