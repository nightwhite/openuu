//! Private signaling service settings shared by the desktop UI and host daemon.
//! The WebSocket URL never contains the admission key. Only the desktop writes
//! this file. The daemon reads an atomic snapshot on startup or explicit reload.
use crate::file_lock::FileLock;
use crate::ledger::{LedgerStore, TrustedDeviceRecord};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;
use subtle::ConstantTimeEq;
use url::Url;

pub const SERVICE_KEY_HEADER: &str = "x-openuu-service-key";
pub const SERVICE_FILE: &str = "service.json";

pub fn valid_service_key(value: &str) -> bool {
    (24..=128).contains(&value.len())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

pub fn service_key_matches(expected: &str, provided: &str) -> bool {
    valid_service_key(expected)
        && valid_service_key(provided)
        && bool::from(Sha256::digest(expected).ct_eq(&Sha256::digest(provided)))
}

pub fn private_host_id(public_key: &[u8; 32]) -> String {
    format!("mac-{}", URL_SAFE_NO_PAD.encode(public_key))
}

pub fn signal_url(input: &str) -> Result<String, &'static str> {
    let text = input.trim();
    let invalid = "请填写 HTTPS 服务地址，例如 https://服务器IP:9443";
    if text.is_empty()
        || text.contains(['@', '\\', '?', '#'])
        || text.chars().any(char::is_whitespace)
    {
        return Err(invalid);
    }
    let text = if text.contains("://") {
        text.to_owned()
    } else {
        format!("https://{text}")
    };
    let (_, authority) = text.split_once("://").ok_or(invalid)?;
    if authority.starts_with('/')
        || authority.contains('%')
        || authority
            .split_once('/')
            .is_some_and(|(_, path)| !matches!(path, "" | "ws"))
    {
        return Err(invalid);
    }
    let mut url = Url::parse(&text).map_err(|_| invalid)?;
    if !url.has_host()
        || !url.username().is_empty()
        || !matches!(url.path(), "/" | "/ws")
        || url.port() == Some(0)
    {
        return Err(invalid);
    }
    let scheme = match url.scheme() {
        "https" | "wss" => "wss",
        "http" | "ws" if matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost")) => {
            "ws"
        }
        _ => return Err(invalid),
    };
    url.set_scheme(scheme).map_err(|_| invalid)?;
    url.set_path("/ws");
    Ok(url.to_string())
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedHost {
    pub host_id: String,
    pub host_name: String,
    pub host_pubkey_b64: String,
    pub fingerprint: String,
    pub signal_url: String,
    pub device_id: String,
}

// No Debug implementation: this value includes a credential.
#[derive(Clone, Serialize, Deserialize)]
pub struct ServiceSettings {
    pub signal_url: String,
    pub service_key: String,
    pub sharing: bool,
    #[serde(default)]
    pub hosts: Vec<PairedHost>,
}

impl ServiceSettings {
    pub fn new(server: &str, key: &str) -> Result<Self, &'static str> {
        if !valid_service_key(key) || server.contains(key) {
            return Err("服务密钥格式不正确");
        }
        Ok(Self {
            signal_url: signal_url(server)?,
            service_key: key.to_string(),
            sharing: false,
            hosts: vec![],
        })
    }

    pub fn server_url(&self) -> String {
        self.signal_url
            .trim_end_matches("/ws")
            .replacen("ws", "http", 1)
    }

    /// Trust is local to a service. Switching servers or rotating the key
    /// must not make old grants usable on the next relay.
    pub fn trust_prefix(&self) -> String {
        let digest = Sha256::new()
            .chain_update(&self.signal_url)
            .chain_update([0])
            .chain_update(&self.service_key)
            .finalize();
        format!("private:{}:", URL_SAFE_NO_PAD.encode(&digest[..16]))
    }

    pub fn same_service(&self, other: &Self) -> bool {
        self.signal_url == other.signal_url
            && service_key_matches(&self.service_key, &other.service_key)
    }

    pub fn load(dir: &Path) -> io::Result<Option<Self>> {
        let path = dir.join(SERVICE_FILE);
        let meta = match fs::symlink_metadata(&path) {
            Ok(v) => v,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "服务配置无效，请重新设置");
        if !meta.is_file() || meta.len() > 512 * 1024 {
            return Err(invalid());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o077 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "服务配置仅允许当前用户读取",
                ));
            }
        }
        let bytes = fs::read(path)?;
        #[cfg(windows)]
        let bytes = crate::windows_secure_storage::unseal(&bytes).map_err(|_| invalid())?;
        let settings: Self = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        if !valid_service_key(&settings.service_key)
            || signal_url(&settings.signal_url).ok().as_ref() != Some(&settings.signal_url)
            || settings
                .hosts
                .iter()
                .any(|h| h.signal_url != settings.signal_url)
        {
            return Err(invalid());
        }
        Ok(Some(settings))
    }

    /// Serialize read-modify-write across application instances (including a concurrent pairing).
    pub fn update(
        dir: &Path,
        change: impl FnOnce(Option<Self>) -> Result<Self, String>,
    ) -> Result<Self, String> {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let _lock =
            FileLock::acquire_with_timeout(&dir.join("service.lock"), Duration::from_secs(3))
                .map_err(|e| e.to_string())?;
        let settings = change(Self::load(dir).map_err(|e| e.to_string())?)?;
        let bytes = serde_json::to_vec(&settings).map_err(|_| "无法保存服务配置")?;
        #[cfg(windows)]
        let bytes = crate::windows_secure_storage::seal(&bytes).map_err(|_| "无法保护服务配置")?;
        if bytes.len() > 512 * 1024 {
            return Err("已配对设备过多".into());
        }
        let tmp = dir.join(format!(".service-{:016x}.tmp", rand::random::<u64>()));
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp).map_err(|e| e.to_string())?;
        let result = file.write_all(&bytes).and_then(|_| file.sync_all());
        drop(file);
        if let Err(e) = result.and_then(|_| fs::rename(&tmp, dir.join(SERVICE_FILE))) {
            let _ = fs::remove_file(tmp);
            return Err(e.to_string());
        }
        Ok(settings)
    }
}

