use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use futures_util::{SinkExt as _, StreamExt as _};
use openuu_core::account::{
    DeviceCapabilities, DeviceCertParams, DeviceCertificate, EncryptedMasterVault, OwnerId,
    QrEnrollmentEnvelope, RevocationEvent, sign_passkey_admin, sign_passkey_bind,
    x25519_public_from_secret,
};
use openuu_core::auth::{DeviceSubkeyVerifyingKey, MasterIdentity};
use openuu_core::protocol::{
    DeviceActor, DevicePlatform, DirectoryDeviceSummary, SignalMessage,
    WINDOWS_PLATFORM_CAPABILITY_HEADER,
};
use rand::RngCore as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use uuid::Uuid;

use crate::client::load_or_create_controller_identity;

// The canonical names live in openuu-core::migration so the wipe and the
// migration cover exactly the same files.
use openuu_core::migration::{ACCOUNT_STATE_FILE, MASTER_SEED_FILE};

pub(crate) fn windows_capable_ws_request(
    url: &str,
) -> Result<tokio_tungstenite::tungstenite::http::Request<()>, tokio_tungstenite::tungstenite::Error>
{
    let mut request = url.into_client_request()?;
    request
        .headers_mut()
        .insert(WINDOWS_PLATFORM_CAPABILITY_HEADER, "1".parse().unwrap());
    Ok(request)
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub(crate) fn current_platform() -> DevicePlatform {
    #[cfg(target_os = "windows")]
    {
        DevicePlatform::Windows
    }
    #[cfg(not(target_os = "windows"))]
    {
        DevicePlatform::MacOs
    }
}

fn platform_str(p: DevicePlatform) -> &'static str {
    match p {
        DevicePlatform::Ios => "ios",
        DevicePlatform::IpadOs => "ipad_os",
        DevicePlatform::Android => "android",
        DevicePlatform::MacOs => "mac_os",
        DevicePlatform::Windows => "windows",
    }
}

pub fn normalize_ws_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("服务器地址不能为空".into());
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("wss://{trimmed}")
    };
    let mut u = url::Url::parse(&with_scheme).map_err(|e| format!("服务器地址格式错误: {e}"))?;
    let ws_scheme = match u.scheme() {
        "ws" | "http" => "ws",
        "wss" | "https" => "wss",
        other => return Err(format!("不支持的协议: {other}")),
    };
    u.set_scheme(ws_scheme)
        .map_err(|_| "无法标准化服务器地址".to_string())?;
    if u.path().is_empty() || u.path() == "/" {
        u.set_path("/ws");
    }
    u.set_query(None);
    Ok(u.to_string())
}

