//! Admission to a private relay is separate from granting control of a Mac.
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::{client, host_ipc};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use openuu_core::auth::PinnedHost;
use openuu_core::ledger::LedgerStore;
use openuu_core::service::{
    self as core_service, PairedHost, SERVICE_KEY_HEADER, ServiceSettings, private_host_id,
};
use serde::Deserialize;
use serde_json::{Value, json};

pub(crate) fn admission_header(
    profile: &ServiceSettings,
) -> Result<reqwest::header::HeaderValue, reqwest::header::InvalidHeaderValue> {
    let mut key = reqwest::header::HeaderValue::from_str(&profile.service_key)?;
    key.set_sensitive(true);
    Ok(key)
}

fn required(dir: &Path) -> Result<ServiceSettings, String> {
    ServiceSettings::load(dir)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "请先连接服务器".to_string())
}

fn ipc(dir: &Path, op: &str) -> Result<Value, String> {
    let raw =
        host_ipc::call_hostd_in_dir(dir, json!({"op":op})).map_err(|_| "本机共享服务尚未启动")?;
    let reply: Value = serde_json::from_str(&raw).map_err(|_| "共享服务响应无效")?;
    if reply.get("error").is_some() || reply["ok"] == false {
        return Err("共享服务不可用，请解锁本机并确认使用同一版本".into());
    }
    Ok(reply)
}

/// The records the background service keeps between its runs. None if it never ran.
fn ledger(dir: &Path) -> Result<Option<LedgerStore>, String> {
    let file = dir.join("openuu.sqlite");
    if !file.exists() {
        return Ok(None);
    }
    LedgerStore::open(&file)
        .map(Some)
        .map_err(|_| "无法读取本机的授权记录".into())
}

/// Lists the devices that may control this computer, also while sharing is off.
pub fn trusted_devices(dir: &Path) -> Result<String, String> {
    if host_ipc::is_hostd_listening_in_dir(dir) {
        return host_ipc::call_hostd_in_dir(dir, json!({"op":"list_trusted_devices"}));
    }
    let devices = match ledger(dir)? {
        Some(ledger) => core_service::trusted_devices(dir, &ledger)?,
        None => vec![],
    };
    serde_json::to_string(&devices).map_err(|e| e.to_string())
}

/// Revokes a device, also while sharing is off. A running service also ends its session.
pub fn revoke_device(dir: &Path, device_id: &str) -> Result<bool, String> {
    if host_ipc::is_hostd_listening_in_dir(dir) {
        let request = json!({"op":"revoke_device","device_id":device_id});
        let raw = host_ipc::call_hostd_in_dir(dir, request)?;
        let reply: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        return Ok(reply["ok"] == true);
    }
    match ledger(dir)? {
        Some(mut ledger) => core_service::revoke_trusted_device(dir, &mut ledger, device_id),
        None => Ok(false),
    }
}

/// Whether the trusted-device network is in use on this computer.
fn network_in_use(dir: &Path) -> bool {
    match ledger(dir) {
        Ok(Some(ledger)) => core_service::network_in_use(dir, &ledger),
        // Missing records mean nothing was ever allowed. Unreadable ones keep
        // the service, as `host_needed` does.
        Ok(None) => false,
        Err(_) => true,
    }
}

/// Whether the background service has anything to do. While sharing is off, only an account of the
/// older kind or a trusted-device network in use can still need it. When in doubt, it stays.
fn host_needed(dir: &Path) -> bool {
    if !matches!(ServiceSettings::load(dir), Ok(Some(profile)) if !profile.sharing) {
        return true;
    }
    if network_in_use(dir) {
        return true;
    }
    match ledger(dir) {
        Ok(Some(ledger)) => !matches!(ledger.get_host_account_binding(), Ok(None)),
        Ok(None) => false,
        Err(_) => true,
    }
}