/// The devices that may control this Mac over its current service, or, without one, over the older
/// pairing. Their IDs come without the scope that keeps the grants of different services apart.
pub fn trusted_devices(
    dir: &Path,
    ledger: &LedgerStore,
) -> Result<Vec<TrustedDeviceRecord>, String> {
    let profile = ServiceSettings::load(dir).map_err(|_| "无法读取服务配置")?;
    let mut devices = ledger.list_trusted_devices().map_err(|e| e.to_string())?;
    match profile {
        Some(profile) => {
            let scope = profile.trust_prefix();
            devices.retain_mut(|device| match device.device_id.strip_prefix(&scope) {
                Some(id) => {
                    device.device_id = id.to_owned();
                    true
                }
                None => false,
            });
        }
        None => devices.retain(|device| !device.device_id.starts_with("private:")),
    }
    Ok(devices)
}

/// Whether the trusted-device network still has anything to do on this
/// computer: the switch for all paired devices is on, a device was allowed on
/// its own, a fixed port leads to one's SSH server, or the SSH switch is on
/// while sharing. Sharing being off does not stop the rest, only in the
/// direction of this computer reaching others; so the background service has to
/// stay running.
/// When the settings cannot be read or cannot be understood it counts as in use,
/// because stopping would be the choice that cannot be undone.
pub fn network_in_use(dir: &Path, ledger: &LedgerStore) -> bool {
    let profile = match ServiceSettings::load(dir) {
        Ok(Some(profile)) => profile,
        Ok(None) => return false,
        Err(_) => return true,
    };
    let scope = profile.trust_prefix();
    let hosts: Vec<_> = profile
        .hosts
        .iter()
        .filter_map(|host| STANDARD.decode(&host.host_pubkey_b64).ok())
        .collect();
    let (Ok(all), Ok(specific), Ok(ssh), Ok(reaches)) = (
        ledger.network_allows_all(&scope),
        ledger.network_allows_specific(&scope),
        ledger.network_allows_ssh(&scope),
        ledger.network_reaches_ssh(&scope, &hosts),
    ) else {
        return true;
    };
    // The SSH switch is a way in, and no way in is open while sharing is off.
    all || specific || (ssh && profile.sharing) || reaches
}

