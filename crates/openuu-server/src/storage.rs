use anyhow::{Context as _, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, Utc};
use openuu_core::account::{DeviceCertificate, EncryptedMasterVault, OwnerId, RevocationEvent};
use openuu_core::protocol::DevicePlatform;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, Transaction};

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

/// PostgreSQL-backed storage for the signal server.
///
/// Concurrency model: the SQLite version serialized every storage operation on a
/// single-connection mutex. PostgreSQL is a multi-writer engine, so the invariants
/// that depended on that global serialization are re-established per account:
/// `enroll_device` and `finish_revocation` both open a transaction whose first
/// statement is `SELECT ... FROM accounts WHERE owner_id = $1 FOR UPDATE`. That
/// row lock serializes all enroll/revoke operations for one account (and no others),
/// which is exactly the granularity the revocation-seq CAS and cert-version monotonicity
/// rules need. All other statements are single atomic statements that need no extra
/// ordering.
#[derive(Clone)]
pub struct SignalStorage {
    pool: PgPool,
}

fn platform_to_str(p: DevicePlatform) -> &'static str {
    match p {
        DevicePlatform::Ios => "ios",
        DevicePlatform::IpadOs => "ipad_os",
        DevicePlatform::Android => "android",
        DevicePlatform::MacOs => "mac_os",
        DevicePlatform::Windows => "windows",
    }
}

fn platform_from_str(s: &str) -> Result<DevicePlatform> {
    match s {
        "ios" => Ok(DevicePlatform::Ios),
        "ipad_os" => Ok(DevicePlatform::IpadOs),
        "android" => Ok(DevicePlatform::Android),
        "mac_os" => Ok(DevicePlatform::MacOs),
        "windows" => Ok(DevicePlatform::Windows),
        other => bail!("invalid platform in signal db: {other}"),
    }
}

fn unix_to_ts(unix: i64) -> Result<DateTime<Utc>> {
    DateTime::from_timestamp(unix, 0).context("unix timestamp out of range for timestamptz")
}

fn ts_to_unix(ts: DateTime<Utc>) -> i64 {
    ts.timestamp()
}

type DeviceRow = (
    String,
    String,
    String,
    String,
    bool,
    bool,
    bool,
    Option<String>,
    i64,
    String,
    DateTime<Utc>,
    DateTime<Utc>,
    bool,
);

const DEVICE_COLS: &str = "device_id, owner_id, display_name, platform, can_be_controlled, can_control, sharing_enabled, host_pubkey_b64, cert_version, device_cert_json, created_at, last_seen_at, revoked";

fn device_row_to_record(row: DeviceRow) -> Result<DeviceRecord> {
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
    ) = row;
    Ok(DeviceRecord {
        device_id,
        owner_id,
        display_name,
        platform: platform_from_str(&platform_s)?,
        can_be_controlled,
        can_control,
        sharing_enabled,
        host_pubkey_b64,
        cert_version: u32::try_from(cert_version).context("cert_version out of u32 range")?,
        device_cert_json,
        created_at: ts_to_unix(created_at),
        last_seen_at: ts_to_unix(last_seen_at),
        revoked,
    })
}

type PasskeyRow = (
    String,
    String,
    String,
    Vec<u8>,
    i64,
    bool,
    DateTime<Utc>,
    DateTime<Utc>,
);

const PASSKEY_COLS: &str = "cred_id_b64, owner_id, label, public_key_cose, sign_count, supports_prf, created_at, last_used_at";

fn passkey_row_to_record(row: PasskeyRow) -> Result<PasskeyRecord> {
    let (
        cred_id_b64,
        owner_id,
        label,
        public_key_cose,
        sign_count,
        supports_prf,
        created_at,
        last_used_at,
    ) = row;
    Ok(PasskeyRecord {
        cred_id_b64,
        owner_id,
        label,
        public_key_cose,
        sign_count: u32::try_from(sign_count).context("sign_count out of u32 range")?,
        supports_prf,
        created_at: ts_to_unix(created_at),
        last_used_at: ts_to_unix(last_used_at),
    })
}

impl SignalStorage {
    /// Connect to PostgreSQL and apply any pending schema migrations.
    ///
    /// Schema management uses sqlx's embedded migration runner rather than
    /// `CREATE TABLE IF NOT EXISTS` at startup: migrations are versioned and
    /// checksummed, so schema drift in a deployed database fails loudly at boot
    /// instead of surfacing as query errors, and future schema evolution has a
    /// defined forward path. Test databases are created empty, so the migration
    /// runner doubles as the test schema bootstrap.
    pub async fn connect(database_url: &str) -> Result<Self> {
        let pool = PgPool::connect(database_url)
            .await
            .context("failed to connect to PostgreSQL; check OPENUU_DATABASE_URL")?;
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .context("failed to run signal schema migrations")?;
        Ok(Self { pool })
    }