/// The login item always serves the default directory, so a profile elsewhere must not touch it.
fn uses_login_item(dir: &Path) -> bool {
    cfg!(target_os = "macos")
        && openuu_core::env::env_var_os("OPENUU_DATA_DIR").is_none()
        && dir == openuu_core::migration::default_data_dir()
}

/// Starting, replacing and stopping the service must not overlap.
pub(crate) fn lock_host() -> MutexGuard<'static, ()> {
    static HOST: Mutex<()> = Mutex::new(());
    HOST.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn summary(dir: &Path) -> Result<String, String> {
    #[cfg(target_os = "macos")]
    update_host(dir);
    let Some(profile) = ServiceSettings::load(dir).map_err(|e| e.to_string())? else {
        return Ok(
            json!({"configured":false,"serverUrl":"","sharing":false,"online":false,"hosts":[]})
                .to_string(),
        );
    };
    Ok(public_settings(dir, &profile).to_string())
}

fn public_settings(dir: &Path, profile: &ServiceSettings) -> Value {
    let mut result = json!({"configured":true,"serverUrl":profile.server_url(),"sharing":profile.sharing,"online":false,"hosts":profile.hosts});
    if profile.sharing
        && let Ok(status) = ipc(dir, "service_status")
    {
        result["online"] = json!(status["online"] == true);
        result["screenRecording"] = status["screen_recording"].clone();
        result["accessibility"] = status["accessibility"].clone();
        result["screenLocked"] = status["screen_locked"].clone();
        result["publishing"] = status["publishing"].clone();
        result["controlling"] = status["controlling"].clone();
        if let Some(ssh) = crate::ssh::state(dir) {
            result["ssh"] = ssh;
        }
        if status["online"] == true
            && status["screen_recording"] == true
            && status["accessibility"] == true
            && status["screen_locked"] == false
            && status["code"].is_string()
        {
            result["code"] = status["code"].clone();
            result["expiresAt"] = status["expires_at"].clone();
        }
    }
    result
}

fn http(profile: &ServiceSettings) -> Result<reqwest::Client, String> {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        SERVICE_KEY_HEADER,
        admission_header(profile).map_err(|_| "服务密钥无效")?,
    );
    reqwest::Client::builder()
        .default_headers(headers)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|_| "无法创建安全连接".into())
}

/// The private ICE endpoint checks registration before returning a configuration.
/// This is an availability hint only. Connecting still verifies both device identities.
pub async fn paired_host_status(dir: &Path, host_id: &str) -> Result<String, String> {
    let profile = required(dir)?;
    let Some(host) = profile.hosts.iter().find(|h| h.host_id == host_id) else {
        return Ok("unknown".into());
    };
    let admission = admission_header(&profile).map_err(|_| "服务密钥无效")?;
    let response = crate::ice_cache::client()
        .get(format!("{}/v1/ice-config", profile.server_url()))
        .header(SERVICE_KEY_HEADER, admission)
        .query(&[("host_id", &host.host_id)])
        .timeout(Duration::from_secs(5))
        .send()
        .await;
    let status = match response {
        Ok(r) if r.status() == reqwest::StatusCode::FORBIDDEN => "offline",
        Ok(r) if r.status() == reqwest::StatusCode::OK => {
            if r.json::<crate::ice_cache::IceConfigPayload>().await.is_ok() {
                "online"
            } else {
                "unknown"
            }
        }
        _ => "unknown",
    };
    if status == "online" {
        crate::warm_socket::keep(&profile);
    }
    Ok(status.into())
}

fn connection_error(error: reqwest::Error) -> &'static str {
    use std::error::Error;
    if error.is_timeout() {
        return "service_timeout";
    }
    // tokio-rustls wraps a failed TLS handshake in an InvalidData I/O error.
    // Never return the underlying transport message, which can contain the URL.
    if error.is_connect() {
        let mut source = error.source();
        while let Some(cause) = source {
            if cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::InvalidData)
            {
                return "service_tls";
            }
            source = cause.source();
        }
    }
    "service_unreachable"
}