/// Revokes a device by the ID that [`trusted_devices`] gave it.
pub fn revoke_trusted_device(
    dir: &Path,
    ledger: &mut LedgerStore,
    device_id: &str,
) -> Result<bool, String> {
    let device_id = match ServiceSettings::load(dir) {
        Ok(Some(profile)) => format!("{}{device_id}", profile.trust_prefix()),
        Ok(None) if !device_id.starts_with("private:") => device_id.to_owned(),
        _ => return Err("无法确定授权所属的服务".into()),
    };
    ledger.revoke_device(&device_id).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::NetworkAccess;

    #[test]
    fn network_in_use_asks_about_the_switch_and_single_devices() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("openuu-net-in-use-{}-{stamp}", std::process::id()));
        let mut profile = ServiceSettings::new("https://192.0.2.7:9443", &"k".repeat(32)).unwrap();
        profile.sharing = false;
        let keys = vec![b"one".to_vec()];
        profile.hosts.push(PairedHost {
            host_id: "mac-one".into(),
            host_name: "Mac".into(),
            host_pubkey_b64: STANDARD.encode(&keys[0]),
            fingerprint: String::new(),
            signal_url: profile.signal_url.clone(),
            device_id: "this".into(),
        });
        ServiceSettings::update(&dir, |_| Ok(profile.clone())).unwrap();
        let mut ledger = LedgerStore::open_in_memory().unwrap();
        let scope = profile.trust_prefix();
        ledger.sync_network_devices(&scope, &keys).unwrap();
        // Merely being paired is not using the network.
        assert!(!network_in_use(&dir, &ledger));

        ledger.set_network_allows_all(&scope, true).unwrap();
        assert!(network_in_use(&dir, &ledger));
        ledger.set_network_allows_all(&scope, false).unwrap();
        assert!(!network_in_use(&dir, &ledger));

        ledger
            .set_network_access(
                &scope,
                &crate::network::peer_id(&keys[0]),
                NetworkAccess::Allowed,
                None,
            )
            .unwrap();
        assert!(network_in_use(&dir, &ledger));
        ledger
            .set_network_access(
                &scope,
                &crate::network::peer_id(&keys[0]),
                NetworkAccess::Revoked,
                None,
            )
            .unwrap();
        assert!(!network_in_use(&dir, &ledger));

        // Waiting to be reached over SSH takes sharing, as every way in does.
        ledger.set_network_allows_ssh(&scope, true).unwrap();
        assert!(!network_in_use(&dir, &ledger));
        let sharing = |sharing| {
            let mut profile = profile.clone();
            profile.sharing = sharing;
            ServiceSettings::update(&dir, |_| Ok(profile)).unwrap();
        };
        sharing(true);
        assert!(network_in_use(&dir, &ledger));
        sharing(false);
        ledger.set_network_allows_ssh(&scope, false).unwrap();

        // Reaching another one over SSH. A way to a revoked device stays written down, unused.
        let peer = crate::network::peer_id(&keys[0]);
        let forward = |local_port, remote_port| crate::ledger::NetworkForwardRecord {
            local_port,
            peer_id: peer.clone(),
            remote_port,
        };
        ledger
            .add_network_forward(&scope, &forward(42001, 22))
            .unwrap();
        assert!(!network_in_use(&dir, &ledger));
        ledger
            .set_network_access(&scope, &peer, NetworkAccess::Automatic, None)
            .unwrap();
        assert!(network_in_use(&dir, &ledger));
        ledger.remove_network_forward(&scope, 42001).unwrap();
        // Any other port takes a permission for the device, which nothing gives it here.
        ledger
            .add_network_forward(&scope, &forward(42002, 445))
            .unwrap();
        assert!(!network_in_use(&dir, &ledger));
        ledger.remove_network_forward(&scope, 42002).unwrap();
        // Let out to a removed device: in use while it is still paired, as only then is it served.
        ledger
            .set_network_access(&scope, &peer, NetworkAccess::Revoked, None)
            .unwrap();
        ledger.approve_network_ssh_out(&scope, &peer).unwrap();
        ledger
            .add_network_forward(&scope, &forward(42001, 22))
            .unwrap();
        assert!(network_in_use(&dir, &ledger));
        let mut unpaired = profile.clone();
        unpaired.hosts.clear();
        ServiceSettings::update(&dir, |_| Ok(unpaired)).unwrap();
        assert!(!network_in_use(&dir, &ledger));
        // Settings that cannot be read never stop the background service.
        std::fs::write(dir.join(SERVICE_FILE), "damaged").unwrap();
        assert!(network_in_use(&dir, &ledger));
        std::fs::remove_file(dir.join(SERVICE_FILE)).unwrap();
        assert!(!network_in_use(&dir, &ledger));
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn service_endpoints_require_tls_and_never_include_credential_material() {
        for url in [
            "http://example.org:9443",
            "ws://192.0.2.1/ws",
            "https://user@example.org",
            "https://example.org?x",
            "https://example.org/x",
            "https://example.org#x",
            " ",
        ] {
            assert!(signal_url(url).is_err());
        }
        assert_eq!(
            signal_url("192.0.2.1:9443").unwrap(),
            "wss://192.0.2.1:9443/ws"
        );
        assert_eq!(
            signal_url("ws://127.0.0.1:8080/ws").unwrap(),
            "ws://127.0.0.1:8080/ws"
        );
        assert!(!service_key_matches("", ""));
        let test = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        assert!(service_key_matches(&test, &test));
        assert!(!service_key_matches(&test, &format!("{test}_")));
        assert!(!valid_service_key(&format!("{test}\n")));
    }

    #[test]
    fn settings_roundtrip_is_private_and_fail_closed() {
        let dir = std::env::temp_dir().join(format!("openuu-service-{}", rand::random::<u64>()));
        let key = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        let first = ServiceSettings::update(&dir, |prior| {
            assert!(prior.is_none());
            Ok(ServiceSettings::new("https://example.org", &key).unwrap())
        })
        .unwrap();
        assert!(
            ServiceSettings::load(&dir)
                .unwrap()
                .unwrap()
                .same_service(&first)
        );
        assert_eq!(first.server_url(), "https://example.org");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file = dir.join(SERVICE_FILE);
            assert_eq!(
                fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600
            );
            fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(ServiceSettings::load(&dir).is_err());
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