    pub async fn upsert_account(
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
        sqlx::query(
            "INSERT INTO accounts (owner_id, owner_pubkey_b64, display_name, created_at)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT(owner_id) DO UPDATE SET display_name = excluded.display_name",
        )
        .bind(owner_id.as_str())
        .bind(&pubkey_b64)
        .bind(display_name)
        .bind(unix_to_ts(now_unix)?)
        .execute(&self.pool)
        .await?;
        self.get_account(owner_id)
            .await?
            .context("account disappeared after upsert")
    }

    pub async fn get_account(&self, owner_id: &OwnerId) -> Result<Option<AccountRecord>> {
        let row: Option<(String, String, String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT owner_id, owner_pubkey_b64, display_name, created_at
             FROM accounts WHERE owner_id = $1",
        )
        .bind(owner_id.as_str())
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(
            |(owner_id, owner_pubkey_b64, display_name, created_at)| AccountRecord {
                owner_id,
                owner_pubkey_b64,
                display_name,
                created_at: ts_to_unix(created_at),
            },
        ))
    }

    /// Look an account up by its owner public key. This is the correct way to
    /// resolve accounts whose owner id may have been derived with either the
    /// frozen or the renamed domain: the public key is spelling-independent
    /// and carries a UNIQUE constraint, so one query covers both derivations.
    pub async fn get_account_by_pubkey(
        &self,
        owner_pubkey: &[u8; 32],
    ) -> Result<Option<AccountRecord>> {
        let pubkey_b64 = STANDARD.encode(owner_pubkey);
        let row: Option<(String, String, String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT owner_id, owner_pubkey_b64, display_name, created_at
             FROM accounts WHERE owner_pubkey_b64 = $1",
        )
        .bind(&pubkey_b64)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(
            |(owner_id, owner_pubkey_b64, display_name, created_at)| AccountRecord {
                owner_id,
                owner_pubkey_b64,
                display_name,
                created_at: ts_to_unix(created_at),
            },
        ))
    }

    pub async fn insert_passkey(&self, rec: &PasskeyRecord) -> Result<()> {
        sqlx::query(
            "INSERT INTO passkey_credentials
             (cred_id_b64, owner_id, label, public_key_cose, sign_count, supports_prf, created_at, last_used_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(&rec.cred_id_b64)
        .bind(&rec.owner_id)
        .bind(&rec.label)
        .bind(&rec.public_key_cose)
        .bind(i64::from(rec.sign_count))
        .bind(rec.supports_prf)
        .bind(unix_to_ts(rec.created_at)?)
        .bind(unix_to_ts(rec.last_used_at)?)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn get_passkey(&self, cred_id_b64: &str) -> Result<Option<PasskeyRecord>> {
        let row: Option<PasskeyRow> = sqlx::query_as(&format!(
            "SELECT {PASSKEY_COLS} FROM passkey_credentials WHERE cred_id_b64 = $1"
        ))
        .bind(cred_id_b64)
        .fetch_optional(&self.pool)
        .await?;
        row.map(passkey_row_to_record).transpose()
    }

    pub async fn list_passkeys(&self, owner_id: &OwnerId) -> Result<Vec<PasskeyRecord>> {
        let rows: Vec<PasskeyRow> = sqlx::query_as(
            &format!("SELECT {PASSKEY_COLS} FROM passkey_credentials WHERE owner_id = $1 ORDER BY created_at ASC"),
        )
        .bind(owner_id.as_str())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(passkey_row_to_record).collect()
    }

    pub async fn update_passkey_usage(
        &self,
        cred_id_b64: &str,
        sign_count: u32,
        last_used_at: i64,
        supports_prf: Option<bool>,
    ) -> Result<bool> {
        // Recheck the counter atomically: another login may have advanced it
        // since the assertion was verified. Counterless authenticators return 0.
        let result = sqlx::query(
            "UPDATE passkey_credentials
             SET sign_count = CASE WHEN $2 = 0 THEN sign_count ELSE $2 END,
                 last_used_at = $3,
                 supports_prf = COALESCE($4, supports_prf)
             WHERE cred_id_b64 = $1 AND ($2 = 0 OR sign_count = 0 OR $2 > sign_count)",
        )
        .bind(cred_id_b64)
        .bind(i64::from(sign_count))
        .bind(unix_to_ts(last_used_at)?)
        .bind(supports_prf)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn delete_passkey(&self, owner_id: &OwnerId, cred_id_b64: &str) -> Result<bool> {
        let res =
            sqlx::query("DELETE FROM passkey_credentials WHERE owner_id = $1 AND cred_id_b64 = $2")
                .bind(owner_id.as_str())
                .bind(cred_id_b64)
                .execute(&self.pool)
                .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn upsert_vault_wrap(
        &self,
        owner_id: &OwnerId,
        cred_id_b64: &str,
        vault: &EncryptedMasterVault,
        now_unix: i64,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO account_vault_wraps (owner_id, cred_id_b64, version, hkdf_salt_b64, nonce_b64, ciphertext_b64, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT(owner_id, cred_id_b64) DO UPDATE SET
               version = excluded.version,
               hkdf_salt_b64 = excluded.hkdf_salt_b64,
               nonce_b64 = excluded.nonce_b64,
               ciphertext_b64 = excluded.ciphertext_b64,
               updated_at = excluded.updated_at",
        )
        .bind(owner_id.as_str())
        .bind(cred_id_b64)
        .bind(i64::from(vault.version))
        .bind(&vault.hkdf_salt_b64)
        .bind(&vault.nonce_b64)
        .bind(&vault.ciphertext_b64)
        .bind(unix_to_ts(now_unix)?)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE passkey_credentials SET supports_prf = TRUE WHERE cred_id_b64 = $1 AND owner_id = $2",
        )
        .bind(cred_id_b64)
        .bind(owner_id.as_str())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn get_vault_wrap(
        &self,
        owner_id: &OwnerId,
        cred_id_b64: &str,
    ) -> Result<Option<EncryptedMasterVault>> {
        let row: Option<(i64, String, String, String)> = sqlx::query_as(
            "SELECT version, hkdf_salt_b64, nonce_b64, ciphertext_b64
             FROM account_vault_wraps WHERE owner_id = $1 AND cred_id_b64 = $2",
        )
        .bind(owner_id.as_str())
        .bind(cred_id_b64)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|(version, hkdf_salt_b64, nonce_b64, ciphertext_b64)| {
            Ok(EncryptedMasterVault {
                version: u8::try_from(version).context("vault wrap version out of u8 range")?,
                hkdf_salt_b64,
                nonce_b64,
                ciphertext_b64,
            })
        })
        .transpose()
    }

    /// Lock the account row for the duration of `tx`, serializing enroll/revoke
    /// operations for this owner. Returns the account row.
    async fn lock_account_for_update<'t>(
        tx: &mut Transaction<'t, Postgres>,
        owner_id: &OwnerId,
    ) -> Result<(String, String, String, DateTime<Utc>)> {
        let row: Option<(String, String, String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT owner_id, owner_pubkey_b64, display_name, created_at
             FROM accounts WHERE owner_id = $1 FOR UPDATE",
        )
        .bind(owner_id.as_str())
        .fetch_optional(&mut **tx)
        .await?;
        row.context("unknown account owner_id")
    }

    pub async fn enroll_device(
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

        // One transaction holding the account row lock from first read to commit:
        // re-establishes the SQLite-era serialization of enroll vs revoke per owner.
        let mut tx = self.pool.begin().await?;
        let account_row = Self::lock_account_for_update(&mut tx, owner_id).await?;
        let owner_pk = {
            let raw = STANDARD.decode(&account_row.1)?;
            let arr: [u8; 32] = raw
                .try_into()
                .map_err(|_| anyhow::anyhow!("invalid owner pubkey length"))?;
            arr
        };
        cert.verify(&owner_pk)
            .map_err(|e| anyhow::anyhow!("invalid device certificate: {e}"))?;
        let cert_json = serde_json::to_string(cert)?;

        let is_revoked_in_log: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM revocations WHERE owner_id = $1 AND revoked_device_id = $2)",
        )
        .bind(owner_id.as_str())
        .bind(&cert.device_id)
        .fetch_one(&mut *tx)
        .await?;
        if is_revoked_in_log {
            bail!("device_revoked: cannot re-enroll revoked device_id");
        }

        let existing: Option<(String, i64, bool, String)> = sqlx::query_as(
            "SELECT owner_id, cert_version, revoked, device_cert_json FROM devices WHERE device_id = $1",
        )
        .bind(&cert.device_id)
        .fetch_optional(&mut *tx)
        .await?;

        if let Some((existing_owner, existing_ver, revoked, existing_cert_json)) = existing {
            if existing_owner != owner_id.as_str() {
                bail!("device_id belongs to another account");
            }
            if revoked {
                bail!("device_revoked: cannot update revoked device");
            }
            if cert.cert_version < existing_ver as u32
                || (cert.cert_version == existing_ver as u32 && cert_json != existing_cert_json)
            {
                bail!(
                    "cert_version must strictly increase (got {}, existing {})",
                    cert.cert_version,
                    existing_ver
                );
            }
            sqlx::query(
                "UPDATE devices SET
                   display_name = $2,
                   platform = $3,
                   can_be_controlled = $4,
                   can_control = $5,
                   sharing_enabled = CASE WHEN NOT $4 THEN FALSE ELSE sharing_enabled END,
                   host_pubkey_b64 = $6,
                   cert_version = $7,
                   device_cert_json = $8,
                   last_seen_at = $9
                 WHERE device_id = $1",
            )
            .bind(&cert.device_id)
            .bind(trimmed_name)
            .bind(platform_to_str(cert.platform))
            .bind(cert.capabilities.can_be_controlled)
            .bind(cert.capabilities.can_control)
            .bind(&cert.host_pubkey_b64)
            .bind(i64::from(cert.cert_version))
            .bind(&cert_json)
            .bind(unix_to_ts(now_unix)?)
            .execute(&mut *tx)
            .await?;
        } else {
            let initial_sharing = cert.capabilities.can_be_controlled;
            let inserted = sqlx::query(
                "INSERT INTO devices
                 (device_id, owner_id, display_name, platform, can_be_controlled, can_control, sharing_enabled, host_pubkey_b64, cert_version, device_cert_json, created_at, last_seen_at, revoked)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $11, FALSE)
                 ON CONFLICT (device_id) DO NOTHING",
            )
            .bind(&cert.device_id)
            .bind(owner_id.as_str())
            .bind(trimmed_name)
            .bind(platform_to_str(cert.platform))
            .bind(cert.capabilities.can_be_controlled)
            .bind(cert.capabilities.can_control)
            .bind(initial_sharing)
            .bind(&cert.host_pubkey_b64)
            .bind(i64::from(cert.cert_version))
            .bind(&cert_json)
            .bind(unix_to_ts(now_unix)?)
            .execute(&mut *tx)
            .await?;
            if inserted.rows_affected() == 0 {
                bail!("device_id belongs to another account");
            }
        }

        // Read the final row inside the same transaction so the returned record is
        // exactly what was committed (and the conflict checks above cannot be
        // invalidated by a concurrent writer before commit).
        let row: DeviceRow = sqlx::query_as(&format!(
            "SELECT {DEVICE_COLS} FROM devices WHERE device_id = $1"
        ))
        .bind(&cert.device_id)
        .fetch_optional(&mut *tx)
        .await?
        .context("device disappeared after enroll")?;
        let rec = device_row_to_record(row)?;
        tx.commit().await?;
        Ok(rec)
    }

    pub async fn get_device(&self, device_id: &str) -> Result<Option<DeviceRecord>> {
        let row: Option<DeviceRow> = sqlx::query_as(&format!(
            "SELECT {DEVICE_COLS} FROM devices WHERE device_id = $1"
        ))
        .bind(device_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(device_row_to_record).transpose()
    }

    pub async fn list_devices(
        &self,
        owner_id: &OwnerId,
        include_revoked: bool,
    ) -> Result<Vec<DeviceRecord>> {
        let sql = if include_revoked {
            format!(
                "SELECT {DEVICE_COLS} FROM devices WHERE owner_id = $1 ORDER BY last_seen_at DESC, created_at ASC"
            )
        } else {
            format!(
                "SELECT {DEVICE_COLS} FROM devices WHERE owner_id = $1 AND revoked = FALSE ORDER BY last_seen_at DESC, created_at ASC"
            )
        };
        let rows: Vec<DeviceRow> = sqlx::query_as(&sql)
            .bind(owner_id.as_str())
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter().map(device_row_to_record).collect()
    }

    pub async fn update_device_meta(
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
            sqlx::query(
                "UPDATE devices SET display_name = $3 WHERE owner_id = $1 AND device_id = $2 AND revoked = FALSE",
            )
            .bind(owner_id.as_str())
            .bind(device_id)
            .bind(trimmed)
            .execute(&self.pool)
            .await?;
        }
        if let Some(sharing) = sharing_enabled {
            sqlx::query(
                "UPDATE devices SET sharing_enabled = $3 WHERE owner_id = $1 AND device_id = $2 AND revoked = FALSE",
            )
            .bind(owner_id.as_str())
            .bind(device_id)
            .bind(sharing)
            .execute(&self.pool)
            .await?;
        }
        let rec = self.get_device(device_id).await?;
        Ok(rec.filter(|d| d.owner_id == owner_id.as_str() && !d.revoked))
    }

    pub async fn touch_device_seen(&self, device_id: &str, now_unix: i64) -> Result<()> {
        sqlx::query("UPDATE devices SET last_seen_at = $2 WHERE device_id = $1")
            .bind(device_id)
            .bind(unix_to_ts(now_unix)?)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn max_revocation_seq(&self, owner_id: &OwnerId) -> Result<u64> {
        let max_seq: i64 =
            sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) FROM revocations WHERE owner_id = $1")
                .bind(owner_id.as_str())
                .fetch_one(&self.pool)
                .await?;
        Ok(max_seq.max(0) as u64)
    }

    pub async fn list_revocations_since(
        &self,
        owner_id: &OwnerId,
        since_seq: u64,
    ) -> Result<Vec<RevocationEvent>> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT event_json FROM revocations WHERE owner_id = $1 AND seq > $2 ORDER BY seq ASC",
        )
        .bind(owner_id.as_str())
        .bind(i64::try_from(since_seq).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|s| serde_json::from_str::<RevocationEvent>(s).map_err(Into::into))
            .collect()
    }

    pub async fn start_revocation(
        &self,
        owner_id: &OwnerId,
        known_seq: u64,
    ) -> Result<RevocationStartInfo> {
        let (max_seq, events): (i64, Vec<String>) = sqlx::query_as(
            "SELECT COALESCE(MAX(seq), 0),
                    COALESCE(array_agg(event_json ORDER BY seq) FILTER (WHERE seq > $2), ARRAY[]::text[])
             FROM revocations WHERE owner_id = $1",
        )
        .bind(owner_id.as_str())
        .bind(i64::try_from(known_seq).unwrap_or(i64::MAX))
        .fetch_one(&self.pool)
        .await?;
        let missing_events = events
            .iter()
            .map(|event| serde_json::from_str(event).map_err(Into::into))
            .collect::<Result<Vec<_>>>()?;
        Ok(RevocationStartInfo {
            next_seq: max_seq.max(0) as u64 + 1,
            missing_events,
        })
    }

    pub async fn finish_revocation(
        &self,
        owner_id: &OwnerId,
        event: &RevocationEvent,
    ) -> std::result::Result<(), RevocationConflictError> {
        fn conflict(
            next_seq: u64,
            missing_events: Vec<RevocationEvent>,
            message: impl Into<String>,
        ) -> RevocationConflictError {
            RevocationConflictError {
                next_seq,
                missing_events,
                message: message.into(),
            }
        }

        // Verify the signature before touching the database (pure crypto, cheap).
        let account = self
            .get_account(owner_id)
            .await
            .map_err(|e| conflict(1, Vec::new(), e.to_string()))?
            .ok_or_else(|| conflict(1, Vec::new(), "unknown account"))?;
        let owner_pk = account
            .owner_pubkey_bytes()
            .map_err(|e| conflict(1, Vec::new(), e.to_string()))?;
        if let Err(error) = event.verify(&owner_pk) {
            let next_seq = self.max_revocation_seq(owner_id).await.unwrap_or(0) + 1;
            return Err(conflict(
                next_seq,
                Vec::new(),
                format!("invalid revocation signature: {error}"),
            ));
        }
        let event_json =
            serde_json::to_string(event).map_err(|e| conflict(1, Vec::new(), e.to_string()))?;

        // The CAS critical section: take the account row lock for the whole
        // transaction so concurrent finish_revocation calls for this owner serialize
        // exactly like they did under the SQLite write lock. Under READ COMMITTED a
        // second transaction then re-reads the post-commit max seq, so its CAS check
        // sees the winner's insert and conflicts instead of double-writing.
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| conflict(1, Vec::new(), e.to_string()))?;
        let result: std::result::Result<(), RevocationConflictError> = async {
            Self::lock_account_for_update(&mut tx, owner_id)
                .await
                .map_err(|e| conflict(1, Vec::new(), e.to_string()))?;

            let current_max: i64 = sqlx::query_scalar(
                "SELECT COALESCE(MAX(seq), 0) FROM revocations WHERE owner_id = $1",
            )
            .bind(owner_id.as_str())
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| conflict(1, Vec::new(), e.to_string()))?;
            let current_max = current_max.max(0) as u64;

            let expected_seq = current_max + 1;
            if event.seq != expected_seq {
                let since = event.seq.saturating_sub(1);
                let rows: Vec<String> = sqlx::query_scalar(
                    "SELECT event_json FROM revocations WHERE owner_id = $1 AND seq > $2 ORDER BY seq ASC",
                )
                .bind(owner_id.as_str())
                .bind(i64::try_from(since).unwrap_or(i64::MAX))
                .fetch_all(&mut *tx)
                .await
                .map_err(|e| conflict(expected_seq, Vec::new(), e.to_string()))?;
                let missing_events = rows
                    .iter()
                    .filter_map(|s| serde_json::from_str::<RevocationEvent>(s).ok())
                    .collect();
                return Err(conflict(
                    expected_seq,
                    missing_events,
                    format!(
                        "revocation sequence conflict: expected {expected_seq}, got {}",
                        event.seq
                    ),
                ));
            }

            let seq = i64::try_from(event.seq).map_err(|_| {
                conflict(expected_seq, Vec::new(), "revocation sequence exceeds PostgreSQL BIGINT range")
            })?;
            sqlx::query(
                "INSERT INTO revocations (owner_id, seq, revoked_device_id, revoked_at, event_json)
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(owner_id.as_str())
            .bind(seq)
            .bind(&event.revoked_device_id)
            .bind(event.revoked_at_unix)
            .bind(&event_json)
            .execute(&mut *tx)
            .await
            .map_err(|e| conflict(expected_seq, Vec::new(), e.to_string()))?;

            sqlx::query(
                "UPDATE devices SET revoked = TRUE WHERE owner_id = $1 AND device_id = $2",
            )
            .bind(owner_id.as_str())
            .bind(&event.revoked_device_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| conflict(expected_seq, Vec::new(), e.to_string()))?;

            Ok(())
        }
        .await;

        match result {
            Ok(()) => {
                tx.commit()
                    .await
                    .map_err(|e| conflict(event.seq, Vec::new(), e.to_string()))?;
                Ok(())
            }
            Err(e) => {
                // Drop rolls the transaction back.
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openuu_core::account::{DeviceCapabilities, DeviceCertParams};
    use openuu_core::auth::{DeviceSubkeyVerifyingKey, MasterIdentity};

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

    #[tokio::test]
    async fn windows_device_certificate_is_persisted_and_returned() {
        let db = crate::testsupport::TestDatabase::new().await;
        let store = db.storage();
        let owner = MasterIdentity::generate();
        let owner_id = OwnerId::from_owner_pubkey(&owner.public_key_bytes());
        store
            .upsert_account(&owner_id, &owner.public_key_bytes(), "Owner", 100)
            .await
            .unwrap();
        let cert = DeviceCertificate::sign(
            &owner,
            DeviceCertParams {
                cert_version: 1,
                device_id: "dev_windows_1".into(),
                device_pubkey: DeviceSubkeyVerifyingKey::Ed25519([3u8; 32]),
                host_pubkey_b64: Some(STANDARD.encode([7u8; 32])),
                platform: DevicePlatform::Windows,
                capabilities: DeviceCapabilities {
                    can_be_controlled: true,
                    can_control: true,
                },
                issued_at_unix: 1_733_280_000,
            },
        );
        store
            .enroll_device(&owner_id, "Windows PC", &cert, 100)
            .await
            .unwrap();
        let stored = store.get_device("dev_windows_1").await.unwrap().unwrap();
        assert_eq!(stored.platform, DevicePlatform::Windows);
        let decoded: DeviceCertificate = serde_json::from_str(&stored.device_cert_json).unwrap();
        decoded.verify(&owner.public_key_bytes()).unwrap();
    }

    #[tokio::test]
    async fn connection_error_does_not_expose_database_url() {
        let secret = ["never", "expose", "this"].join("-");
        let database_url = format!("postgres://test:{secret}@127.0.0.1:invalid/test");
        let error = match SignalStorage::connect(&database_url).await {
            Ok(_) => panic!("invalid database URL unexpectedly succeeded"),
            Err(error) => error,
        };
        assert!(!format!("{error:#}").contains(&secret));
    }

    #[tokio::test]
    async fn storage_enforces_monotonic_cert_version_blocks_revoked_reenroll_and_cas_revocation_seq()
     {
        let db = crate::testsupport::TestDatabase::new().await;
        let store = db.storage();
        let owner = MasterIdentity::generate();
        let owner_id = OwnerId::from_owner_pubkey(&owner.public_key_bytes());
        store
            .upsert_account(&owner_id, &owner.public_key_bytes(), "我的账户", 100)
            .await
            .unwrap();

        let cert_v1 = make_mac_cert(&owner, "dev_mac", 1, None);
        store
            .enroll_device(&owner_id, "MacBook", &cert_v1, 100)
            .await
            .unwrap();
        let cert_v2 = make_mac_cert(&owner, "dev_mac", 2, Some([7u8; 32]));
        store
            .enroll_device(&owner_id, "MacBook", &cert_v2, 105)
            .await
            .unwrap();
        assert!(
            store
                .enroll_device(&owner_id, "MacBook", &cert_v1, 106)
                .await
                .is_err()
        );

        let start_a = store.start_revocation(&owner_id, 0).await.unwrap();
        let start_b = store.start_revocation(&owner_id, 0).await.unwrap();
        assert_eq!(start_a.next_seq, 1);
        assert_eq!(start_b.next_seq, 1);

        let ev_a = RevocationEvent::sign(&owner, 1, "dev_mac".into(), 110);
        let ev_b = RevocationEvent::sign(&owner, 1, "dev_phone".into(), 111);
        store.finish_revocation(&owner_id, &ev_a).await.unwrap();
        let conflict = store.finish_revocation(&owner_id, &ev_b).await.unwrap_err();
        assert_eq!(conflict.next_seq, 2);
        assert_eq!(conflict.missing_events, vec![ev_a]);

        let cert_v3 = make_mac_cert(&owner, "dev_mac", 3, Some([7u8; 32]));
        assert!(
            store
                .enroll_device(&owner_id, "MacBook", &cert_v3, 120)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn storage_rejects_same_cert_version_with_different_payload_but_allows_identical_replay()
    {
        let db = crate::testsupport::TestDatabase::new().await;
        let store = db.storage();
        let owner = MasterIdentity::generate();
        let owner_id = OwnerId::from_owner_pubkey(&owner.public_key_bytes());
        store
            .upsert_account(&owner_id, &owner.public_key_bytes(), "我的账户", 100)
            .await
            .unwrap();

        let cert_v2 = make_mac_cert(&owner, "dev_mac", 2, Some([7u8; 32]));
        store
            .enroll_device(&owner_id, "MacBook", &cert_v2, 100)
            .await
            .unwrap();

        // Identical byte-for-byte replay of cert_v2 is idempotent and allowed
        store
            .enroll_device(&owner_id, "MacBook", &cert_v2, 101)
            .await
            .unwrap();

        // Different cert payload claiming the same cert_version=2 (downgrade attack) must be rejected
        let cert_v2_downgraded = make_mac_cert(&owner, "dev_mac", 2, None);
        assert!(
            store
                .enroll_device(&owner_id, "MacBook", &cert_v2_downgraded, 102)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn concurrent_owners_cannot_claim_same_device() {
        let db = crate::testsupport::TestDatabase::new().await;
        let store = db.storage();
        let owner_a = MasterIdentity::generate();
        let owner_b = MasterIdentity::generate();
        let id_a = OwnerId::from_owner_pubkey(&owner_a.public_key_bytes());
        let id_b = OwnerId::from_owner_pubkey(&owner_b.public_key_bytes());
        store
            .upsert_account(&id_a, &owner_a.public_key_bytes(), "A", 100)
            .await
            .unwrap();
        store
            .upsert_account(&id_b, &owner_b.public_key_bytes(), "B", 100)
            .await
            .unwrap();
        let cert_a = make_mac_cert(&owner_a, "shared-device", 1, None);
        let cert_b = make_mac_cert(&owner_b, "shared-device", 1, None);
        let barrier = tokio::sync::Barrier::new(2);
        let (a, b) = tokio::join!(
            async {
                barrier.wait().await;
                store.enroll_device(&id_a, "A", &cert_a, 100).await
            },
            async {
                barrier.wait().await;
                store.enroll_device(&id_b, "B", &cert_b, 100).await
            },
        );
        assert_ne!(a.is_ok(), b.is_ok());
        let error = a.err().or_else(|| b.err()).unwrap();
        assert!(
            error
                .to_string()
                .contains("device_id belongs to another account")
        );
    }

    #[tokio::test]
    async fn revocation_timestamp_preserves_full_i64_range() {
        let db = crate::testsupport::TestDatabase::new().await;
        let store = db.storage();
        let owner = MasterIdentity::generate();
        let owner_id = OwnerId::from_owner_pubkey(&owner.public_key_bytes());
        store
            .upsert_account(&owner_id, &owner.public_key_bytes(), "account", 100)
            .await
            .unwrap();
        let events = vec![
            RevocationEvent::sign(&owner, 1, "first".into(), i64::MIN),
            RevocationEvent::sign(&owner, 2, "second".into(), i64::MAX),
        ];
        for event in &events {
            store.finish_revocation(&owner_id, event).await.unwrap();
        }
        assert_eq!(
            store.list_revocations_since(&owner_id, 0).await.unwrap(),
            events
        );
        assert!(
            store
                .list_revocations_since(&owner_id, u64::MAX)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .start_revocation(&owner_id, u64::MAX)
                .await
                .unwrap()
                .missing_events
                .is_empty()
        );
    }

    #[tokio::test]
    async fn concurrent_passkey_counter_updates_have_one_winner() {
        let db = crate::testsupport::TestDatabase::new().await;
        let store = db.storage();
        let owner = MasterIdentity::generate();
        let owner_id = OwnerId::from_owner_pubkey(&owner.public_key_bytes());
        store
            .upsert_account(&owner_id, &owner.public_key_bytes(), "account", 100)
            .await
            .unwrap();
        store
            .insert_passkey(&PasskeyRecord {
                cred_id_b64: "race-key".into(),
                owner_id: owner_id.as_str().into(),
                label: "passkey".into(),
                public_key_cose: vec![1],
                sign_count: 10,
                supports_prf: false,
                created_at: 100,
                last_used_at: 100,
            })
            .await
            .unwrap();

        let mut tasks = Vec::new();
        for _ in 0..8 {
            let store = store.clone();
            tasks.push(tokio::spawn(async move {
                store
                    .update_passkey_usage("race-key", 11, 101, None)
                    .await
                    .unwrap()
            }));
        }
        let mut winners = 0;
        for task in tasks {
            winners += usize::from(task.await.unwrap());
        }
        assert_eq!(winners, 1);
        assert!(
            store
                .update_passkey_usage("race-key", 0, 102, None)
                .await
                .unwrap()
        );
        assert_eq!(
            store
                .get_passkey("race-key")
                .await
                .unwrap()
                .unwrap()
                .sign_count,
            11
        );
        assert!(
            !store
                .update_passkey_usage("race-key", 10, 103, None)
                .await
                .unwrap()
        );
    }

    /// Concurrent revocation race: two clients both compute next_seq = 1 via
    /// start_revocation, then race finish_revocation for two different devices.
    /// Under the SQLite write lock the loser always observed the winner's seq=1
    /// row and received a seq conflict. The PG port must preserve exactly that:
    /// precisely one success, precisely one conflict carrying next_seq = 2 and
    /// the winner's event in missing_events, and no duplicate or lost rows.
    #[tokio::test]
    async fn concurrent_revocation_race_exactly_one_winner_per_owner() {
        const RACERS_PER_ROUND: usize = 8;
        let db = crate::testsupport::TestDatabase::new().await;
        let store = db.storage();
        let owner = MasterIdentity::generate();
        let owner_id = OwnerId::from_owner_pubkey(&owner.public_key_bytes());
        store
            .upsert_account(&owner_id, &owner.public_key_bytes(), "race account", 100)
            .await
            .unwrap();

        // Enroll enough distinct devices so every racer revokes a different one.
        for i in 0..RACERS_PER_ROUND * 2 {
            let cert = make_mac_cert(&owner, &format!("dev_race_{i}"), 1, None);
            store
                .enroll_device(&owner_id, "Racer", &cert, 100)
                .await
                .unwrap();
        }

        // Two race rounds back to back: first at seq 1, then again at seq 2.
        for round in 0..2u64 {
            let base_seq = round;
            assert_eq!(store.max_revocation_seq(&owner_id).await.unwrap(), base_seq);
            let next = store.start_revocation(&owner_id, base_seq).await.unwrap();
            assert_eq!(next.next_seq, base_seq + 1);

            let mut handles = Vec::new();
            for i in 0..RACERS_PER_ROUND {
                let store = store.clone();
                let owner = owner.clone();
                let owner_id = owner_id.clone();
                let idx = round as usize * RACERS_PER_ROUND + i;
                handles.push(tokio::spawn(async move {
                    let ev = RevocationEvent::sign(
                        &owner,
                        base_seq + 1,
                        format!("dev_race_{idx}"),
                        200 + idx as i64,
                    );
                    (ev.clone(), store.finish_revocation(&owner_id, &ev).await)
                }));
            }
            let mut wins = Vec::new();
            let mut conflicts = Vec::new();
            for h in handles {
                let (ev, res) = h.await.unwrap();
                match res {
                    Ok(()) => wins.push(ev),
                    Err(c) => {
                        assert_eq!(
                            c.next_seq,
                            base_seq + 2,
                            "loser must be told the new next_seq"
                        );
                        assert!(
                            c.message.contains("sequence conflict"),
                            "unexpected error: {}",
                            c.message
                        );
                        conflicts.push((ev, c));
                    }
                }
            }
            assert_eq!(
                wins.len(),
                1,
                "round {round}: exactly one racer may win, got {}",
                wins.len()
            );
            assert_eq!(conflicts.len(), RACERS_PER_ROUND - 1);
            for (_, c) in &conflicts {
                assert_eq!(
                    c.missing_events.len(),
                    1,
                    "loser must receive exactly the winning event as missing"
                );
                assert_eq!(c.missing_events[0], wins[0]);
            }
            assert_eq!(
                store.max_revocation_seq(&owner_id).await.unwrap(),
                base_seq + 1
            );
            let logged = store.list_revocations_since(&owner_id, 0).await.unwrap();
            assert_eq!(logged.len() as u64, base_seq + 1);
        }

        // Winner's device must be flagged revoked and reject re-enroll; losers must not.
        let all = store.list_devices(&owner_id, true).await.unwrap();
        let revoked_count = all.iter().filter(|d| d.revoked).count();
        assert_eq!(revoked_count, 2, "one revoked device per round");
    }
}