async fn check(profile: &ServiceSettings) -> Result<(), String> {
    let response = http(profile)?
        .get(format!("{}/v1/service", profile.server_url()))
        .send()
        .await
        .map_err(connection_error)?;
    match response.status().as_u16() {
        401 | 403 => return Err("服务密钥不正确".into()),
        429 => return Err("尝试次数过多，请稍后再试".into()),
        500..=599 => return Err("service_busy".into()),
        200 => (),
        _ => return Err("service_incompatible".into()),
    }
    let data = response.bytes().await.map_err(connection_error)?;
    let data: Value = serde_json::from_slice(&data).map_err(|_| "service_incompatible")?;
    if data["pairing_version"] != 1 {
        return Err("service_incompatible".into());
    }
    Ok(())
}

pub async fn configure(dir: &Path, server: &str, key: &str) -> Result<String, String> {
    let profile = ServiceSettings::new(server, key.trim())?;
    check(&profile).await?;
    const SHARING_ACTIVE: &str = "更换服务器或密钥前，请先关闭本机共享";
    let saved = ServiceSettings::update(dir, |old| {
        if let Some(old) = old {
            if old.same_service(&profile) {
                return Ok(old);
            }
            if old.sharing {
                return Err(SHARING_ACTIVE.into());
            }
        }
        Ok(profile)
    })
    .map_err(|e| {
        if e == SHARING_ACTIVE {
            SHARING_ACTIVE
        } else {
            "service_storage"
        }
    })?;
    // Controller setup is already durable. A failed handoff to a local daemon
    // must not block outbound connections or be mistaken for a bad server key.
    let reload_failed = !saved.sharing
        && host_ipc::is_hostd_listening_in_dir(dir)
        && !ipc(dir, "reload_service").is_ok_and(|reply| reply["ok"] == true);
    let current = required(dir).map_err(|_| "service_storage")?;
    if !current.same_service(&saved) {
        return Err("请重新确认服务器".into());
    }
    let mut result = public_settings(dir, &current);
    result["hostReloadFailed"] = json!(reload_failed);
    Ok(result.to_string())
}

#[derive(Deserialize)]
struct Target {
    host_id: String,
    host_name: String,
    host_pubkey_b64: String,
}

pub async fn pair_by_code(dir: &Path, code: &str) -> Result<String, String> {
    if code.len() != 8 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return Err("请输入 8 位数字授权码".into());
    }
    let profile = required(dir)?;
    let response = http(&profile)?
        .post(format!("{}/v1/pair/resolve", profile.server_url()))
        .json(&json!({"code":code}))
        .send()
        .await
        .map_err(|_| "连接服务器失败")?;
    match response.status().as_u16() {
        200 => (),
        401 | 403 => return Err("服务密钥不正确，请重新设置".into()),
        429 => return Err("尝试过于频繁，请稍后重试".into()),
        _ => return Err("授权码无效、已过期或对方已离线".into()),
    }
    let target = response
        .json::<Target>()
        .await
        .map_err(|_| "无法识别目标 Mac")?;
    let pk: [u8; 32] = STANDARD
        .decode(&target.host_pubkey_b64)
        .ok()
        .and_then(|p| p.try_into().ok())
        .ok_or("目标 Mac 身份无效")?;
    if private_host_id(&pk) != target.host_id
        || target.host_name.contains(&profile.service_key)
        || target.host_name.chars().any(char::is_control)
        || target.host_name.len() > 256
        || profile
            .hosts
            .iter()
            .any(|h| h.host_id == target.host_id && h.host_pubkey_b64 != target.host_pubkey_b64)
    {
        return Err("目标 Mac 身份不一致".into());
    }
    if profile.sharing && ipc(dir, "status")?["host_pubkey_b64"] == target.host_pubkey_b64 {
        return Err("这是本机的授权码，请在另一台设备输入".into());
    }
    let identity = client::load_or_create_controller_identity(dir)?;
    let device_id = format!(
        "mac-{}",
        URL_SAFE_NO_PAD.encode(identity.public_key_bytes())
    );
    let mut request = crate::account_client::windows_capable_ws_request(&profile.signal_url)
        .map_err(|_| "服务地址无效")?;
    request.headers_mut().insert(
        SERVICE_KEY_HEADER,
        admission_header(&profile).map_err(|_| "服务密钥无效")?,
    );
    let raw = client::send_pair_request(
        request,
        &target.host_id,
        &device_id,
        "Mac",
        &STANDARD.encode(identity.public_key_bytes()),
        code,
    )
    .await
    .map_err(|_| "授权失败，请确认授权码有效且目标 Mac 已解锁")?;
    let approval: Value = serde_json::from_str(&raw).map_err(|_| "授权响应格式无效")?;
    if approval["host_pubkey_b64"] != target.host_pubkey_b64 {
        return Err("目标 Mac 身份已改变".into());
    }
    let host = PairedHost {
        host_id: target.host_id,
        host_name: target.host_name,
        host_pubkey_b64: target.host_pubkey_b64,
        fingerprint: PinnedHost::from_pubkey(pk).fingerprint,
        signal_url: profile.signal_url.clone(),
        device_id,
    };
    ServiceSettings::update(dir, |stored| {
        let mut current = stored
            .filter(|s| s.same_service(&profile))
            .ok_or("服务配置已变更，请重新连接")?;
        current.hosts.retain(|h| h.host_id != host.host_id);
        current.hosts.push(host.clone());
        Ok(current)
    })?;
    serde_json::to_string(&host).map_err(|_| "设备保存失败".into())
}

