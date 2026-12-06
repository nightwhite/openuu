use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rsdesk_core::account::{DeviceCertificate, EncryptedMasterVault, OwnerId, RevocationEvent};
use rsdesk_core::protocol::DevicePlatform;
use rusqlite::{Connection, OptionalExtension as _, params};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountRecord {
    pub owner_id: String,
    pub owner_pubkey_b64: String,
    pub display_name: String,
    pub created_at: i64,
}

impl AccountRecord {
    pub fn owner_pubkey_bytes(&self) -> Result<[u8; 32]> {
        let raw = STANDARD.decode(&self.owner_pubkey_b64)?;
        let arr: [u8; 32] = raw
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid owner pubkey length"))?;
        Ok(arr)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasskeyRecord {
    pub cred_id_b64: String,
    pub owner_id: String,
    pub label: String,
    pub public_key_cose: Vec<u8>,
    pub sign_count: u32,
    pub supports_prf: bool,
    pub created_at: i64,
    pub last_used_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRecord {
    pub device_id: String,
    pub owner_id: String,
    pub display_name: String,
    pub platform: DevicePlatform,
    pub can_be_controlled: bool,
    pub can_control: bool,
    pub sharing_enabled: bool,
    pub host_pubkey_b64: Option<String>,
    pub cert_version: u32,
    pub device_cert_json: String,
    pub created_at: i64,
    pub last_seen_at: i64,
    pub revoked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevocationStartInfo {
    pub next_seq: u64,
    pub missing_events: Vec<RevocationEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevocationConflictError {
    pub next_seq: u64,
    pub missing_events: Vec<RevocationEvent>,
    pub message: String,
}

impl std::fmt::Display for RevocationConflictError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for RevocationConflictError {}

#[derive(Clone)]
pub struct SignalStorage {
    conn: Arc<Mutex<Connection>>,
}

fn platform_to_str(p: DevicePlatform) -> &'static str {
    match p {
        DevicePlatform::Ios => "ios",
        DevicePlatform::IpadOs => "ipad_os",
        DevicePlatform::Android => "android",
        DevicePlatform::MacOs => "mac_os",
    }
}

fn platform_from_str(s: &str) -> Result<DevicePlatform> {
    match s {
        "ios" => Ok(DevicePlatform::Ios),
        "ipad_os" => Ok(DevicePlatform::IpadOs),
        "android" => Ok(DevicePlatform::Android),
        "mac_os" => Ok(DevicePlatform::MacOs),
        other => bail!("invalid platform in signal db: {other}"),
    }
}

impl SignalStorage {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA foreign_keys = ON;
            CREATE TABLE IF NOT EXISTS accounts (
                owner_id TEXT PRIMARY KEY,
                owner_pubkey_b64 TEXT NOT NULL UNIQUE,
                display_name TEXT NOT NULL,
                created_at INT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS passkey_credentials (
                cred_id_b64 TEXT PRIMARY KEY,
                owner_id TEXT NOT NULL REFERENCES accounts(owner_id),
                label TEXT NOT NULL,
                public_key_cose BLOB NOT NULL,
                sign_count INT NOT NULL,
                supports_prf INT NOT NULL,
                created_at INT NOT NULL,
                last_used_at INT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS account_vault_wraps (
                owner_id TEXT NOT NULL,
                cred_id_b64 TEXT NOT NULL REFERENCES passkey_credentials(cred_id_b64) ON DELETE CASCADE,
                version INT NOT NULL,
                hkdf_salt_b64 TEXT NOT NULL,
                nonce_b64 TEXT NOT NULL,
                ciphertext_b64 TEXT NOT NULL,
                updated_at INT NOT NULL,
                PRIMARY KEY (owner_id, cred_id_b64)
            );
            CREATE TABLE IF NOT EXISTS devices (
                device_id TEXT PRIMARY KEY,
                owner_id TEXT NOT NULL REFERENCES accounts(owner_id),
                display_name TEXT NOT NULL,
                platform TEXT NOT NULL,
                can_be_controlled INT NOT NULL,
                can_control INT NOT NULL,
                sharing_enabled INT NOT NULL DEFAULT 0,
                host_pubkey_b64 TEXT,
                cert_version INT NOT NULL DEFAULT 1,
                device_cert_json TEXT NOT NULL,
                created_at INT NOT NULL,
                last_seen_at INT NOT NULL,
                revoked INT NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS revocations (
                owner_id TEXT NOT NULL REFERENCES accounts(owner_id),
                seq INT NOT NULL,
                revoked_device_id TEXT NOT NULL,
                revoked_at INT NOT NULL,
                event_json TEXT NOT NULL,
                PRIMARY KEY (owner_id, seq)
            );
            ",
        )?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn upsert_account(
        &self,
        owner_id: &OwnerId,
        owner_pubkey: &[u8; 32],
        display_name: &str,
        now_unix: i64,
    ) -> Result<AccountRecord> {
        let expected = OwnerId::from_owner_pubkey(owner_pubkey);
        if &expected != owner_id {
            bail!("owner_id does not match owner_pubkey");
        }
        let pubkey_b64 = STANDARD.encode(owner_pubkey);
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO accounts (owner_id, owner_pubkey_b64, display_name, created_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(owner_id) DO UPDATE SET display_name = excluded.display_name",
            params![owner_id.as_str(), pubkey_b64, display_name, now_unix],
        )?;
        drop(conn);
        self.get_account(owner_id)?
            .context("account disappeared after upsert")
    }

    pub fn get_account(&self, owner_id: &OwnerId) -> Result<Option<AccountRecord>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT owner_id, owner_pubkey_b64, display_name, created_at
             FROM accounts WHERE owner_id = ?1",
            params![owner_id.as_str()],
            |row| {
                Ok(AccountRecord {
                    owner_id: row.get(0)?,
                    owner_pubkey_b64: row.get(1)?,
                    display_name: row.get(2)?,
                    created_at: row.get(3)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn insert_passkey(&self, rec: &PasskeyRecord) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO passkey_credentials
             (cred_id_b64, owner_id, label, public_key_cose, sign_count, supports_prf, created_at, last_used_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                rec.cred_id_b64,
                rec.owner_id,
                rec.label,
                rec.public_key_cose,
                i64::from(rec.sign_count),
                i64::from(rec.supports_prf),
                rec.created_at,
                rec.last_used_at,
            ],
        )?;
        Ok(())
    }

    pub fn get_passkey(&self, cred_id_b64: &str) -> Result<Option<PasskeyRecord>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT cred_id_b64, owner_id, label, public_key_cose, sign_count, supports_prf, created_at, last_used_at
             FROM passkey_credentials WHERE cred_id_b64 = ?1",
            params![cred_id_b64],
            |row| {
                Ok(PasskeyRecord {
                    cred_id_b64: row.get(0)?,
                    owner_id: row.get(1)?,
                    label: row.get(2)?,
                    public_key_cose: row.get(3)?,
                    sign_count: row.get::<_, i64>(4)? as u32,
                    supports_prf: row.get::<_, i64>(5)? != 0,
                    created_at: row.get(6)?,
                    last_used_at: row.get(7)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn list_passkeys(&self, owner_id: &OwnerId) -> Result<Vec<PasskeyRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT cred_id_b64, owner_id, label, public_key_cose, sign_count, supports_prf, created_at, last_used_at
             FROM passkey_credentials WHERE owner_id = ?1 ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map(params![owner_id.as_str()], |row| {
            Ok(PasskeyRecord {
                cred_id_b64: row.get(0)?,
                owner_id: row.get(1)?,
                label: row.get(2)?,
                public_key_cose: row.get(3)?,
                sign_count: row.get::<_, i64>(4)? as u32,
                supports_prf: row.get::<_, i64>(5)? != 0,
                created_at: row.get(6)?,
                last_used_at: row.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn update_passkey_usage(
        &self,
        cred_id_b64: &str,
        sign_count: u32,
        last_used_at: i64,
        supports_prf: Option<bool>,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        if let Some(prf) = supports_prf {
            conn.execute(
                "UPDATE passkey_credentials SET sign_count = ?2, last_used_at = ?3, supports_prf = ?4 WHERE cred_id_b64 = ?1",
                params![cred_id_b64, i64::from(sign_count), last_used_at, i64::from(prf)],
            )?;
        } else {
            conn.execute(
                "UPDATE passkey_credentials SET sign_count = ?2, last_used_at = ?3 WHERE cred_id_b64 = ?1",
                params![cred_id_b64, i64::from(sign_count), last_used_at],
            )?;
        }
        Ok(())
    }

    pub fn delete_passkey(&self, owner_id: &OwnerId, cred_id_b64: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute(
            "DELETE FROM passkey_credentials WHERE owner_id = ?1 AND cred_id_b64 = ?2",
            params![owner_id.as_str(), cred_id_b64],
        )?;
        Ok(n > 0)
    }

    pub fn upsert_vault_wrap(
        &self,
        owner_id: &OwnerId,
        cred_id_b64: &str,
        vault: &EncryptedMasterVault,
        now_unix: i64,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO account_vault_wraps (owner_id, cred_id_b64, version, hkdf_salt_b64, nonce_b64, ciphertext_b64, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(owner_id, cred_id_b64) DO UPDATE SET
               version = excluded.version,
               hkdf_salt_b64 = excluded.hkdf_salt_b64,
               nonce_b64 = excluded.nonce_b64,
               ciphertext_b64 = excluded.ciphertext_b64,
               updated_at = excluded.updated_at",
            params![
                owner_id.as_str(),
                cred_id_b64,
                i64::from(vault.version),
                vault.hkdf_salt_b64,
                vault.nonce_b64,
                vault.ciphertext_b64,
                now_unix,
            ],
        )?;
        conn.execute(
            "UPDATE passkey_credentials SET supports_prf = 1 WHERE cred_id_b64 = ?1 AND owner_id = ?2",
            params![cred_id_b64, owner_id.as_str()],
        )?;
        Ok(())
    }

    pub fn get_vault_wrap(
        &self,
        owner_id: &OwnerId,
        cred_id_b64: &str,
    ) -> Result<Option<EncryptedMasterVault>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT version, hkdf_salt_b64, nonce_b64, ciphertext_b64
             FROM account_vault_wraps WHERE owner_id = ?1 AND cred_id_b64 = ?2",
            params![owner_id.as_str(), cred_id_b64],
            |row| {
                Ok(EncryptedMasterVault {
                    version: row.get::<_, i64>(0)? as u8,
                    hkdf_salt_b64: row.get(1)?,
                    nonce_b64: row.get(2)?,
                    ciphertext_b64: row.get(3)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn enroll_device(
        &self,
        owner_id: &OwnerId,
        display_name: &str,
        cert: &DeviceCertificate,
        now_unix: i64,
    ) -> Result<DeviceRecord> {
        let trimmed_name = display_name.trim();
        let char_len = trimmed_name.chars().count();
        if !(1..=40).contains(&char_len) {
            bail!("device display_name must be 1..=40 characters");
        }
        let account = self
            .get_account(owner_id)?
            .context("unknown account owner_id")?;
        let owner_pk = account.owner_pubkey_bytes()?;
        cert.verify(&owner_pk)
            .map_err(|e| anyhow::anyhow!("invalid device certificate: {e}"))?;
        let cert_json = serde_json::to_string(cert)?;

        let conn = self.conn.lock().unwrap();
        let is_revoked_in_log: bool = conn
            .query_row(
                "SELECT 1 FROM revocations WHERE owner_id = ?1 AND revoked_device_id = ?2 LIMIT 1",
                params![owner_id.as_str(), cert.device_id],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if is_revoked_in_log {
            bail!("device_revoked: cannot re-enroll revoked device_id");
        }

        let existing: Option<(String, u32, bool, String)> = conn
            .query_row(
                "SELECT owner_id, cert_version, revoked, device_cert_json FROM devices WHERE device_id = ?1",
                params![cert.device_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get::<_, i64>(1)? as u32,
                        row.get::<_, i64>(2)? != 0,
                        row.get(3)?,
                    ))
                },
            )
            .optional()?;

        if let Some((existing_owner, existing_ver, revoked, existing_cert_json)) = existing {
            if existing_owner != owner_id.as_str() {
                bail!("device_id belongs to another account");
            }
            if revoked {
                bail!("device_revoked: cannot update revoked device");
            }
            if cert.cert_version < existing_ver
                || (cert.cert_version == existing_ver && cert_json != existing_cert_json)
            {
                bail!(
                    "cert_version must strictly increase (got {}, existing {})",
                    cert.cert_version,
                    existing_ver
                );
            }
            conn.execute(
                "UPDATE devices SET
                   display_name = ?2,
                   platform = ?3,
                   can_be_controlled = ?4,
                   can_control = ?5,
                   sharing_enabled = CASE WHEN ?4 = 0 THEN 0 ELSE sharing_enabled END,
                   host_pubkey_b64 = ?6,
                   cert_version = ?7,
                   device_cert_json = ?8,
                   last_seen_at = ?9
                 WHERE device_id = ?1",
                params![
                    cert.device_id,
                    trimmed_name,
                    platform_to_str(cert.platform),
                    i64::from(cert.capabilities.can_be_controlled),
                    i64::from(cert.capabilities.can_control),
                    cert.host_pubkey_b64,
                    i64::from(cert.cert_version),
                    cert_json,
                    now_unix,
                ],
            )?;
        } else {
            let initial_sharing = i64::from(cert.capabilities.can_be_controlled);
            conn.execute(
                "INSERT INTO devices
                 (device_id, owner_id, display_name, platform, can_be_controlled, can_control, sharing_enabled, host_pubkey_b64, cert_version, device_cert_json, created_at, last_seen_at, revoked)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11, 0)",
                params![
                    cert.device_id,
                    owner_id.as_str(),
                    trimmed_name,
                    platform_to_str(cert.platform),
                    i64::from(cert.capabilities.can_be_controlled),
                    i64::from(cert.capabilities.can_control),
                    initial_sharing,
                    cert.host_pubkey_b64,
                    i64::from(cert.cert_version),
                    cert_json,
                    now_unix,
                ],
            )?;
        }
        drop(conn);
        self.get_device(&cert.device_id)?
            .context("device disappeared after enroll")
    }

    pub fn get_device(&self, device_id: &str) -> Result<Option<DeviceRecord>> {
        let conn = self.conn.lock().unwrap();
        let row_opt = conn
            .query_row(
                "SELECT device_id, owner_id, display_name, platform, can_be_controlled, can_control, sharing_enabled, host_pubkey_b64, cert_version, device_cert_json, created_at, last_seen_at, revoked
                 FROM devices WHERE device_id = ?1",
                params![device_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)? != 0,
                        row.get::<_, i64>(5)? != 0,
                        row.get::<_, i64>(6)? != 0,
                        row.get::<_, Option<String>>(7)?,
                        row.get::<_, i64>(8)? as u32,
                        row.get::<_, String>(9)?,
                        row.get::<_, i64>(10)?,
                        row.get::<_, i64>(11)?,
                        row.get::<_, i64>(12)? != 0,
                    ))
                },
            )
            .optional()?;
        match row_opt {
            None => Ok(None),
            Some((
                device_id,
                owner_id,
                display_name,
                platform_s,
                can_be_controlled,
                can_control,
                sharing_enabled,
                host_pubkey_b64,
                cert_version,
                device_cert_json,
                created_at,
                last_seen_at,
                revoked,
            )) => Ok(Some(DeviceRecord {
                device_id,
                owner_id,
                display_name,
                platform: platform_from_str(&platform_s)?,
                can_be_controlled,
                can_control,
                sharing_enabled,
                host_pubkey_b64,
                cert_version,
                device_cert_json,
                created_at,
                last_seen_at,
                revoked,
            })),
        }
    }

    pub fn list_devices(
        &self,
        owner_id: &OwnerId,
        include_revoked: bool,
    ) -> Result<Vec<DeviceRecord>> {
        let conn = self.conn.lock().unwrap();
        let sql = if include_revoked {
            "SELECT device_id, owner_id, display_name, platform, can_be_controlled, can_control, sharing_enabled, host_pubkey_b64, cert_version, device_cert_json, created_at, last_seen_at, revoked
             FROM devices WHERE owner_id = ?1 ORDER BY last_seen_at DESC, created_at ASC"
        } else {
            "SELECT device_id, owner_id, display_name, platform, can_be_controlled, can_control, sharing_enabled, host_pubkey_b64, cert_version, device_cert_json, created_at, last_seen_at, revoked
             FROM devices WHERE owner_id = ?1 AND revoked = 0 ORDER BY last_seen_at DESC, created_at ASC"
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(params![owner_id.as_str()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)? != 0,
                row.get::<_, i64>(5)? != 0,
                row.get::<_, i64>(6)? != 0,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, i64>(8)? as u32,
                row.get::<_, String>(9)?,
                row.get::<_, i64>(10)?,
                row.get::<_, i64>(11)?,
                row.get::<_, i64>(12)? != 0,
            ))
        })?;
        let mut out = Vec::new();
        for item in rows {
            let (
                device_id,
                owner_id,
                display_name,
                platform_s,
                can_be_controlled,
                can_control,
                sharing_enabled,
                host_pubkey_b64,
                cert_version,
                device_cert_json,
                created_at,
                last_seen_at,
                revoked,
            ) = item?;
            out.push(DeviceRecord {
                device_id,
                owner_id,
                display_name,
                platform: platform_from_str(&platform_s)?,
                can_be_controlled,
                can_control,
                sharing_enabled,
                host_pubkey_b64,
                cert_version,
                device_cert_json,
                created_at,
                last_seen_at,
                revoked,
            });
        }
        Ok(out)
    }

    pub fn update_device_meta(
        &self,
        owner_id: &OwnerId,
        device_id: &str,
        display_name: Option<&str>,
        sharing_enabled: Option<bool>,
    ) -> Result<Option<DeviceRecord>> {
        if let Some(name) = display_name {
            let trimmed = name.trim();
            let count = trimmed.chars().count();
            if !(1..=40).contains(&count) {
                bail!("device display_name must be 1..=40 characters");
            }
            let conn = self.conn.lock().unwrap();
            conn.execute(
                "UPDATE devices SET display_name = ?3 WHERE owner_id = ?1 AND device_id = ?2 AND revoked = 0",
                params![owner_id.as_str(), device_id, trimmed],
            )?;
        }
        if let Some(sharing) = sharing_enabled {
            let conn = self.conn.lock().unwrap();
            conn.execute(
                "UPDATE devices SET sharing_enabled = ?3 WHERE owner_id = ?1 AND device_id = ?2 AND revoked = 0",
                params![owner_id.as_str(), device_id, i64::from(sharing)],
            )?;
        }
        let rec = self.get_device(device_id)?;
        Ok(rec.filter(|d| d.owner_id == owner_id.as_str() && !d.revoked))
    }

    pub fn touch_device_seen(&self, device_id: &str, now_unix: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE devices SET last_seen_at = ?2 WHERE device_id = ?1",
            params![device_id, now_unix],
        )?;
        Ok(())
    }

    pub fn max_revocation_seq(&self, owner_id: &OwnerId) -> Result<u64> {
        let conn = self.conn.lock().unwrap();
        let max_seq: i64 = conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM revocations WHERE owner_id = ?1",
            params![owner_id.as_str()],
            |row| row.get(0),
        )?;
        Ok(max_seq.max(0) as u64)
    }

    pub fn list_revocations_since(
        &self,
        owner_id: &OwnerId,
        since_seq: u64,
    ) -> Result<Vec<RevocationEvent>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT event_json FROM revocations WHERE owner_id = ?1 AND seq > ?2 ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![owner_id.as_str(), since_seq as i64], |row| {
            row.get::<_, String>(0)
        })?;
        let mut out = Vec::new();
        for row in rows {
            let ev: RevocationEvent = serde_json::from_str(&row?)?;
            out.push(ev);
        }
        Ok(out)
    }

    pub fn start_revocation(
        &self,
        owner_id: &OwnerId,
        known_seq: u64,
    ) -> Result<RevocationStartInfo> {
        let max_seq = self.max_revocation_seq(owner_id)?;
        let missing_events = self.list_revocations_since(owner_id, known_seq)?;
        Ok(RevocationStartInfo {
            next_seq: max_seq + 1,
            missing_events,
        })
    }

    pub fn finish_revocation(
        &self,
        owner_id: &OwnerId,
        event: &RevocationEvent,
    ) -> std::result::Result<(), RevocationConflictError> {
        let account = self
            .get_account(owner_id)
            .map_err(|e| RevocationConflictError {
                next_seq: 1,
                missing_events: Vec::new(),
                message: e.to_string(),
            })?
            .ok_or_else(|| RevocationConflictError {
                next_seq: 1,
                missing_events: Vec::new(),
                message: "unknown account".into(),
            })?;
        let owner_pk = account
            .owner_pubkey_bytes()
            .map_err(|e| RevocationConflictError {
                next_seq: 1,
                missing_events: Vec::new(),
                message: e.to_string(),
            })?;
        event
            .verify(&owner_pk)
            .map_err(|e| RevocationConflictError {
                next_seq: self.max_revocation_seq(owner_id).unwrap_or(0) + 1,
                missing_events: Vec::new(),
                message: format!("invalid revocation signature: {e}"),
            })?;

        let event_json = serde_json::to_string(event).map_err(|e| RevocationConflictError {
            next_seq: 1,
            missing_events: Vec::new(),
            message: e.to_string(),
        })?;

        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| RevocationConflictError {
                next_seq: 1,
                missing_events: Vec::new(),
                message: e.to_string(),
            })?;
        let current_max: u64 = tx
            .query_row(
                "SELECT COALESCE(MAX(seq), 0) FROM revocations WHERE owner_id = ?1",
                params![owner_id.as_str()],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|e| RevocationConflictError {
                next_seq: 1,
                missing_events: Vec::new(),
                message: e.to_string(),
            })?
            .max(0) as u64;

        let expected_seq = current_max + 1;
        if event.seq != expected_seq {
            let since = event.seq.saturating_sub(1);
            let mut stmt = tx
                .prepare("SELECT event_json FROM revocations WHERE owner_id = ?1 AND seq > ?2 ORDER BY seq ASC")
                .map_err(|e| RevocationConflictError {
                    next_seq: expected_seq,
                    missing_events: Vec::new(),
                    message: e.to_string(),
                })?;
            let missing_events = stmt
                .query_map(params![owner_id.as_str(), since as i64], |r| {
                    r.get::<_, String>(0)
                })
                .ok()
                .map(|rows| {
                    rows.filter_map(|r| r.ok())
                        .filter_map(|s| serde_json::from_str::<RevocationEvent>(&s).ok())
                        .collect()
                })
                .unwrap_or_default();
            return Err(RevocationConflictError {
                next_seq: expected_seq,
                missing_events,
                message: format!(
                    "revocation sequence conflict: expected {expected_seq}, got {}",
                    event.seq
                ),
            });
        }

        tx.execute(
            "INSERT INTO revocations (owner_id, seq, revoked_device_id, revoked_at, event_json)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                owner_id.as_str(),
                event.seq as i64,
                event.revoked_device_id,
                event.revoked_at_unix,
                event_json,
            ],
        )
        .map_err(|e| RevocationConflictError {
            next_seq: expected_seq,
            missing_events: Vec::new(),
            message: e.to_string(),
        })?;
        tx.execute(
            "UPDATE devices SET revoked = 1 WHERE owner_id = ?1 AND device_id = ?2",
            params![owner_id.as_str(), event.revoked_device_id],
        )
        .map_err(|e| RevocationConflictError {
            next_seq: expected_seq,
            missing_events: Vec::new(),
            message: e.to_string(),
        })?;
        tx.commit().map_err(|e| RevocationConflictError {
            next_seq: expected_seq,
            missing_events: Vec::new(),
            message: e.to_string(),
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsdesk_core::account::{DeviceCapabilities, DeviceCertParams};
    use rsdesk_core::auth::{DeviceSubkeyVerifyingKey, MasterIdentity};

    fn make_mac_cert(
        owner: &MasterIdentity,
        device_id: &str,
        cert_version: u32,
        host_pk: Option<[u8; 32]>,
    ) -> DeviceCertificate {
        DeviceCertificate::sign(
            owner,
            DeviceCertParams {
                cert_version,
                device_id: device_id.into(),
                device_pubkey: DeviceSubkeyVerifyingKey::Ed25519([3u8; 32]),
                host_pubkey_b64: host_pk.map(|k| STANDARD.encode(k)),
                platform: DevicePlatform::MacOs,
                capabilities: DeviceCapabilities {
                    can_be_controlled: host_pk.is_some(),
                    can_control: true,
                },
                issued_at_unix: 1_733_280_000 + i64::from(cert_version),
            },
        )
    }

    #[test]
    fn storage_enforces_monotonic_cert_version_blocks_revoked_reenroll_and_cas_revocation_seq() {
        let store = SignalStorage::open_in_memory().unwrap();
        let owner = MasterIdentity::generate();
        let owner_id = OwnerId::from_owner_pubkey(&owner.public_key_bytes());
        store
            .upsert_account(&owner_id, &owner.public_key_bytes(), "我的账户", 100)
            .unwrap();

        let cert_v1 = make_mac_cert(&owner, "dev_mac", 1, None);
        store
            .enroll_device(&owner_id, "MacBook", &cert_v1, 100)
            .unwrap();
        let cert_v2 = make_mac_cert(&owner, "dev_mac", 2, Some([7u8; 32]));
        store
            .enroll_device(&owner_id, "MacBook", &cert_v2, 105)
            .unwrap();
        assert!(
            store
                .enroll_device(&owner_id, "MacBook", &cert_v1, 106)
                .is_err()
        );

        let start_a = store.start_revocation(&owner_id, 0).unwrap();
        let start_b = store.start_revocation(&owner_id, 0).unwrap();
        assert_eq!(start_a.next_seq, 1);
        assert_eq!(start_b.next_seq, 1);

        let ev_a = RevocationEvent::sign(&owner, 1, "dev_mac".into(), 110);
        let ev_b = RevocationEvent::sign(&owner, 1, "dev_phone".into(), 111);
        store.finish_revocation(&owner_id, &ev_a).unwrap();
        let conflict = store.finish_revocation(&owner_id, &ev_b).unwrap_err();
        assert_eq!(conflict.next_seq, 2);
        assert_eq!(conflict.missing_events, vec![ev_a]);

        let cert_v3 = make_mac_cert(&owner, "dev_mac", 3, Some([7u8; 32]));
        assert!(
            store
                .enroll_device(&owner_id, "MacBook", &cert_v3, 120)
                .is_err()
        );
    }

    #[test]
    fn storage_rejects_same_cert_version_with_different_payload_but_allows_identical_replay() {
        let store = SignalStorage::open_in_memory().unwrap();
        let owner = MasterIdentity::generate();
        let owner_id = OwnerId::from_owner_pubkey(&owner.public_key_bytes());
        store
            .upsert_account(&owner_id, &owner.public_key_bytes(), "我的账户", 100)
            .unwrap();

        let cert_v2 = make_mac_cert(&owner, "dev_mac", 2, Some([7u8; 32]));
        store
            .enroll_device(&owner_id, "MacBook", &cert_v2, 100)
            .unwrap();

        // Identical byte-for-byte replay of cert_v2 is idempotent and allowed
        store
            .enroll_device(&owner_id, "MacBook", &cert_v2, 101)
            .unwrap();

        // Different cert payload claiming the same cert_version=2 (downgrade attack) must be rejected
        let cert_v2_downgraded = make_mac_cert(&owner, "dev_mac", 2, None);
        assert!(
            store
                .enroll_device(&owner_id, "MacBook", &cert_v2_downgraded, 102)
                .is_err()
        );
    }
}
