//! Admission to a private relay is separate from granting control of a Mac.
use std::path::Path;
use std::time::Duration;

use crate::{client, host_ipc};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use openuu_core::auth::PinnedHost;
use openuu_core::service::{PairedHost, SERVICE_KEY_HEADER, ServiceSettings, private_host_id};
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

pub fn summary(dir: &Path) -> Result<String, String> {
    #[cfg(target_os = "macos")]
    replace_old_host(dir);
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
    let response = http(&profile)?
        .get(format!("{}/v1/ice-config", profile.server_url()))
        .query(&[("host_id", &host.host_id)])
        .timeout(Duration::from_secs(5))
        .send()
        .await;
    let status = match response {
        Ok(r) if r.status() == reqwest::StatusCode::FORBIDDEN => "offline",
        Ok(r) if r.status() == reqwest::StatusCode::OK => {
            if r.json::<client::IceConfigPayload>().await.is_ok() {
                "online"
            } else {
                "unknown"
            }
        }
        _ => "unknown",
    };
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
/// ending it. A later status read sees the new service.
#[cfg(target_os = "macos")]
pub(crate) fn replace_old_host(dir: &Path) {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    // Once per launch, so that two open copies do not keep taking the service from each other.
    static DONE: AtomicBool = AtomicBool::new(false);
    // The agent always serves the default directory, so a profile elsewhere must not touch it.
    if openuu_core::env::env_var_os("OPENUU_DATA_DIR").is_some() || DONE.swap(true, Relaxed) {
        return;
    }
    let dir = dir.to_path_buf();
    std::thread::spawn(move || {
        if !crate::mac_ffi::launch_agent_outdated() {
            return;
        }
        if ipc(&dir, "service_status")
            .is_ok_and(|s| s["controlling"] == true || s["screen_locked"] == true)
        {
            DONE.store(false, Relaxed);
            return;
        }
        // On failure the page shows the service as offline, and its buttons report the reason.
        let _ = crate::mac_ffi::install_launch_agent();
    });
}

#[cfg(target_os = "macos")]
fn ensure_host(dir: &Path) -> Result<(), String> {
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
fn ensure_host(_dir: &Path) -> Result<(), String> {
    Err("仅 Mac 支持被控共享".into())
}

pub async fn set_sharing(dir: &Path, enabled: bool) -> Result<String, String> {
    let profile = required(dir)?;
    if enabled {
        check(&profile).await?;
        ensure_host(dir)?;
    }
    ServiceSettings::update(dir, |old| {
        let mut current = old
            .filter(|s| s.same_service(&profile))
            .ok_or("请重新确认服务器")?;
        current.sharing = enabled;
        Ok(current)
    })?;
    if enabled || host_ipc::is_hostd_listening_in_dir(dir) {
        ipc(dir, "reload_service")?;
    }
    // Resuming sharing only reopens access for already trusted devices.
    summary(dir)
}

pub fn new_code(dir: &Path) -> Result<String, String> {
    if !required(dir)?.sharing {
        return Err("请先开启共享".into());
    }
    ensure_host(dir)?;
    ipc(dir, "new_service_code")?;
    summary(dir)
}

pub async fn run(
    task: impl std::future::Future<Output = Result<String, String>> + Send + 'static,
) -> Result<String, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(client::block_on_future(task));
    });
    rx.await.map_err(|_| "服务连接任务中断".to_string())?
}