/// Opening a new copy of the app takes over from the service an earlier copy left running, unless
/// someone is controlling this Mac through it or it is locked, which pauses a session without
/// ending it. A later status read sees the new service. While sharing is off, the service ends:
/// earlier versions kept it running.
#[cfg(target_os = "macos")]
pub(crate) fn update_host(dir: &Path) {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    // Once per launch, so that two open copies do not keep taking the service from each other.
    static DONE: AtomicBool = AtomicBool::new(false);
    if !uses_login_item(dir) || DONE.swap(true, Relaxed) {
        return;
    }
    let dir = dir.to_path_buf();
    std::thread::spawn(move || {
        let _host = lock_host();
        if !host_needed(&dir) {
            crate::mac_ffi::retire_launch_agent();
            return;
        }
        let sharing = matches!(ServiceSettings::load(&dir), Ok(Some(profile)) if profile.sharing);
        // Without sharing the login item is only needed when the network is.
        if !crate::mac_ffi::launch_agent_outdated(sharing || network_in_use(&dir)) {
            return;
        }
        // On a busy Mac an answer can take too long. Only a service that never answers is not in use.
        if (0..3)
            .find_map(|_| ipc(&dir, "service_status").ok())
            .is_some_and(|s| s["controlling"] == true || s["screen_locked"] == true)
        {
            DONE.store(false, Relaxed);
            return;
        }
        // On failure the page shows the service as offline, and its buttons report the reason.
        let _ = crate::mac_ffi::install_launch_agent();
    });
}