pub fn signal_http_url(signal_url: &str, path: &str) -> Result<url::Url, String> {
    let normalized = normalize_ws_url(signal_url)?;
    let mut u = url::Url::parse(&normalized).map_err(|e| e.to_string())?;
    let scheme = match u.scheme() {
        "ws" => "http",
        "wss" => "https",
        other => return Err(format!("unsupported scheme: {other}")),
    };
    u.set_scheme(scheme)
        .map_err(|_| "failed to convert ws scheme to http".to_string())?;
    u.set_path(path);
    u.set_query(None);
    Ok(u)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountDeviceDto {
    pub device_id: String,
    pub display_name: String,
    pub platform: String,
    pub can_be_controlled: bool,
    pub can_control: bool,
    pub sharing_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_pubkey_b64: Option<String>,
    pub cert_version: u32,
    pub device_cert_json: String,
    pub online: bool,
    pub last_seen_at: i64,
    pub is_current_device: bool,
}

impl AccountDeviceDto {
    pub fn from_summary(s: &DirectoryDeviceSummary, current_device_id: &str) -> Self {
        Self {
            device_id: s.device_id.clone(),
            display_name: s.display_name.clone(),
            platform: platform_str(s.platform).to_string(),
            can_be_controlled: s.can_be_controlled,
            can_control: s.can_control,
            sharing_enabled: s.sharing_enabled,
            host_pubkey_b64: s.host_pubkey_b64.clone(),
            cert_version: s.cert_version,
            device_cert_json: s.device_cert_json.clone(),
            online: s.online,
            last_seen_at: s.last_seen_at,
            is_current_device: s.device_id == current_device_id,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountStateDisk {
    pub owner_id: String,
    pub owner_short_id: String,
    pub owner_pubkey_b64: String,
    pub display_name: String,
    pub device_id: String,
    pub signal_url: String,
    pub cert_version: u32,
    pub device_cert_json: String,
    pub sharing_enabled: bool,
    pub can_be_controlled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_pubkey_b64: Option<String>,
    pub max_revocation_seq: u64,
    #[serde(default)]
    pub cached_devices: Vec<AccountDeviceDto>,
    #[serde(default)]
    pub revoked_device_ids: Vec<String>,
}

fn set_owner_only_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);
static ACCOUNT_STATE_IO_LOCK: OnceLock<StdMutex<()>> = OnceLock::new();

fn account_state_io_lock() -> &'static StdMutex<()> {
    ACCOUNT_STATE_IO_LOCK.get_or_init(|| StdMutex::new(()))
}

pub fn write_atomic_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let fname = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("openuu");
    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{fname}.{}.{seq}.tmp", std::process::id()));
    if let Err(e) = std::fs::write(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    set_owner_only_permissions(&tmp);
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(())
}

/// The lock file that guards `account_state.json` inside `data_dir`.
///
/// The lock file is persistent: deleting it would let two processes lock two
/// different files, which is the race the lock exists to prevent.
fn account_state_lock_path(data_dir: &Path) -> std::path::PathBuf {
    openuu_core::file_lock::lock_path_for(&data_dir.join(ACCOUNT_STATE_FILE))
}

/// Take the cross-process lock that guards `account_state.json`.
///
/// A failure to lock is reported instead of being ignored: continuing without
/// the lock would let another process overwrite the revocation sequence or
/// resurrect an account that was just signed out.
fn lock_account_state(data_dir: &Path) -> Result<openuu_core::file_lock::FileLock, String> {
    openuu_core::file_lock::FileLock::acquire_with_timeout(
        &account_state_lock_path(data_dir),
        std::time::Duration::from_secs(5),
    )
    .map_err(|e| format!("无法锁定账户状态文件: {e}"))
}

pub fn save_account_state(data_dir: &Path, state: &AccountStateDisk) -> Result<(), String> {
    let _guard = account_state_io_lock().lock().unwrap();
    // Saving creates the data directory when it is missing, as before; the
    // lock can only be taken once the directory exists.
    std::fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
    let _file_guard = lock_account_state(data_dir)?;
    let raw = serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?;
    write_atomic_private(&data_dir.join(ACCOUNT_STATE_FILE), &raw)
}

/// Atomically loads the latest on-disk `account_state.json`, applies `mutator` under a
/// process-wide lock, and writes back. Returns `Ok(None)` without recreating the file if
/// the local account was signed out / wiped concurrently.
///
/// The whole read-modify-write runs under the cross-process lock as well, so a
/// second openuu process cannot interleave its own read-modify-write and lose
/// a revocation, and cannot write a stale state back after another process
/// signed out.
fn update_existing_account_state<F>(
    data_dir: &Path,
    mutator: F,
) -> Result<Option<AccountStateDisk>, String>
where
    F: FnOnce(&mut AccountStateDisk),
{
    let _guard = account_state_io_lock().lock().unwrap();
    // A plain read must not create the account directory.
    if !data_dir.is_dir() {
        return Ok(None);
    }
    let _file_guard = lock_account_state(data_dir)?;
    let path = data_dir.join(ACCOUNT_STATE_FILE);
    if !path.exists() {
        return Ok(None);
    }
    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
    let mut state: AccountStateDisk = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let prev_seq = state.max_revocation_seq;
    let prev_revoked = state.revoked_device_ids.clone();
    mutator(&mut state);
    state.max_revocation_seq = state.max_revocation_seq.max(prev_seq);
    for id in prev_revoked {
        if !state.revoked_device_ids.contains(&id) {
            state.revoked_device_ids.push(id);
        }
    }
    let raw = serde_json::to_vec_pretty(&state).map_err(|e| e.to_string())?;
    write_atomic_private(&path, &raw)?;
    Ok(Some(state))
}

pub fn load_account_state(data_dir: &Path) -> Result<Option<AccountStateDisk>, String> {
    let _guard = account_state_io_lock().lock().unwrap();
    // A plain read of a missing data directory must not create it, and must
    // not create an account.
    if !data_dir.is_dir() {
        return Ok(None);
    }
    let _file_guard = lock_account_state(data_dir)?;
    let path = data_dir.join(ACCOUNT_STATE_FILE);
    if !path.exists() {
        return Ok(None);
    }
    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
    let parsed: AccountStateDisk = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    Ok(Some(parsed))
}

pub fn save_master_seed(data_dir: &Path, seed: &[u8; 32]) -> Result<(), String> {
    write_master_seed_file(data_dir, seed)
}

/// Store the account master seed.
///
/// On Windows the seed is stored as a DPAPI-protected blob so the file never
/// holds the seed in the clear.
#[cfg(not(target_os = "windows"))]
fn write_master_seed_file(data_dir: &Path, seed: &[u8; 32]) -> Result<(), String> {
    write_atomic_private(&data_dir.join(MASTER_SEED_FILE), seed)
}

/// Store the account master seed.
///
/// On Windows the seed is stored as a DPAPI-protected blob so the file never
/// holds the seed in the clear.
#[cfg(target_os = "windows")]
fn write_master_seed_file(data_dir: &Path, seed: &[u8; 32]) -> Result<(), String> {
    use openuu_core::secure_seed_file::{Protection, SeedFile};

    let store = SeedFile::new(data_dir.join(MASTER_SEED_FILE));
    store
        .write(&Protection::dpapi(), seed)
        .map_err(|e| e.to_string())
}

pub fn load_master_identity(data_dir: &Path) -> Result<MasterIdentity, String> {
    let seed = read_master_seed_file(data_dir)?;
    Ok(MasterIdentity::from_seed(seed))
}

/// Read the account master seed.
#[cfg(not(target_os = "windows"))]
fn read_master_seed_file(data_dir: &Path) -> Result<[u8; 32], String> {
    use openuu_core::secure_seed_file::{Protection, SeedFile, SeedFileError};

    let store = SeedFile::new(data_dir.join(MASTER_SEED_FILE));
    match store.read(&Protection::plaintext()) {
        Ok(seed) => Ok(seed),
        Err(SeedFileError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
            Err("当前设备未保存账户主密钥，请重新登录".to_string())
        }
        Err(err) => Err(format!("本地账户主密钥已损坏: {err}")),
    }
}

/// Read the account master seed.
///
/// On Windows a legacy raw seed is migrated to a DPAPI-protected blob the
/// first time it is read; a file that cannot be read is an error and is never
/// replaced by a fresh identity.
#[cfg(target_os = "windows")]
fn read_master_seed_file(data_dir: &Path) -> Result<[u8; 32], String> {
    use openuu_core::secure_seed_file::{Protection, SeedFile, SeedFileError};

    let store = SeedFile::new(data_dir.join(MASTER_SEED_FILE));
    match store.read(&Protection::dpapi()) {
        Ok(seed) => Ok(seed),
        Err(SeedFileError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
            Err("当前设备未保存账户主密钥，请重新登录".to_string())
        }
        Err(err) => Err(format!("本地账户主密钥已损坏: {err}")),
    }
}

/// Forgets the login passwords that were kept for unlocking devices that are no longer trusted.
fn forget_unlock_secrets(data_dir: &Path, removed: &[String]) {
    // The Keychain holds those of the app itself, whatever other data directory is in use.
    #[cfg(target_os = "macos")]
    if data_dir == crate::host_ipc::default_data_dir() {
        for device_id in removed {
            let _ = crate::mac_ffi::keychain_delete(device_id);
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (data_dir, removed);
}

pub fn wipe_local_account_files(data_dir: &Path) {
    let _guard = account_state_io_lock().lock().unwrap();
    // The migration copies rather than moves, so a migrated install can still
    // hold the same account files under the pre-rename directory; signing out
    // must wipe both, or the next start's migration retry would resurrect the
    // account the user just removed.
    //
    // The wipe runs under the cross-process lock of every file it removes, so
    // another openuu process cannot re-create the account state right after
    // it was deleted.
    openuu_core::migration::wipe_account_files_everywhere(data_dir);
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_decode(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char)
                .to_digit(16)
                .ok_or_else(|| "二维码格式无效".to_string())?;
            let lo = (bytes[i + 2] as char)
                .to_digit(16)
                .ok_or_else(|| "二维码格式无效".to_string())?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "二维码内容编码无效".to_string())
}

#[cfg(target_os = "macos")]
fn wipe_legacy_master_seed_file(data_dir: &Path) {
    let p = data_dir.join(MASTER_SEED_FILE);
    if p.exists() {
        let _ = std::fs::write(&p, [0u8; 32]);
        let _ = std::fs::remove_file(&p);
    }
}

fn parse_and_apply_missing_revocations(
    val: Option<&Value>,
    owner_pk: &[u8; 32],
    state: &mut AccountStateDisk,
    invalid_sig_msg: &str,
) -> Result<(), String> {
    let Some(v) = val.filter(|v| !v.is_null()) else {
        return Ok(());
    };
    let missing: Vec<RevocationEvent> = serde_json::from_value(v.clone())
        .map_err(|_| "服务器返回的撤销增量格式无效".to_string())?;
    for ev in &missing {
        ev.verify(owner_pk)
            .map_err(|_| invalid_sig_msg.to_string())?;
        if !state.revoked_device_ids.contains(&ev.revoked_device_id) {
            state.revoked_device_ids.push(ev.revoked_device_id.clone());
        }
        state.max_revocation_seq = state.max_revocation_seq.max(ev.seq);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MasterSeedStore {
    #[cfg(target_os = "macos")]
    PlatformKeychain,
    IsolatedFile,
}

type OwnerAuthorizer = Arc<dyn Fn(&str) -> bool + Send + Sync>;

#[derive(Clone)]
pub struct AccountClient {
    data_dir: PathBuf,
    http: reqwest::Client,
    seed_store: MasterSeedStore,
    owner_authorizer: Option<OwnerAuthorizer>,
}

/// The one HTTP client of the account calls: its connections are kept between calls. Redirects are
/// followed as they always were.
fn account_http() -> reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .expect("reqwest client")
        })
        .clone()
}

impl AccountClient {
    pub fn new(data_dir: PathBuf) -> Self {
        let http = account_http();
        #[cfg(target_os = "macos")]
        let seed_store = if std::env::var("OPENUU_TEST_FILE_KEYSTORE").as_deref() == Ok("1") {
            MasterSeedStore::IsolatedFile
        } else {
            MasterSeedStore::PlatformKeychain
        };
        #[cfg(not(target_os = "macos"))]
        let seed_store = MasterSeedStore::IsolatedFile;
        Self {
            data_dir,
            http,
            seed_store,
            owner_authorizer: None,
        }
    }

    pub fn new_for_test(data_dir: PathBuf) -> Self {
        let http = account_http();
        Self {
            data_dir,
            http,
            seed_store: MasterSeedStore::IsolatedFile,
            owner_authorizer: Some(Arc::new(|_| true)),
        }
    }

    pub fn uses_platform_keychain(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            matches!(self.seed_store, MasterSeedStore::PlatformKeychain)
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    pub fn with_owner_authorizer<F>(mut self, authorizer: F) -> Self
    where
        F: Fn(&str) -> bool + Send + Sync + 'static,
    {
        self.owner_authorizer = Some(Arc::new(authorizer));
        self
    }

    fn authorize_owner_action(&self, reason: &str) -> Result<(), String> {
        if let Some(ref auth) = self.owner_authorizer {
            if !auth(reason) {
                return Err("身份验证已取消".into());
            }
            return Ok(());
        }
        #[cfg(target_os = "macos")]
        {
            if std::env::var("OPENUU_SKIP_BIOMETRIC_IN_TEST").as_deref() != Ok("1")
                && !crate::mac_ffi::authorize_owner(reason)
            {
                return Err("身份验证已取消".into());
            }
        }
        #[cfg(target_os = "windows")]
        {
            if std::env::var("OPENUU_SKIP_BIOMETRIC_IN_TEST").as_deref() != Ok("1") {
                crate::windows_ffi::authorize_owner_blocking(
                    reason,
                    crate::windows_ffi::main_window_handle(),
                )
                .map_err(|e| e.user_message())?;
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let _ = reason;
        Ok(())
    }

    fn save_master_seed_for_client(&self, seed: &[u8; 32]) -> Result<(), String> {
        match self.seed_store {
            #[cfg(target_os = "macos")]
            MasterSeedStore::PlatformKeychain => {
                crate::mac_ffi::keychain_save_master(seed)?;
                wipe_legacy_master_seed_file(&self.data_dir);
                Ok(())
            }
            MasterSeedStore::IsolatedFile => save_master_seed(&self.data_dir, seed),
        }
    }

    fn load_master_identity_for_client(&self, reason: &str) -> Result<MasterIdentity, String> {
        if let Some(ref auth) = self.owner_authorizer
            && !auth(reason)
        {
            return Err("身份验证已取消".into());
        }
        match self.seed_store {
            #[cfg(target_os = "macos")]
            MasterSeedStore::PlatformKeychain => {
                let seed = crate::mac_ffi::keychain_load_master(reason).map_err(|e| {
                    if e.contains("-128") || e.contains("取消") {
                        "身份验证已取消".to_string()
                    } else {
                        e
                    }
                })?;
                Ok(MasterIdentity::from_seed(seed))
            }
            MasterSeedStore::IsolatedFile => {
                if self.owner_authorizer.is_none() {
                    self.authorize_owner_action(reason)?;
                }
                load_master_identity(&self.data_dir)
            }
        }
    }

    fn wipe_local_account_for_client(&self) {
        wipe_local_account_files(&self.data_dir);
        #[cfg(target_os = "macos")]
        if self.uses_platform_keychain() {
            crate::mac_ffi::keychain_wipe_account();
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn load_local_state(&self) -> Result<String, String> {
        let state = load_account_state(&self.data_dir)?;
        serde_json::to_string(&json!({
            "signedIn": state.is_some(),
            "state": state,
        }))
        .map_err(|e| e.to_string())
    }

    pub async fn probe_server_info(&self, signal_url: &str) -> Result<String, String> {
        let url = signal_http_url(signal_url, "/v2/server-info")?;
        let resp: Value = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| format!("无法连接服务器: {e}"))?
            .error_for_status()
            .map_err(|e| format!("服务器返回错误: {e}"))?
            .json()
            .await
            .map_err(|e| format!("解析服务器信息失败: {e}"))?;
        Ok(json!({
            "protocolVersion": resp["protocol_version"].as_u64().unwrap_or(2),
            "passkeyEnabled": resp["passkey_enabled"].as_bool().unwrap_or(false),
            "rpId": resp["rp_id"].as_str(),
            "prfEvalFirstB64": resp["prf_eval_first_b64"].as_str().unwrap_or(""),
            "allowLegacyMode": resp["allow_legacy_mode"].as_bool().unwrap_or(false),
            "signalUrl": normalize_ws_url(signal_url)?,
        })
        .to_string())
    }

    async fn recovery_auth(
        &self,
        signal_url: &str,
        master: &MasterIdentity,
        create_if_missing: bool,
        account_display_name: &str,
    ) -> Result<(String, Value), String> {
        let owner_pk_b64 = STANDARD.encode(master.public_key_bytes());
        let ch_url = signal_http_url(signal_url, "/v2/auth/recovery/challenge")?;
        let ch: Value = self
            .http
            .post(ch_url)
            .json(&json!({ "owner_pubkey_b64": owner_pk_b64 }))
            .send()
            .await
            .map_err(|e| format!("连接服务器失败: {e}"))?
            .error_for_status()
            .map_err(|e| format!("认证初始化失败: {e}"))?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        let challenge_id = ch["challenge_id"]
            .as_str()
            .ok_or_else(|| "missing challenge_id".to_string())?;
        let challenge_bytes = STANDARD
            .decode(ch["challenge_b64"].as_str().unwrap_or(""))
            .map_err(|e| e.to_string())?;
        let sig = master.sign(&challenge_bytes);

        let verify_url = signal_http_url(signal_url, "/v2/auth/recovery/verify")?;
        let resp = self
            .http
            .post(verify_url)
            .json(&json!({
                "challenge_id": challenge_id,
                "owner_pubkey_b64": owner_pk_b64,
                "signature_b64": STANDARD.encode(sig),
                "create_if_missing": create_if_missing,
                "display_name": account_display_name,
            }))
            .send()
            .await
            .map_err(|e| format!("认证提交失败: {e}"))?;
        if !resp.status().is_success() {
            let txt = resp.text().await.unwrap_or_default();
            return Err(format!("账户登录失败: {txt}"));
        }
        let body: Value = resp.json().await.map_err(|e| e.to_string())?;
        let token = body["session_token"]
            .as_str()
            .ok_or_else(|| "missing session_token".to_string())?
            .to_string();
        Ok((token, body))
    }

    pub async fn device_session_token(
        &self,
        signal_url: &str,
        device_id: &str,
    ) -> Result<String, String> {
        let controller_id = load_or_create_controller_identity(&self.data_dir)?;
        let ch_url = signal_http_url(signal_url, "/v2/auth/device/challenge")?;
        let ch: Value = self
            .http
            .post(ch_url)
            .json(&json!({ "device_id": device_id, "actor": "controller" }))
            .send()
            .await
            .map_err(|e| format!("设备认证请求失败: {e}"))?
            .error_for_status()
            .map_err(|e| format!("设备认证失败: {e}"))?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        let challenge_id = ch["challenge_id"]
            .as_str()
            .ok_or_else(|| "missing challenge_id".to_string())?;
        let nonce_bytes = STANDARD
            .decode(ch["nonce_b64"].as_str().unwrap_or(""))
            .map_err(|e| e.to_string())?;
        let sig = controller_id.sign(&nonce_bytes);

        let verify_url = signal_http_url(signal_url, "/v2/auth/device/verify")?;
        let resp = self
            .http
            .post(verify_url)
            .json(&json!({
                "challenge_id": challenge_id,
                "device_id": device_id,
                "actor": "controller",
                "signature_b64": STANDARD.encode(sig),
            }))
            .send()
            .await
            .map_err(|e| format!("设备认证校验失败: {e}"))?;
        if resp.status() == reqwest::StatusCode::FORBIDDEN {
            let body = resp.text().await.unwrap_or_default();
            if body.contains("device_revoked") {
                return Err("device_revoked".into());
            }
            return Err(format!("设备认证被拒绝: {body}"));
        }
        if !resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("设备认证失败: {body}"));
        }
        let body: Value = resp.json().await.map_err(|e| e.to_string())?;
        body["session_token"]
            .as_str()
            .map(ToString::to_string)
            .ok_or_else(|| "missing session_token".to_string())
    }

    async fn enroll_current_device(
        &self,
        signal_url: &str,
        owner_token: &str,
        master: &MasterIdentity,
        device_name: &str,
    ) -> Result<AccountStateDisk, String> {
        let trimmed = device_name.trim();
        let name = if trimmed.is_empty() {
            "我的 Mac"
        } else {
            trimmed
        };
        let char_len = name.chars().count();
        if !(1..=40).contains(&char_len) {
            return Err("设备名称长度需在 1 到 40 个字符之间".into());
        }

        let controller_id = load_or_create_controller_identity(&self.data_dir)?;
        let device_id = format!("dev_{}", Uuid::new_v4().simple());
        let cert = DeviceCertificate::sign(
            master,
            DeviceCertParams {
                cert_version: 1,
                device_id: device_id.clone(),
                device_pubkey: DeviceSubkeyVerifyingKey::Ed25519(controller_id.public_key_bytes()),
                host_pubkey_b64: None,
                platform: current_platform(),
                capabilities: DeviceCapabilities {
                    can_be_controlled: false,
                    can_control: true,
                },
                issued_at_unix: now_unix(),
            },
        );
        let enroll_url = signal_http_url(signal_url, "/v2/devices/enroll")?;
        let resp = self
            .http
            .post(enroll_url)
            .bearer_auth(owner_token)
            .json(&json!({
                "display_name": name,
                "device_cert": cert,
            }))
            .send()
            .await
            .map_err(|e| format!("注册设备失败: {e}"))?;
        if !resp.status().is_success() {
            let txt = resp.text().await.unwrap_or_default();
            return Err(format!("注册设备被拒绝: {txt}"));
        }

        // Fetch initial directory snapshot via GET /v2/devices
        let devices_url = signal_http_url(signal_url, "/v2/devices")?;
        let dir_body: Value = self
            .http
            .get(devices_url)
            .header(WINDOWS_PLATFORM_CAPABILITY_HEADER, "1")
            .bearer_auth(owner_token)
            .send()
            .await
            .map_err(|e| format!("获取设备列表失败: {e}"))?
            .error_for_status()
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        let summaries: Vec<DirectoryDeviceSummary> =
            serde_json::from_value(dir_body["devices"].clone()).unwrap_or_default();
        let revocations: Vec<RevocationEvent> =
            serde_json::from_value(dir_body["revocations"].clone()).unwrap_or_default();
        let owner_pk = master.public_key_bytes();
        let mut revoked_ids = Vec::new();
        for ev in &revocations {
            if ev.verify(&owner_pk).is_ok() && !revoked_ids.contains(&ev.revoked_device_id) {
                revoked_ids.push(ev.revoked_device_id.clone());
            }
        }
        let max_seq = dir_body["max_revocation_seq"].as_u64().unwrap_or(0);
        let owner_id = OwnerId::from_owner_pubkey(&owner_pk);
        let cached_devices: Vec<AccountDeviceDto> = summaries
            .iter()
            .map(|s| AccountDeviceDto::from_summary(s, &device_id))
            .collect();

        let state = AccountStateDisk {
            owner_id: owner_id.as_str().to_string(),
            owner_short_id: owner_id.short_display(),
            owner_pubkey_b64: STANDARD.encode(owner_pk),
            display_name: name.to_string(),
            device_id,
            signal_url: normalize_ws_url(signal_url)?,
            cert_version: 1,
            device_cert_json: serde_json::to_string(&cert).map_err(|e| e.to_string())?,
            sharing_enabled: false,
            can_be_controlled: false,
            host_pubkey_b64: None,
            max_revocation_seq: max_seq,
            cached_devices,
            revoked_device_ids: revoked_ids,
        };
        self.save_master_seed_for_client(&master.seed_bytes())?;
        save_account_state(&self.data_dir, &state)?;
        Ok(state)
    }

    pub async fn register_with_recovery_key(
        &self,
        signal_url: &str,
        device_name: &str,
        recovery_secret_opt: &str,
    ) -> Result<String, String> {
        let normalized_url = normalize_ws_url(signal_url)?;
        let master = if recovery_secret_opt.trim().is_empty() {
            MasterIdentity::generate()
        } else {
            MasterIdentity::from_wallet_secret(recovery_secret_opt).map_err(|e| e.to_string())?
        };
        let (owner_tok, _) = self
            .recovery_auth(&normalized_url, &master, true, "我的账户")
            .await?;
        let state = self
            .enroll_current_device(&normalized_url, &owner_tok, &master, device_name)
            .await?;
        Ok(json!({
            "recoverySecret": master.to_wallet_secret(),
            "state": state,
        })
        .to_string())
    }

    pub async fn login_with_recovery_key(
        &self,
        signal_url: &str,
        device_name: &str,
        recovery_secret: &str,
    ) -> Result<String, String> {
        let normalized_url = normalize_ws_url(signal_url)?;
        let master = MasterIdentity::from_wallet_secret(recovery_secret)
            .map_err(|_| "恢复密钥格式不正确".to_string())?;
        let (owner_tok, _) = self
            .recovery_auth(&normalized_url, &master, false, "我的账户")
            .await?;
        let state = self
            .enroll_current_device(&normalized_url, &owner_tok, &master, device_name)
            .await?;
        Ok(json!({ "state": state }).to_string())
    }

    pub async fn complete_passkey_register(&self, params_json: &str) -> Result<String, String> {
        let params: Value = serde_json::from_str(params_json).map_err(|e| e.to_string())?;
        let signal_url = normalize_ws_url(
            params["signalUrl"]
                .as_str()
                .ok_or_else(|| "missing signalUrl".to_string())?,
        )?;
        let device_name = params["deviceName"].as_str().unwrap_or("我的 Mac");
        let label = params["label"].as_str().unwrap_or("通行密钥");
        let challenge_id = params["challengeId"]
            .as_str()
            .ok_or_else(|| "missing challengeId".to_string())?;
        let client_data_json_b64 = params["clientDataJsonB64"]
            .as_str()
            .ok_or_else(|| "missing clientDataJsonB64".to_string())?;
        let attestation_object_b64 = params["attestationObjectB64"]
            .as_str()
            .ok_or_else(|| "missing attestationObjectB64".to_string())?;

        let (master, existing_bearer) = if let Some(secret) = params["recoverySecret"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
        {
            (
                MasterIdentity::from_wallet_secret(secret).map_err(|e| e.to_string())?,
                None,
            )
        } else if load_account_state(&self.data_dir)?.is_some() {
            let existing =
                self.load_master_identity_for_client("为当前 openuu 账户添加通行密钥")?;
            let (tok, _) = self
                .recovery_auth(&signal_url, &existing, true, "我的账户")
                .await?;
            (existing, Some(tok))
        } else {
            (MasterIdentity::generate(), None)
        };

        let canonical_cred_id_b64 = params["credentialIdB64"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(|cred_id_b64| {
                URL_SAFE_NO_PAD
                    .decode(cred_id_b64)
                    .or_else(|_| STANDARD.decode(cred_id_b64))
                    .map(|bytes| (URL_SAFE_NO_PAD.encode(&bytes), bytes))
                    .map_err(|e| e.to_string())
            })
            .transpose()?;

        let mut vault_wrap_opt: Option<EncryptedMasterVault> = None;
        let mut supports_prf = params["supportsPrf"].as_bool().unwrap_or(false);
        if let (Some(prf_b64), Some((_, cred_bytes))) = (
            params["prfOutputB64"].as_str().filter(|s| !s.is_empty()),
            &canonical_cred_id_b64,
        ) {
            let prf_bytes: [u8; 32] = URL_SAFE_NO_PAD
                .decode(prf_b64)
                .or_else(|_| STANDARD.decode(prf_b64))
                .map_err(|e| e.to_string())?
                .try_into()
                .map_err(|_| "invalid prfOutputB64 length (expected 32 bytes)".to_string())?;
            let mut salt = [0u8; 32];
            let mut nonce = [0u8; 12];
            rand::rngs::OsRng.fill_bytes(&mut salt);
            rand::rngs::OsRng.fill_bytes(&mut nonce);
            let vault = EncryptedMasterVault::seal(
                &master.seed_bytes(),
                &master.public_key_bytes(),
                cred_bytes,
                &prf_bytes,
                salt,
                nonce,
            )
            .map_err(|e| e.to_string())?;
            vault_wrap_opt = Some(vault);
            supports_prf = true;
        }

        let owner_sig_b64 = canonical_cred_id_b64.as_ref().map(|(canon_cred, _)| {
            STANDARD.encode(sign_passkey_bind(&master, challenge_id, canon_cred))
        });

        let finish_url = signal_http_url(&signal_url, "/v2/auth/passkey/register/finish")?;
        let mut req = self.http.post(finish_url).json(&json!({
            "challenge_id": challenge_id,
            "owner_pubkey_b64": STANDARD.encode(master.public_key_bytes()),
            "owner_sig_b64": owner_sig_b64,
            "display_name": "我的账户",
            "label": label,
            "client_data_json_b64": client_data_json_b64,
            "attestation_object_b64": attestation_object_b64,
            "supports_prf": supports_prf,
            "vault_wrap": vault_wrap_opt,
        }));
        if let Some(ref tok) = existing_bearer {
            req = req.bearer_auth(tok);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("通行密钥注册提交失败: {e}"))?;
        if !resp.status().is_success() {
            let txt = resp.text().await.unwrap_or_default();
            return Err(format!("通行密钥注册被拒绝: {txt}"));
        }
        let body: Value = resp.json().await.map_err(|e| e.to_string())?;
        let session_token = body["session_token"]
            .as_str()
            .ok_or_else(|| "missing session_token".to_string())?;

        // Enroll this device if not already enrolled
        let state = if let Some(existing) = load_account_state(&self.data_dir)? {
            existing
        } else {
            self.enroll_current_device(&signal_url, session_token, &master, device_name)
                .await?
        };
        Ok(json!({
            "recoverySecret": master.to_wallet_secret(),
            "credIdB64": body["cred_id_b64"],
            "hasVaultWrap": body["has_vault_wrap"],
            "state": state,
        })
        .to_string())
    }

    pub async fn complete_passkey_login(&self, params_json: &str) -> Result<String, String> {
        let params: Value = serde_json::from_str(params_json).map_err(|e| e.to_string())?;
        let signal_url = normalize_ws_url(
            params["signalUrl"]
                .as_str()
                .ok_or_else(|| "missing signalUrl".to_string())?,
        )?;
        let device_name = params["deviceName"].as_str().unwrap_or("我的 Mac");
        let finish_url = signal_http_url(&signal_url, "/v2/auth/passkey/login/finish")?;
        let resp = self
            .http
            .post(finish_url)
            .json(&json!({
                "challenge_id": params["challengeId"],
                "credential_id_b64": params["credentialIdB64"],
                "client_data_json_b64": params["clientDataJsonB64"],
                "authenticator_data_b64": params["authenticatorDataB64"],
                "signature_b64": params["signatureB64"],
            }))
            .send()
            .await
            .map_err(|e| format!("通行密钥登录提交失败: {e}"))?;
        if !resp.status().is_success() {
            let txt = resp.text().await.unwrap_or_default();
            return Err(format!("通行密钥验证失败: {txt}"));
        }
        let body: Value = resp.json().await.map_err(|e| e.to_string())?;
        let session_token = body["session_token"]
            .as_str()
            .ok_or_else(|| "missing session_token".to_string())?;
        let owner_pubkey_b64 = body["owner_pubkey_b64"]
            .as_str()
            .ok_or_else(|| "missing owner_pubkey_b64".to_string())?;
        let cred_id_b64 = body["cred_id_b64"].as_str().unwrap_or("");

        // If PRF output and vault_wrap are present, unlock MasterIdentity and finish enrollment directly.
        if let (Some(prf_b64), Some(vault_val)) = (
            params["prfOutputB64"].as_str().filter(|s| !s.is_empty()),
            body.get("vault_wrap").filter(|v| !v.is_null()),
        ) {
            let vault: EncryptedMasterVault =
                serde_json::from_value(vault_val.clone()).map_err(|e| e.to_string())?;
            let owner_pk: [u8; 32] = STANDARD
                .decode(owner_pubkey_b64)
                .map_err(|e| e.to_string())?
                .try_into()
                .map_err(|_| "invalid owner_pubkey_b64".to_string())?;
            let cred_bytes = URL_SAFE_NO_PAD
                .decode(cred_id_b64)
                .or_else(|_| STANDARD.decode(cred_id_b64))
                .map_err(|e| e.to_string())?;
            let prf_bytes: [u8; 32] = URL_SAFE_NO_PAD
                .decode(prf_b64)
                .or_else(|_| STANDARD.decode(prf_b64))
                .map_err(|e| e.to_string())?
                .try_into()
                .map_err(|_| "invalid prfOutputB64 length (expected 32 bytes)".to_string())?;
            let seed = vault
                .open(&owner_pk, &cred_bytes, &prf_bytes)
                .map_err(|_| "无法使用通行密钥解密账户主密钥".to_string())?;
            let master = MasterIdentity::from_seed(seed);
            let state = self
                .enroll_current_device(&signal_url, session_token, &master, device_name)
                .await?;
            return Ok(json!({
                "needsRecoveryUnlock": false,
                "state": state,
            })
            .to_string());
        }

        Ok(json!({
            "needsRecoveryUnlock": true,
            "sessionToken": session_token,
            "ownerId": body["owner_id"],
            "ownerPubkeyB64": owner_pubkey_b64,
            "credIdB64": cred_id_b64,
            "vaultWrap": body["vault_wrap"],
        })
        .to_string())
    }

    pub fn unlock_vault_with_prf(
        &self,
        cred_id_b64: &str,
        prf_output_b64: &str,
        vault_json: &str,
    ) -> Result<String, String> {
        let parsed: Value = serde_json::from_str(vault_json).map_err(|e| e.to_string())?;
        let owner_pk_b64 = parsed["ownerPubkeyB64"]
            .as_str()
            .or_else(|| parsed["owner_pubkey_b64"].as_str())
            .ok_or_else(|| "missing ownerPubkeyB64".to_string())?;
        let vault_val = parsed.get("vaultWrap").unwrap_or(&parsed);
        let vault: EncryptedMasterVault =
            serde_json::from_value(vault_val.clone()).map_err(|e| e.to_string())?;
        let owner_pk: [u8; 32] = STANDARD
            .decode(owner_pk_b64)
            .map_err(|e| e.to_string())?
            .try_into()
            .map_err(|_| "invalid owner_pubkey_b64".to_string())?;
        let cred_bytes = URL_SAFE_NO_PAD
            .decode(cred_id_b64)
            .or_else(|_| STANDARD.decode(cred_id_b64))
            .map_err(|e| e.to_string())?;
        let prf_bytes: [u8; 32] = URL_SAFE_NO_PAD
            .decode(prf_output_b64)
            .or_else(|_| STANDARD.decode(prf_output_b64))
            .map_err(|e| e.to_string())?
            .try_into()
            .map_err(|_| "invalid prfOutputB64 length (expected 32 bytes)".to_string())?;
        let seed = vault
            .open(&owner_pk, &cred_bytes, &prf_bytes)
            .map_err(|e| e.to_string())?;
        let master = MasterIdentity::from_seed(seed);
        let owner_id = OwnerId::from_owner_pubkey(&master.public_key_bytes());
        Ok(json!({
            "recoverySecret": master.to_wallet_secret(),
            "ownerId": owner_id.as_str(),
            "ownerPubkeyB64": STANDARD.encode(master.public_key_bytes()),
        })
        .to_string())
    }

    pub async fn create_qr_enrollment_session(&self) -> Result<String, String> {
        let state =
            load_account_state(&self.data_dir)?.ok_or_else(|| "当前未登录账户".to_string())?;
        let master = self.load_master_identity_for_client("生成新设备加入二维码")?;
        let token = self
            .device_session_token(&state.signal_url, &state.device_id)
            .await?;

        let mut ephemeral_secret = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut ephemeral_secret);
        let receiver_pub = x25519_public_from_secret(&ephemeral_secret);
        let envelope = QrEnrollmentEnvelope::seal(&master.seed_bytes(), &receiver_pub)
            .map_err(|e| e.to_string())?;

        let slot_url = signal_http_url(&state.signal_url, "/v2/enroll-qr/slot")?;
        let resp: Value = self
            .http
            .post(slot_url)
            .bearer_auth(&token)
            .json(&json!({ "envelope": envelope }))
            .send()
            .await
            .map_err(|e| format!("创建扫码会话失败: {e}"))?
            .error_for_status()
            .map_err(|e| format!("服务器拒绝扫码会话: {e}"))?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        let slot_id = resp["slot_id"]
            .as_str()
            .ok_or_else(|| "missing slot_id".to_string())?;
        let expires_at = resp["expires_at"].as_i64().unwrap_or(now_unix() + 120);
        let qr_uri = format!(
            "rsdesk://enroll?sig={}&slot={}&k={}",
            percent_encode(&state.signal_url),
            percent_encode(slot_id),
            URL_SAFE_NO_PAD.encode(ephemeral_secret),
        );
        Ok(json!({
            "qrUri": qr_uri,
            "slotId": slot_id,
            "expiresAt": expires_at,
        })
        .to_string())
    }

    pub async fn join_via_qr_enrollment(
        &self,
        qr_uri: &str,
        device_name: &str,
    ) -> Result<String, String> {
        // The URI scheme is an interchange format: it keeps the pre-rename
        // spelling so a pre-rename peer can scan it, and both spellings parse.
        let trimmed = qr_uri.trim();
        let query = trimmed
            .strip_prefix("openuu://enroll?")
            .or_else(|| trimmed.strip_prefix("rsdesk://enroll?"))
            .ok_or_else(|| "无效的加入二维码".to_string())?;
        let mut sig_url = None;
        let mut slot_id = None;
        let mut key_b64 = None;
        for pair in query.split('&') {
            let (k, v) = pair
                .split_once('=')
                .ok_or_else(|| "二维码参数格式错误".to_string())?;
            match k {
                "sig" => sig_url = Some(percent_decode(v)?),
                "slot" => slot_id = Some(percent_decode(v)?),
                "k" => key_b64 = Some(v.to_string()),
                _ => {}
            }
        }
        let signal_url = sig_url.ok_or_else(|| "二维码缺少服务器地址".to_string())?;
        let slot_id = slot_id.ok_or_else(|| "二维码缺少会话标识".to_string())?;
        let secret_bytes = URL_SAFE_NO_PAD
            .decode(key_b64.ok_or_else(|| "二维码缺少临时密钥".to_string())?)
            .map_err(|_| "二维码临时密钥损坏".to_string())?;
        let ephemeral_secret: [u8; 32] = secret_bytes
            .try_into()
            .map_err(|_| "二维码临时密钥长度错误".to_string())?;

        let take_url = signal_http_url(&signal_url, &format!("/v2/enroll-qr/slot/{slot_id}"))?;
        let resp = self
            .http
            .get(take_url)
            .send()
            .await
            .map_err(|e| format!("拉取扫码凭证失败: {e}"))?;
        if !resp.status().is_success() {
            return Err("二维码已过期或已被使用，请在已登录设备重新生成".into());
        }
        let body: Value = resp.json().await.map_err(|e| e.to_string())?;
        let envelope: QrEnrollmentEnvelope =
            serde_json::from_value(body["envelope"].clone()).map_err(|e| e.to_string())?;
        let master_seed = envelope
            .open(&ephemeral_secret)
            .map_err(|_| "无法解密二维码中的账户凭证".to_string())?;
        let master = MasterIdentity::from_seed(master_seed);
        self.login_with_recovery_key(&signal_url, device_name, &master.to_wallet_secret())
            .await
    }

    pub async fn enable_local_mac_sharing(&self, enabled: bool) -> Result<String, String> {
        let mut state =
            load_account_state(&self.data_dir)?.ok_or_else(|| "当前未登录账户".to_string())?;
        let token = self
            .device_session_token(&state.signal_url, &state.device_id)
            .await?;

        if enabled {
            let status_raw =
                crate::host_ipc::call_hostd_in_dir(&self.data_dir, json!({ "op": "status" }))?;
            let status: Value = serde_json::from_str(&status_raw).map_err(|e| e.to_string())?;
            let host_pubkey_b64 = status["host_pubkey_b64"]
                .as_str()
                .ok_or_else(|| "无法读取本机被控服务公钥".to_string())?
                .to_string();

            if state.host_pubkey_b64.as_deref() != Some(host_pubkey_b64.as_str())
                || !state.can_be_controlled
            {
                let master = self.load_master_identity_for_client("开启本机远程控制共享")?;
                let controller_id = load_or_create_controller_identity(&self.data_dir)?;
                let next_ver = state.cert_version + 1;
                let cert = DeviceCertificate::sign(
                    &master,
                    DeviceCertParams {
                        cert_version: next_ver,
                        device_id: state.device_id.clone(),
                        device_pubkey: DeviceSubkeyVerifyingKey::Ed25519(
                            controller_id.public_key_bytes(),
                        ),
                        host_pubkey_b64: Some(host_pubkey_b64.clone()),
                        platform: current_platform(),
                        capabilities: DeviceCapabilities {
                            can_be_controlled: true,
                            can_control: true,
                        },
                        issued_at_unix: now_unix(),
                    },
                );
                let enroll_url = signal_http_url(&state.signal_url, "/v2/devices/enroll")?;
                let resp = self
                    .http
                    .post(enroll_url)
                    .bearer_auth(&token)
                    .json(&json!({
                        "display_name": state.display_name,
                        "device_cert": cert,
                    }))
                    .send()
                    .await
                    .map_err(|e| format!("更新设备证书失败: {e}"))?;
                if !resp.status().is_success() {
                    let txt = resp.text().await.unwrap_or_default();
                    return Err(format!("升级本机远程控制证书失败: {txt}"));
                }
                let cert_json = serde_json::to_string(&cert).map_err(|e| e.to_string())?;
                state.cert_version = next_ver;
                state.device_cert_json = cert_json.clone();
                state.can_be_controlled = true;
                state.host_pubkey_b64 = Some(host_pubkey_b64.clone());
                // Persist upgraded cert_version immediately after server enroll succeeds so
                // retries after a later bind/PATCH failure never re-sign the same cert_version.
                if let Some(updated) = update_existing_account_state(&self.data_dir, |s| {
                    if next_ver >= s.cert_version {
                        s.cert_version = next_ver;
                        s.device_cert_json = cert_json.clone();
                        s.can_be_controlled = true;
                        s.host_pubkey_b64 = Some(host_pubkey_b64.clone());
                    }
                })? {
                    state = updated;
                }
            }

            let bind_raw = crate::host_ipc::call_hostd_in_dir(
                &self.data_dir,
                json!({
                    "op": "bind_account",
                    "owner_id": state.owner_id,
                    "owner_pubkey_b64": state.owner_pubkey_b64,
                    "device_id": state.device_id,
                    "signal_url": state.signal_url,
                    "display_name": state.display_name,
                    "device_cert_json": state.device_cert_json,
                    "sharing_enabled": true,
                }),
            )?;
            if bind_raw.contains("\"error\"") {
                return Err(format!("绑定本机远程控制服务失败: {bind_raw}"));
            }
        } else if state.can_be_controlled
            || state.sharing_enabled
            || crate::host_ipc::is_hostd_listening_in_dir(&self.data_dir)
        {
            let pause_raw = crate::host_ipc::call_hostd_in_dir(
                &self.data_dir,
                json!({
                    "op": "set_sharing_enabled",
                    "enabled": false,
                }),
            )
            .map_err(|_| {
                "无法通知本机远程控制服务暂停共享，请确认后台服务已运行后重试".to_string()
            })?;
            if pause_raw.contains("\"error\"") {
                return Err("暂停本机远程控制服务失败，请稍后重试".into());
            }
        }

        let patch_url = signal_http_url(
            &state.signal_url,
            &format!("/v2/devices/{}", state.device_id),
        )?;
        let resp = self
            .http
            .patch(patch_url)
            .bearer_auth(&token)
            .json(&json!({ "sharing_enabled": enabled }))
            .send()
            .await
            .map_err(|e| format!("同步远控开关失败: {e}"))?;
        if !resp.status().is_success() {
            let txt = resp.text().await.unwrap_or_default();
            return Err(format!("服务器更新远控状态失败: {txt}"));
        }

        let persisted = update_existing_account_state(&self.data_dir, |s| {
            s.sharing_enabled = enabled;
            s.can_be_controlled = state.can_be_controlled;
            if state.cert_version >= s.cert_version {
                s.cert_version = state.cert_version;
                s.device_cert_json = state.device_cert_json.clone();
                s.host_pubkey_b64 = state.host_pubkey_b64.clone();
            }
            for d in &mut s.cached_devices {
                if d.device_id == s.device_id {
                    d.sharing_enabled = enabled;
                    d.can_be_controlled = s.can_be_controlled;
                    d.host_pubkey_b64 = s.host_pubkey_b64.clone();
                    d.cert_version = s.cert_version;
                    d.device_cert_json = s.device_cert_json.clone();
                }
            }
        })?
        .unwrap_or(state);
        serde_json::to_string(&persisted).map_err(|e| e.to_string())
    }

    pub async fn rename_device(&self, device_id: &str, new_name: &str) -> Result<String, String> {
        let trimmed = new_name.trim();
        let len = trimmed.chars().count();
        if !(1..=40).contains(&len) {
            return Err("设备名称需为 1 到 40 个字符".into());
        }
        let mut state =
            load_account_state(&self.data_dir)?.ok_or_else(|| "当前未登录账户".to_string())?;
        let token = self
            .device_session_token(&state.signal_url, &state.device_id)
            .await?;
        let patch_url = signal_http_url(&state.signal_url, &format!("/v2/devices/{device_id}"))?;
        let resp = self
            .http
            .patch(patch_url)
            .bearer_auth(&token)
            .json(&json!({ "display_name": trimmed }))
            .send()
            .await
            .map_err(|e| format!("重命名请求失败: {e}"))?;
        if !resp.status().is_success() {
            let txt = resp.text().await.unwrap_or_default();
            return Err(format!("重命名失败: {txt}"));
        }
        let summary: DirectoryDeviceSummary = resp.json().await.map_err(|e| e.to_string())?;
        if device_id == state.device_id {
            state.display_name = trimmed.to_string();
            let _ = crate::host_ipc::call_hostd_in_dir(
                &self.data_dir,
                json!({
                    "op": "update_host_name",
                    "display_name": trimmed,
                }),
            );
        }
        let _ = update_existing_account_state(&self.data_dir, |s| {
            if device_id == s.device_id {
                s.display_name = trimmed.to_string();
            }
            for d in &mut s.cached_devices {
                if d.device_id == device_id {
                    d.display_name = trimmed.to_string();
                }
            }
        })?;
        let dto = AccountDeviceDto::from_summary(&summary, &state.device_id);
        serde_json::to_string(&dto).map_err(|e| e.to_string())
    }

    pub async fn revoke_device(&self, target_device_id: &str) -> Result<String, String> {
        let mut state =
            load_account_state(&self.data_dir)?.ok_or_else(|| "当前未登录账户".to_string())?;
        let master = self.load_master_identity_for_client("移除账户中的设备")?;
        let owner_pk = master.public_key_bytes();
        let token = self
            .device_session_token(&state.signal_url, &state.device_id)
            .await?;

        let start_url = signal_http_url(
            &state.signal_url,
            &format!("/v2/devices/{target_device_id}/revoke/start"),
        )?;
        let start_body: Value = self
            .http
            .post(start_url)
            .bearer_auth(&token)
            .json(&json!({ "known_seq": state.max_revocation_seq }))
            .send()
            .await
            .map_err(|e| format!("获取撤销序号失败: {e}"))?
            .error_for_status()
            .map_err(|e| format!("无法开始移除设备: {e}"))?
            .json()
            .await
            .map_err(|e| e.to_string())?;

        let mut next_seq = start_body["next_seq"]
            .as_u64()
            .ok_or_else(|| "missing next_seq".to_string())?;
        parse_and_apply_missing_revocations(
            start_body.get("missing_events"),
            &owner_pk,
            &mut state,
            "服务器返回的撤销记录签名无效",
        )?;

        let finish_url = signal_http_url(
            &state.signal_url,
            &format!("/v2/devices/{target_device_id}/revoke/finish"),
        )?;
        let mut applied_event: Option<RevocationEvent> = None;
        for attempt in 0..2 {
            let ev =
                RevocationEvent::sign(&master, next_seq, target_device_id.to_string(), now_unix());
            let resp = self
                .http
                .post(finish_url.clone())
                .bearer_auth(&token)
                .json(&json!({ "event": ev }))
                .send()
                .await
                .map_err(|e| format!("提交移除请求失败: {e}"))?;
            if resp.status().is_success() {
                applied_event = Some(ev);
                break;
            }
            if resp.status() == reqwest::StatusCode::CONFLICT && attempt == 0 {
                let conflict: Value = resp.json().await.map_err(|e| e.to_string())?;
                parse_and_apply_missing_revocations(
                    conflict.get("missing_events"),
                    &owner_pk,
                    &mut state,
                    "冲突返回的撤销事件签名无效",
                )?;
                next_seq = conflict["next_seq"]
                    .as_u64()
                    .ok_or_else(|| "missing next_seq on conflict".to_string())?;
                continue;
            }
            let txt = resp.text().await.unwrap_or_default();
            return Err(format!("移除设备失败: {txt}"));
        }

        let ev = applied_event.ok_or_else(|| "移除设备冲突重试失败".to_string())?;
        let applied_seq = state.max_revocation_seq.max(ev.seq);
        let applied_revoked = state.revoked_device_ids.clone();
        let _ = update_existing_account_state(&self.data_dir, |s| {
            s.max_revocation_seq = s.max_revocation_seq.max(applied_seq);
            for id in &applied_revoked {
                if !s.revoked_device_ids.contains(id) {
                    s.revoked_device_ids.push(id.clone());
                }
            }
            if !s.revoked_device_ids.contains(&ev.revoked_device_id) {
                s.revoked_device_ids.push(ev.revoked_device_id.clone());
            }
            s.cached_devices.retain(|d| d.device_id != target_device_id);
        })?;
        forget_unlock_secrets(&self.data_dir, std::slice::from_ref(&ev.revoked_device_id));
        let _ = crate::host_ipc::call_hostd_in_dir(
            &self.data_dir,
            json!({
                "op": "sync_revocations",
                "events": [ev],
            }),
        );

        if target_device_id == state.device_id {
            let _ = crate::host_ipc::call_hostd_in_dir(
                &self.data_dir,
                json!({ "op": "unbind_account" }),
            );
            self.wipe_local_account_for_client();
        }

        Ok(json!({
            "ok": true,
            "seq": ev.seq,
            "revokedDeviceId": target_device_id,
        })
        .to_string())
    }

    pub async fn list_passkeys(&self) -> Result<String, String> {
        let state =
            load_account_state(&self.data_dir)?.ok_or_else(|| "当前未登录账户".to_string())?;
        let master = self.load_master_identity_for_client("查看账户通行密钥列表")?;
        let token = self
            .device_session_token(&state.signal_url, &state.device_id)
            .await?;
        let ts = now_unix();
        let sig_b64 = STANDARD.encode(sign_passkey_admin(&master, "list", "", ts));
        let url = signal_http_url(&state.signal_url, "/v2/account/passkeys")?;
        let body: Value = self
            .http
            .get(url)
            .bearer_auth(&token)
            // The header names are wire identifiers: they keep their pre-rename
            // spelling so a pre-rename server can read them (the server accepts
            // both spellings).
            .header("X-rsdesk-Timestamp", ts.to_string())
            .header("X-rsdesk-Owner-Sig", sig_b64)
            .send()
            .await
            .map_err(|e| format!("获取通行密钥列表失败: {e}"))?
            .error_for_status()
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        Ok(body.to_string())
    }

    pub async fn delete_passkey(&self, cred_id_b64: &str) -> Result<bool, String> {
        let state =
            load_account_state(&self.data_dir)?.ok_or_else(|| "当前未登录账户".to_string())?;
        let master = self.load_master_identity_for_client("删除账户通行密钥")?;
        let token = self
            .device_session_token(&state.signal_url, &state.device_id)
            .await?;
        let ts = now_unix();
        let sig_b64 = STANDARD.encode(sign_passkey_admin(&master, "delete", cred_id_b64, ts));
        let url = signal_http_url(
            &state.signal_url,
            &format!("/v2/account/passkeys/{}", percent_encode(cred_id_b64)),
        )?;
        let resp = self
            .http
            .delete(url)
            .bearer_auth(&token)
            // The header names are wire identifiers: they keep their pre-rename
            // spelling so a pre-rename server can read them (the server accepts
            // both spellings).
            .header("X-rsdesk-Timestamp", ts.to_string())
            .header("X-rsdesk-Owner-Sig", sig_b64)
            .send()
            .await
            .map_err(|e| format!("删除通行密钥失败: {e}"))?;
        Ok(resp.status().is_success())
    }

    pub fn sign_out_local_device(&self) -> Result<bool, String> {
        let state_opt = load_account_state(&self.data_dir)?;
        let needs_host_unbind = state_opt
            .as_ref()
            .is_some_and(|s| s.can_be_controlled || s.sharing_enabled)
            || crate::host_ipc::is_hostd_listening_in_dir(&self.data_dir);
        if needs_host_unbind {
            let mut unbound = false;
            for attempt in 0..3 {
                match crate::host_ipc::call_hostd_in_dir(
                    &self.data_dir,
                    json!({ "op": "unbind_account" }),
                ) {
                    Ok(resp) if !resp.contains("\"error\"") => {
                        unbound = true;
                        break;
                    }
                    _ if attempt < 2 => {
                        std::thread::sleep(Duration::from_millis(150));
                    }
                    _ => {}
                }
            }
            if !unbound {
                return Err(
                    "退出失败：无法解除本机远程控制服务的账户绑定，请确认后台服务已运行后重试"
                        .into(),
                );
            }
        }
        self.wipe_local_account_for_client();
        Ok(true)
    }

    pub fn export_recovery_secret(&self) -> Result<String, String> {
        let master = self.load_master_identity_for_client("查看 openuu 账户恢复密钥")?;
        Ok(master.to_wallet_secret())
    }

    pub fn verify_host_cert_and_extract_pubkey(
        &self,
        device_cert_json: &str,
        expected_device_id: &str,
    ) -> Result<String, String> {
        let expected_id = expected_device_id.trim();
        if expected_id.is_empty() {
            return Err("目标设备标识缺失，已拦截连接".into());
        }
        let state =
            load_account_state(&self.data_dir)?.ok_or_else(|| "当前未登录账户".to_string())?;
        let owner_pk: [u8; 32] = STANDARD
            .decode(&state.owner_pubkey_b64)
            .map_err(|e| e.to_string())?
            .try_into()
            .map_err(|_| "invalid stored owner_pubkey_b64".to_string())?;
        let cert: DeviceCertificate =
            serde_json::from_str(device_cert_json).map_err(|e| format!("设备证书格式无效: {e}"))?;
        cert.verify(&owner_pk)
            .map_err(|_| "目标电脑的身份证书校验失败，已拦截连接".to_string())?;
        if cert.device_id != expected_id {
            return Err("目标电脑的身份证书与所选设备不匹配，已拦截连接".into());
        }
        if state.revoked_device_ids.contains(&cert.device_id) {
            return Err("目标电脑已被撤销授权".into());
        }
        if !cert.capabilities.can_be_controlled {
            return Err("目标设备未开启被控能力".into());
        }
        let host_pk_b64 = cert
            .host_pubkey_b64
            .ok_or_else(|| "目标设备证书缺少主机公钥".to_string())?;
        let raw = STANDARD
            .decode(&host_pk_b64)
            .map_err(|_| "主机公钥编码无效".to_string())?;
        if raw.len() != 32 {
            return Err("主机公钥长度无效".into());
        }
        Ok(host_pk_b64)
    }
}

pub struct AccountDirectoryStream {
    stop_tx: watch::Sender<bool>,
    event_rx: Arc<AsyncMutex<mpsc::UnboundedReceiver<String>>>,
}

async fn wait_stream_stopped(stop_rx: &mut watch::Receiver<bool>) {
    loop {
        if *stop_rx.borrow_and_update() {
            return;
        }
        if stop_rx.changed().await.is_err() {
            return;
        }
    }
}

impl AccountDirectoryStream {
    pub async fn connect(data_dir: PathBuf) -> Result<Self, String> {
        if load_account_state(&data_dir)?.is_none() {
            return Err("当前未登录账户".into());
        }
        let (stop_tx, stop_rx) = watch::channel(false);
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            run_directory_stream_loop(data_dir, tx, stop_rx).await;
        });
        Ok(Self {
            stop_tx,
            event_rx: Arc::new(AsyncMutex::new(rx)),
        })
    }

    pub fn spawn_on_runtime(data_dir: PathBuf) -> Result<Self, String> {
        if load_account_state(&data_dir)?.is_none() {
            return Err("当前未登录账户".into());
        }
        let (stop_tx, stop_rx) = watch::channel(false);
        let (tx, rx) = mpsc::unbounded_channel();
        crate::client::spawn_background(async move {
            run_directory_stream_loop(data_dir, tx, stop_rx).await;
        });
        Ok(Self {
            stop_tx,
            event_rx: Arc::new(AsyncMutex::new(rx)),
        })
    }

    pub fn disconnect(&self) {
        let _ = self.stop_tx.send(true);
    }

    pub async fn next_event(&self) -> Result<String, String> {
        let mut rx = self.event_rx.lock().await;
        rx.recv()
            .await
            .ok_or_else(|| "directory event stream closed".to_string())
    }

    pub fn receiver(&self) -> Arc<AsyncMutex<mpsc::UnboundedReceiver<String>>> {
        Arc::clone(&self.event_rx)
    }
}

async fn run_directory_stream_loop(
    data_dir: PathBuf,
    event_tx: mpsc::UnboundedSender<String>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let client = AccountClient::new(data_dir.clone());
    while !*stop_rx.borrow() {
        let Ok(Some(mut state)) = load_account_state(&data_dir) else {
            break;
        };
        let owner_pk: [u8; 32] = match STANDARD
            .decode(&state.owner_pubkey_b64)
            .ok()
            .and_then(|v| v.try_into().ok())
        {
            Some(arr) => arr,
            None => break,
        };

        let token_res = tokio::select! {
            _ = wait_stream_stopped(&mut stop_rx) => break,
            res = client.device_session_token(&state.signal_url, &state.device_id) => res,
        };
        let token = match token_res {
            Ok(t) => t,
            Err(e) if e == "device_revoked" => {
                let _ = crate::host_ipc::call_hostd_in_dir(
                    &data_dir,
                    json!({ "op": "unbind_account" }),
                );
                wipe_local_account_files(&data_dir);
                #[cfg(target_os = "macos")]
                if data_dir == crate::host_ipc::default_data_dir() {
                    crate::mac_ffi::keychain_wipe_account();
                }
                let _ = event_tx.send(
                    json!({ "type": "revoked_self", "reason": "device_revoked" }).to_string(),
                );
                break;
            }
            Err(_) => {
                let _ = event_tx.send(
                    json!({ "type": "connection_state", "state": "reconnecting" }).to_string(),
                );
                tokio::select! {
                    _ = wait_stream_stopped(&mut stop_rx) => break,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
                }
            }
        };

        let ws_res = tokio::select! {
            _ = wait_stream_stopped(&mut stop_rx) => break,
            res = async {
                let request = windows_capable_ws_request(&state.signal_url)?;
                tokio_tungstenite::connect_async(request).await
            } => res,
        };
        let Ok((ws, _)) = ws_res else {
            let _ = event_tx
                .send(json!({ "type": "connection_state", "state": "reconnecting" }).to_string());
            tokio::select! {
                _ = wait_stream_stopped(&mut stop_rx) => break,
                _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
            }
        };

        let (mut sink, mut stream) = ws.split();
        let auth = SignalMessage::AuthSession {
            session_token: token,
            device_id: state.device_id.clone(),
            actor: DeviceActor::Controller,
            last_revocation_seq: state.max_revocation_seq,
        };
        if sink
            .send(Message::Text(
                serde_json::to_string(&auth).unwrap_or_default().into(),
            ))
            .await
            .is_err()
        {
            continue;
        }

        let mut revoked_self = false;
        let mut stopped = false;
        loop {
            tokio::select! {
                _ = wait_stream_stopped(&mut stop_rx) => {
                    stopped = true;
                    break;
                }
                inbound = stream.next() => {
                    if *stop_rx.borrow() {
                        stopped = true;
                        break;
                    }
                    let Some(Ok(msg)) = inbound else { break };
                    let Message::Text(txt) = msg else { continue };
                    let Ok(sig) = serde_json::from_str::<SignalMessage>(&txt) else { continue };
                    match sig {
                        SignalMessage::DeviceDirectorySnapshot { devices, revocations, max_revocation_seq: _ } => {
                            let mut verified_rev_ids = Vec::new();
                            let mut verified_max_seq = 0u64;
                            let mut self_hit = false;
                            for ev in &revocations {
                                if ev.verify(&owner_pk).is_ok() {
                                    if ev.revoked_device_id == state.device_id {
                                        self_hit = true;
                                    }
                                    verified_rev_ids.push(ev.revoked_device_id.clone());
                                    verified_max_seq = verified_max_seq.max(ev.seq);
                                }
                            }
                            if self_hit {
                                let ack_seq = state.max_revocation_seq.max(verified_max_seq);
                                if let Ok(ack_json) = serde_json::to_string(&SignalMessage::RevocationAck {
                                    applied_seq: ack_seq,
                                }) {
                                    let _ = sink.send(Message::Text(ack_json.into())).await;
                                }
                                let _ = crate::host_ipc::call_hostd_in_dir(&data_dir, json!({ "op": "unbind_account" }));
                                wipe_local_account_files(&data_dir);
                                #[cfg(target_os = "macos")]
                                if data_dir == crate::host_ipc::default_data_dir() {
                                    crate::mac_ffi::keychain_wipe_account();
                                }
                                let _ = event_tx.send(
                                    json!({ "type": "revoked_self", "reason": "device_revoked" }).to_string(),
                                );
                                revoked_self = true;
                                break;
                            }
                            let dtos: Vec<AccountDeviceDto> = devices
                                .iter()
                                .filter(|d| !verified_rev_ids.contains(&d.device_id))
                                .map(|d| AccountDeviceDto::from_summary(d, &state.device_id))
                                .collect();
                            let Ok(Some(updated)) = update_existing_account_state(&data_dir, |s| {
                                for id in &verified_rev_ids {
                                    if !s.revoked_device_ids.contains(id) {
                                        s.revoked_device_ids.push(id.clone());
                                    }
                                }
                                s.max_revocation_seq = s.max_revocation_seq.max(verified_max_seq);
                                s.cached_devices = dtos.clone();
                            }) else {
                                stopped = true;
                                break;
                            };
                            state = updated;
                            if let Ok(ack_json) = serde_json::to_string(&SignalMessage::RevocationAck {
                                applied_seq: state.max_revocation_seq,
                            }) {
                                let _ = sink.send(Message::Text(ack_json.into())).await;
                            }
                            let _ = event_tx.send(json!({
                                "type": "snapshot",
                                "devices": dtos,
                                "maxRevocationSeq": state.max_revocation_seq,
                            }).to_string());
                            let _ = event_tx.send(json!({
                                "type": "connection_state",
                                "state": "connected",
                            }).to_string());
                        }
                        SignalMessage::DevicePresenceChanged { device_id, online, last_seen_at, sharing_enabled } => {
                            let Ok(Some(updated)) = update_existing_account_state(&data_dir, |s| {
                                for d in &mut s.cached_devices {
                                    if d.device_id == device_id {
                                        d.online = online;
                                        d.last_seen_at = last_seen_at;
                                        d.sharing_enabled = sharing_enabled;
                                    }
                                }
                            }) else {
                                stopped = true;
                                break;
                            };
                            state = updated;
                            let _ = event_tx.send(json!({
                                "type": "presence",
                                "deviceId": device_id,
                                "online": online,
                                "lastSeenAt": last_seen_at,
                                "sharingEnabled": sharing_enabled,
                            }).to_string());
                        }
                        SignalMessage::DeviceRenamed { device_id, display_name } => {
                            let Ok(Some(updated)) = update_existing_account_state(&data_dir, |s| {
                                for d in &mut s.cached_devices {
                                    if d.device_id == device_id {
                                        d.display_name = display_name.clone();
                                    }
                                }
                                if device_id == s.device_id {
                                    s.display_name = display_name.clone();
                                }
                            }) else {
                                stopped = true;
                                break;
                            };
                            state = updated;
                            let _ = event_tx.send(json!({
                                "type": "renamed",
                                "deviceId": device_id,
                                "displayName": display_name,
                            }).to_string());
                        }
                        SignalMessage::RevocationSync { events } => {
                            let mut newly_revoked = Vec::new();
                            let mut self_hit = false;
                            let mut max_seq = state.max_revocation_seq;
                            for ev in &events {
                                if ev.verify(&owner_pk).is_ok() {
                                    if ev.revoked_device_id == state.device_id {
                                        self_hit = true;
                                    }
                                    newly_revoked.push(ev.revoked_device_id.clone());
                                    max_seq = max_seq.max(ev.seq);
                                }
                            }
                            if self_hit {
                                let _ = crate::host_ipc::call_hostd_in_dir(&data_dir, json!({ "op": "unbind_account" }));
                                wipe_local_account_files(&data_dir);
                                #[cfg(target_os = "macos")]
                                if data_dir == crate::host_ipc::default_data_dir() {
                                    crate::mac_ffi::keychain_wipe_account();
                                }
                                let _ = event_tx.send(
                                    json!({ "type": "revoked_self", "reason": "device_revoked" }).to_string(),
                                );
                                revoked_self = true;
                                break;
                            }
                            if !newly_revoked.is_empty() {
                                let Ok(Some(updated)) = update_existing_account_state(&data_dir, |s| {
                                    for id in &newly_revoked {
                                        if !s.revoked_device_ids.contains(id) {
                                            s.revoked_device_ids.push(id.clone());
                                        }
                                    }
                                    s.max_revocation_seq = s.max_revocation_seq.max(max_seq);
                                    s.cached_devices.retain(|d| !newly_revoked.contains(&d.device_id));
                                }) else {
                                    stopped = true;
                                    break;
                                };
                                state = updated;
                                forget_unlock_secrets(&data_dir, &newly_revoked);
                                if let Ok(ack_json) = serde_json::to_string(&SignalMessage::RevocationAck {
                                    applied_seq: state.max_revocation_seq,
                                }) {
                                    let _ = sink.send(Message::Text(ack_json.into())).await;
                                }
                                let _ = event_tx.send(json!({
                                    "type": "revocation",
                                    "revokedDeviceIds": newly_revoked,
                                    "maxRevocationSeq": state.max_revocation_seq,
                                }).to_string());
                            }
                        }
                        SignalMessage::Error { code, .. } if code == "device_revoked" => {
                            let _ = crate::host_ipc::call_hostd_in_dir(&data_dir, json!({ "op": "unbind_account" }));
                            wipe_local_account_files(&data_dir);
                            #[cfg(target_os = "macos")]
                            if data_dir == crate::host_ipc::default_data_dir() {
                                crate::mac_ffi::keychain_wipe_account();
                            }
                            let _ = event_tx.send(
                                json!({ "type": "revoked_self", "reason": "device_revoked" }).to_string(),
                            );
                            revoked_self = true;
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
        if stopped || revoked_self || *stop_rx.borrow() {
            break;
        }
        let _ = event_tx
            .send(json!({ "type": "connection_state", "state": "reconnecting" }).to_string());
        tokio::select! {
            _ = wait_stream_stopped(&mut stop_rx) => break,
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHILD_DIR_ENV: &str = "OPENUU_TEST_ACCOUNT_STATE_CHILD_DIR";
    const CHILD_GO_ENV: &str = "OPENUU_TEST_ACCOUNT_STATE_CHILD_GO";
    const ROUNDS: usize = 40;

    fn sample_state() -> AccountStateDisk {
        AccountStateDisk {
            owner_id: "owner".to_string(),
            owner_short_id: "owner".to_string(),
            owner_pubkey_b64: String::new(),
            display_name: "test".to_string(),
            device_id: "device".to_string(),
            signal_url: "ws://127.0.0.1:1/".to_string(),
            cert_version: 1,
            device_cert_json: "{}".to_string(),
            sharing_enabled: false,
            can_be_controlled: false,
            host_pubkey_b64: None,
            max_revocation_seq: 0,
            cached_devices: Vec::new(),
            revoked_device_ids: Vec::new(),
        }
    }

    /// Bump the revocation sequence `rounds` times, one read-modify-write per
    /// round.
    fn bump_revocation_seq(data_dir: &Path, rounds: usize) {
        for _ in 0..rounds {
            update_existing_account_state(data_dir, |state| {
                state.max_revocation_seq += 1;
            })
            .unwrap();
        }
    }

    /// Two openuu processes that update the account state at the same time
    /// must not lose each other's revocation updates: the read-modify-write
    /// runs under a cross-process lock, so every increment survives.
    #[test]
    fn two_processes_do_not_lose_revocation_updates() {
        // Child mode: wait for the start signal, then bump the sequence.
        if let Ok(child_dir) = std::env::var(CHILD_DIR_ENV) {
            let go = std::env::var(CHILD_GO_ENV).unwrap();
            for _ in 0..600 {
                if Path::new(&go).exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            bump_revocation_seq(Path::new(&child_dir), ROUNDS);
            return;
        }

        let dir = std::env::temp_dir().join(format!(
            "openuu-account-state-race-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        save_account_state(&dir, &sample_state()).unwrap();

        let go_path = dir.join("go");
        let exe = std::env::current_exe().unwrap();
        let mut child = std::process::Command::new(exe)
            .arg("--exact")
            .arg("account_client::tests::two_processes_do_not_lose_revocation_updates")
            .env(CHILD_DIR_ENV, &dir)
            .env(CHILD_GO_ENV, &go_path)
            .spawn()
            .unwrap();
        // Release both processes at the same time.
        std::fs::write(&go_path, b"go").unwrap();

        bump_revocation_seq(&dir, ROUNDS);
        let status = child.wait().unwrap();
        assert!(status.success(), "the child process must succeed");

        let state = load_account_state(&dir).unwrap().unwrap();
        assert_eq!(
            state.max_revocation_seq,
            (ROUNDS as u64) * 2,
            "a concurrent update must not be lost"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A plain read of a data directory that does not exist must not create
    /// it, and must not create an account.
    #[test]
    fn reading_a_missing_account_does_not_create_it() {
        let dir = std::env::temp_dir().join(format!(
            "openuu-account-state-missing-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(load_account_state(&dir).unwrap().is_none());
        assert!(!dir.exists(), "a plain read must not create the data dir");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