#[cfg(target_os = "macos")]
pub(crate) fn ensure_host(dir: &Path) -> Result<(), String> {
    if ipc(dir, "service_status").is_err() {
        crate::mac_ffi::install_launch_agent()?;
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        while std::time::Instant::now() < deadline && ipc(dir, "service_status").is_err() {
            std::thread::sleep(Duration::from_millis(150));
        }
    }
    if ipc(dir, "status")?["account_bound"] != false {
        return Err("本机已绑定旧账户，请先从原账户关闭共享".into());
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn ensure_host(_dir: &Path) -> Result<(), String> {
    Err("仅 Mac 支持被控共享".into())
}

/// Ends the background service, also for the next login.
#[cfg(target_os = "macos")]
fn stop_host() -> Result<(), String> {
    crate::mac_ffi::stop_launch_agent()
}

#[cfg(not(target_os = "macos"))]
fn stop_host() -> Result<(), String> {
    Ok(())
}

#[cfg(target_os = "macos")]
fn can_restart_host() -> bool {
    crate::mac_ffi::can_restart_launch_agent()
}

#[cfg(not(target_os = "macos"))]
fn can_restart_host() -> bool {
    false
}

fn reload_host(dir: &Path) -> Result<(), String> {
    let raw = match host_ipc::call_hostd_in_dir(dir, json!({"op":"reload_service"})) {
        Ok(raw) => raw,
        Err(_) => {
            if !uses_login_item(dir) || !can_restart_host() {
                return Err("共享服务交接失败，请重试".into());
            }
            stop_host()?;
            if host_needed(dir) {
                ensure_host(dir)?;
            }
            return Ok(());
        }
    };
    let reply: Value = serde_json::from_str(&raw).map_err(|_| "共享服务响应无效")?;
    if reply.get("error").is_some() || reply["ok"] == false {
        return Err("共享服务不可用，请解锁本机并确认使用同一版本".into());
    }
    Ok(())
}

pub async fn set_sharing(dir: &Path, enabled: bool) -> Result<String, String> {
    let profile = required(dir)?;
    if enabled {
        check(&profile).await?;
    }
    let _host = lock_host();
    if enabled {
        ensure_host(dir)?;
    }
    ServiceSettings::update(dir, |old| {
        let mut current = old
            .filter(|s| s.same_service(&profile))
            .ok_or("请重新确认服务器")?;
        current.sharing = enabled;
        Ok(current)
    })?;
    if !enabled && uses_login_item(dir) {
        if host_needed(dir) {
            // Only for the network. It must be running to use it, and reloading
            // closes sharing while leaving connections to other devices open.
            ensure_host(dir)?;
            reload_host(dir)?;
        } else if let Err(err) = stop_host() {
            // It may still run, and then it has to learn that sharing is off.
            let _ = ipc(dir, "reload_service");
            return Err(err);
        }
    } else if enabled || host_ipc::is_hostd_listening_in_dir(dir) {
        // This also ends a running session, so that the controlling device learns about it.
        reload_host(dir)?;
    }
    // Resuming sharing only reopens access for already trusted devices.
    summary(dir)
}

pub fn new_code(dir: &Path) -> Result<String, String> {
    if !required(dir)?.sharing {
        return Err("请先开启共享".into());
    }
    {
        let _host = lock_host();
        ensure_host(dir)?;
    }
    ipc(dir, "new_service_code")?;
    summary(dir)
}

pub async fn run<T: Send + 'static>(
    task: impl std::future::Future<Output = Result<T, String>> + Send + 'static,
) -> Result<T, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(client::block_on_future(task));
    });
    rx.await.map_err(|_| "服务连接任务中断".to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use openuu_core::ledger::{HostAccountBinding, TrustedDeviceRecord};
    use openuu_core::protocol::DevicePlatform;

    const SERVICE_KEY: &str = "synthetic-service-key-for-tests";

    struct Folder(std::path::PathBuf);

    impl Folder {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("openuu-off-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn share(&self, sharing: bool) {
            let mut profile = ServiceSettings::new("https://192.0.2.7:9443", SERVICE_KEY).unwrap();
            profile.sharing = sharing;
            ServiceSettings::update(&self.0, |_| Ok(profile)).unwrap();
        }

        fn records(&self) -> LedgerStore {
            LedgerStore::open(&self.0.join("openuu.sqlite")).unwrap()
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn devices_can_be_listed_and_revoked_while_the_service_is_off() {
        let folder = Folder::new();
        let listed = || -> Vec<TrustedDeviceRecord> {
            serde_json::from_str(&trusted_devices(&folder.0).unwrap()).unwrap()
        };
        // Reading must not leave records behind on a computer that never shared.
        assert!(listed().is_empty());
        assert!(!revoke_device(&folder.0, "phone").unwrap());
        assert!(!folder.0.join("openuu.sqlite").exists());

        let service = ServiceSettings::new("https://192.0.2.7:9443", SERVICE_KEY).unwrap();
        let mine = format!("{}phone", service.trust_prefix());
        let other = "private:another-service:tablet";
        for id in [mine.as_str(), other, "older-pairing"] {
            let device = TrustedDeviceRecord {
                device_id: id.into(),
                name: id.into(),
                platform: DevicePlatform::Ios,
                pubkey_pem: vec![1],
                created_at: 1,
                last_seen_at: 1,
                revoked: false,
            };
            folder.records().upsert_trusted_device(&device).unwrap();
        }
        // Without a service only the older pairing counts.
        assert_eq!(listed().len(), 1);
        assert_eq!(listed()[0].device_id, "older-pairing");
        assert!(revoke_device(&folder.0, &mine).is_err());

        folder.share(false);
        let devices = listed();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].device_id, "phone");
        assert!(!devices[0].revoked);

        assert!(revoke_device(&folder.0, "phone").unwrap());
        assert!(listed()[0].revoked);
        assert!(!revoke_device(&folder.0, "tablet").unwrap());
        // The service reads the same records when it starts again.
        let revoked = |id: &str| folder.records().is_device_revoked(id).unwrap();
        assert_eq!(revoked(&mine), Some(true));
        assert_eq!(revoked(other), Some(false));
        assert_eq!(revoked("older-pairing"), Some(false));
    }

    #[test]
    fn the_service_is_needed_only_for_sharing_or_an_account() {
        let folder = Folder::new();
        assert!(host_needed(&folder.0), "the older pairing has no switch");
        folder.share(true);
        assert!(host_needed(&folder.0));
        folder.share(false);
        assert!(!host_needed(&folder.0));
        assert!(!network_in_use(&folder.0));

        // The network in use keeps the service, sharing or not. A device that
        // only follows the switch does not, once the switch is off.
        let scope = ServiceSettings::load(&folder.0)
            .unwrap()
            .unwrap()
            .trust_prefix();
        let key = vec![1u8];
        folder
            .records()
            .sync_network_devices(&scope, std::slice::from_ref(&key))
            .unwrap();
        let device = openuu_core::network::peer_id(&key);
        folder
            .records()
            .set_network_access(
                &scope,
                &device,
                openuu_core::ledger::NetworkAccess::Allowed,
                None,
            )
            .unwrap();
        assert!(host_needed(&folder.0));
        assert!(network_in_use(&folder.0));
        folder
            .records()
            .set_network_access(
                &scope,
                &device,
                openuu_core::ledger::NetworkAccess::Revoked,
                None,
            )
            .unwrap();
        assert!(!host_needed(&folder.0));
        folder
            .records()
            .set_network_allows_all(&scope, true)
            .unwrap();
        assert!(host_needed(&folder.0));
        folder
            .records()
            .set_network_allows_all(&scope, false)
            .unwrap();
        assert!(!host_needed(&folder.0));

        folder
            .records()
            .bind_host_account_clearing_legacy(&HostAccountBinding {
                owner_id: "owner".into(),
                owner_pubkey_b64: STANDARD.encode([1; 32]),
                device_id: "mac".into(),
                signal_url: "wss://192.0.2.7:9443/ws".into(),
                display_name: "Mac".into(),
                sharing_enabled: true,
                device_cert_json: "{}".into(),
                bound_at: 1,
            })
            .unwrap();
        assert!(host_needed(&folder.0));
        folder.records().unbind_host_account().unwrap();
        assert!(!host_needed(&folder.0));
        std::fs::write(folder.0.join("service.json"), "damaged").unwrap();
        assert!(host_needed(&folder.0));

        // Tests and development profiles must never stop the service of the installed app.
        assert!(!uses_login_item(&folder.0));
    }
}
