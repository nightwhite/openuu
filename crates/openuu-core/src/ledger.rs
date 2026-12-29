use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rusqlite::{Connection, OptionalExtension as _, params};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::account::{AccountError, RevocationEvent};
use crate::network::{hostname_from_name, peer_id};
use crate::protocol::{DevicePlatform, Orientation};

#[derive(Debug, Error)]
pub enum LedgerError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("invalid platform value stored in database: {0}")]
    InvalidPlatform(String),
    #[error("invalid orientation value stored in database: {0}")]
    InvalidOrientation(String),
    #[error("account crypto error: {0}")]
    Account(#[from] AccountError),
    #[error("json serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid database data: {0}")]
    InvalidData(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostAccountBinding {
    pub owner_id: String,
    pub owner_pubkey_b64: String,
    pub device_id: String,
    pub signal_url: String,
    pub display_name: String,
    pub sharing_enabled: bool,
    pub device_cert_json: String,
    pub bound_at: i64,
}

impl HostAccountBinding {
    pub fn owner_pubkey_bytes(&self) -> Result<[u8; 32], LedgerError> {
        let raw = STANDARD
            .decode(&self.owner_pubkey_b64)
            .map_err(|e| LedgerError::InvalidData(e.to_string()))?;
        raw.try_into()
            .map_err(|_| LedgerError::InvalidData("owner_pubkey_b64 must be 32 bytes".into()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedDeviceRecord {
    pub device_id: String,
    pub name: String,
    pub platform: DevicePlatform,
    pub pubkey_pem: Vec<u8>,
    pub created_at: i64,
    pub last_seen_at: i64,
    pub revoked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualScreenProfileRecord {
    pub profile_id: String,
    pub device_key: String,
    pub orientation: Orientation,
    pub base_width: u32,
    pub aspect_w: u32,
    pub aspect_h: u32,
    pub font_step: i32,
    pub behavior: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlacedWindowRecord {
    pub id: String,
    pub screen_id: u32,
    pub pid: i32,
    pub window_id: u32,
    pub orig_x: f64,
    pub orig_y: f64,
    pub orig_w: f64,
    pub orig_h: f64,
    pub was_fullscreen: bool,
    pub was_minimized: bool,
    pub font_delta: i32,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedDisplayModeRecord {
    pub display_id: u32,
    pub mode_json: String,
    pub saved_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RecoveryStep {
    UndoFontDelta {
        pid: i32,
        window_id: u32,
        steps: i32,
    },
    RestoreWindowFrame(PlacedWindowRecord),
    RestoreDisplayMode(SavedDisplayModeRecord),
    RetireVirtualDisplay {
        screen_id: u32,
    },
}

/// Whether a paired device may reach the ports of this machine.
///
/// Pairing alone never decides this: controlling the screen and reaching every
/// local port are separate decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkAccess {
    /// The owner allowed this device.
    Allowed,
    /// No decision about this device. It follows the switch that allows all
    /// paired devices.
    Automatic,
    /// The owner took access away, on its own or together with a pairing.
    /// Only allowing this very device brings it back, the switch does not.
    Revoked,
}

/// Most identity keys one device can ever show. Public so that what the service
/// is told never depends on a device showing fewer. It has two, and gets a new one
/// when it signs out of an account. Without a limit, one device could fill the
/// list of allowed keys that the service gets, and others would be left out.
pub const MAX_DEVICE_KEYS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkDeviceRecord {
    /// `network::peer_id` of the key this device was first paired with.
    pub peer_id: String,
    /// Chosen when the device shows its card for the first time, then fixed.
    pub hostname: Option<String>,
    pub access: NetworkAccess,
    /// `None` allows every port.
    pub ports: Option<Vec<u16>>,
    /// All identity keys known to belong to this device.
    pub keys: Vec<Vec<u8>>,
    /// The owner reaches its SSH server from here although it was removed.
    pub ssh_out: bool,
}

/// A fixed loopback port that leads to one port of another device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkForwardRecord {
    pub local_port: u16,
    pub peer_id: String,
    pub remote_port: u16,
}

pub struct LedgerStore {
    conn: Connection,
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

fn platform_from_str(s: &str) -> Result<DevicePlatform, LedgerError> {
    match s {
        "ios" => Ok(DevicePlatform::Ios),
        "ipad_os" => Ok(DevicePlatform::IpadOs),
        "android" => Ok(DevicePlatform::Android),
        "mac_os" => Ok(DevicePlatform::MacOs),
        "windows" => Ok(DevicePlatform::Windows),
        other => Err(LedgerError::InvalidPlatform(other.to_string())),
    }
}

fn orientation_to_str(o: Orientation) -> &'static str {
    match o {
        Orientation::Portrait => "portrait",
        Orientation::Landscape => "landscape",
    }
}

fn orientation_from_str(s: &str) -> Result<Orientation, LedgerError> {
    match s {
        "portrait" => Ok(Orientation::Portrait),
        "landscape" => Ok(Orientation::Landscape),
        other => Err(LedgerError::InvalidOrientation(other.to_string())),
    }
}

fn access_to_str(access: NetworkAccess) -> &'static str {
    match access {
        NetworkAccess::Allowed => "allowed",
        NetworkAccess::Automatic => "automatic",
        NetworkAccess::Revoked => "revoked",
    }
}

fn access_from_str(s: &str) -> Result<NetworkAccess, LedgerError> {
    match s {
        "allowed" => Ok(NetworkAccess::Allowed),
        "automatic" => Ok(NetworkAccess::Automatic),
        "revoked" => Ok(NetworkAccess::Revoked),
        other => Err(LedgerError::InvalidData(format!("network access {other}"))),
    }
}

fn read_network_devices(
    conn: &Connection,
    scope: &str,
) -> Result<Vec<NetworkDeviceRecord>, LedgerError> {
    let mut keys = conn.prepare(
        "SELECT public_key FROM network_keys
         WHERE scope = ?1 AND peer_id = ?2 ORDER BY rowid",
    )?;
    let mut devices = conn.prepare(
        "SELECT peer_id, hostname, access, ports FROM network_devices
         WHERE scope = ?1 ORDER BY rowid",
    )?;
    let rows = devices.query_map(params![scope], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (peer_id, hostname, access, ports) = row?;
        out.push(NetworkDeviceRecord {
            keys: keys
                .query_map(params![scope, peer_id], |row| row.get(0))?
                .collect::<Result<_, _>>()?,
            ssh_out: reached_by_ssh(conn, scope, &peer_id)?,
            peer_id,
            hostname,
            access: access_from_str(&access)?,
            ports: ports.as_deref().map(serde_json::from_str).transpose()?,
        });
    }
    Ok(out)
}

fn write_network_access(
    conn: &Connection,
    scope: &str,
    peer_id: &str,
    access: NetworkAccess,
    ports: Option<&[u16]>,
) -> Result<bool, LedgerError> {
    // Taking access away takes the port rule with it, whoever calls this.
    let ports = ports.filter(|_| access != NetworkAccess::Revoked);
    let ports = ports.map(serde_json::to_string).transpose()?;
    let known = conn.execute(
        "UPDATE network_devices SET access = ?3, ports = ?4 WHERE scope = ?1 AND peer_id = ?2",
        params![scope, peer_id, access_to_str(access), ports],
    )?;
    if access == NetworkAccess::Revoked {
        // The way to its SSH server stays where the owner said so.
        let kept = reached_by_ssh(conn, scope, peer_id)?.then_some(crate::network::SSH_PORT);
        conn.execute(
            "DELETE FROM network_forwards
             WHERE scope = ?1 AND peer_id = ?2 AND remote_port IS NOT ?3",
            params![scope, peer_id, kept],
        )?;
    }
    Ok(known > 0)
}

/// Whether the owner lets this computer reach the SSH server of a removed device.
fn reached_by_ssh(conn: &Connection, scope: &str, peer_id: &str) -> Result<bool, LedgerError> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM network_keys k JOIN network_ssh_out a
                 ON a.scope = k.scope AND a.public_key = k.public_key
             WHERE k.scope = ?1 AND k.peer_id = ?2 LIMIT 1",
            params![scope, peer_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

/// What the owner lets out ends with the device being removed.
fn forget_ssh_out(conn: &Connection, scope: &str, peer_id: &str) -> Result<(), LedgerError> {
    conn.execute(
        "DELETE FROM network_ssh_out WHERE scope = ?1 AND public_key IN
             (SELECT public_key FROM network_keys WHERE scope = ?1 AND peer_id = ?2)",
        params![scope, peer_id],
    )?;
    Ok(())
}

fn write_network_key(
    conn: &Connection,
    scope: &str,
    peer_id: &str,
    key: &[u8],
) -> Result<(), LedgerError> {
    conn.execute(
        "INSERT OR IGNORE INTO network_keys (scope, public_key, peer_id) VALUES (?1, ?2, ?3)",
        params![scope, key, peer_id],
    )?;
    Ok(())
}

/// Keys of the devices that may control this one, and whether they still may.
fn controller_keys(conn: &Connection, scope: &str) -> Result<Vec<(Vec<u8>, bool)>, LedgerError> {
    let mut stmt = conn.prepare(
        "SELECT pubkey_pem, MIN(revoked) = 0 FROM trusted_devices
         WHERE substr(device_id, 1, length(?1)) = ?1
         GROUP BY pubkey_pem ORDER BY MIN(created_at)",
    )?;
    let rows = stmt.query_map(params![scope], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn allows_all(conn: &Connection, scope: &str) -> Result<bool, LedgerError> {
    Ok(conn
        .query_row(
            "SELECT allow_all FROM network_settings WHERE scope = ?1",
            params![scope],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(false))
}

fn allows_ssh(conn: &Connection, scope: &str) -> Result<bool, LedgerError> {
    Ok(conn
        .query_row(
            "SELECT allow FROM network_ssh WHERE scope = ?1",
            params![scope],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(false))
}

impl LedgerStore {
    pub fn open(path: &Path) -> Result<Self, LedgerError> {
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self, LedgerError> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, LedgerError> {
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA foreign_keys = ON;
            CREATE TABLE IF NOT EXISTS trusted_devices (
                device_id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                platform TEXT NOT NULL,
                pubkey_pem BLOB NOT NULL,
                created_at INT NOT NULL,
                last_seen_at INT NOT NULL,
                revoked INT NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS virtual_screen_profiles (
                profile_id TEXT PRIMARY KEY,
                device_key TEXT NOT NULL,
                orientation TEXT NOT NULL,
                base_width INT NOT NULL,
                aspect_w INT NOT NULL,
                aspect_h INT NOT NULL,
                font_step INT NOT NULL,
                behavior TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS placed_windows (
                id TEXT PRIMARY KEY,
                screen_id INT NOT NULL,
                pid INT NOT NULL,
                window_id INT NOT NULL,
                orig_x REAL NOT NULL,
                orig_y REAL NOT NULL,
                orig_w REAL NOT NULL,
                orig_h REAL NOT NULL,
                was_fullscreen INT NOT NULL,
                was_minimized INT NOT NULL,
                font_delta INT NOT NULL,
                updated_at INT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS saved_display_modes (
                display_id INT PRIMARY KEY,
                mode_json TEXT NOT NULL,
                saved_at INT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS virtual_display_recovery (
                display_id INT PRIMARY KEY,
                retired INT NOT NULL DEFAULT 0
            );
            INSERT OR IGNORE INTO virtual_display_recovery (display_id)
                SELECT DISTINCT screen_id FROM placed_windows;
            CREATE TABLE IF NOT EXISTS deferred_windows (
                id TEXT PRIMARY KEY,
                screen_id INT NOT NULL,
                pid INT NOT NULL,
                window_id INT NOT NULL,
                orig_x REAL NOT NULL,
                orig_y REAL NOT NULL,
                orig_w REAL NOT NULL,
                orig_h REAL NOT NULL,
                was_fullscreen INT NOT NULL,
                was_minimized INT NOT NULL,
                font_delta INT NOT NULL,
                deferred_at INT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS host_account_binding (
                id INT PRIMARY KEY CHECK (id = 1),
                owner_id TEXT NOT NULL,
                owner_pubkey_b64 TEXT NOT NULL,
                device_id TEXT NOT NULL,
                signal_url TEXT NOT NULL,
                display_name TEXT NOT NULL,
                sharing_enabled INT NOT NULL DEFAULT 1,
                device_cert_json TEXT NOT NULL,
                bound_at INT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS revocation_events (
                seq INT PRIMARY KEY,
                revoked_device_id TEXT NOT NULL,
                event_json TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS network_devices (
                scope TEXT NOT NULL,
                peer_id TEXT NOT NULL,
                hostname TEXT,
                access TEXT NOT NULL,
                ports TEXT,
                PRIMARY KEY (scope, peer_id),
                UNIQUE (scope, hostname)
            );
            CREATE TABLE IF NOT EXISTS network_keys (
                scope TEXT NOT NULL,
                public_key BLOB NOT NULL,
                peer_id TEXT NOT NULL,
                PRIMARY KEY (scope, public_key),
                FOREIGN KEY (scope, peer_id) REFERENCES network_devices (scope, peer_id)
                    ON DELETE CASCADE
            );
            CREATE TABLE IF NOT EXISTS network_forwards (
                local_port INT PRIMARY KEY,
                scope TEXT NOT NULL,
                peer_id TEXT NOT NULL,
                remote_port INT NOT NULL,
                FOREIGN KEY (scope, peer_id) REFERENCES network_devices (scope, peer_id)
                    ON DELETE CASCADE
            );
            CREATE TABLE IF NOT EXISTS network_settings (
                scope TEXT PRIMARY KEY,
                allow_all INT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS network_ssh (
                scope TEXT PRIMARY KEY,
                allow INT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS network_ssh_out (
                scope TEXT NOT NULL,
                public_key BLOB NOT NULL,
                PRIMARY KEY (scope, public_key)
            );
            ",
        )?;
        Ok(Self { conn })
    }

    pub fn upsert_trusted_device(
        &mut self,
        device: &TrustedDeviceRecord,
    ) -> Result<(), LedgerError> {
        self.conn.execute(
            "INSERT INTO trusted_devices (device_id, name, platform, pubkey_pem, created_at, last_seen_at, revoked)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(device_id) DO UPDATE SET
               name = excluded.name,
               platform = excluded.platform,
               pubkey_pem = excluded.pubkey_pem,
               last_seen_at = excluded.last_seen_at,
               revoked = excluded.revoked",
            params![
                device.device_id,
                device.name,
                platform_to_str(device.platform),
                device.pubkey_pem,
                device.created_at,
                device.last_seen_at,
                if device.revoked { 1i64 } else { 0i64 },
            ],
        )?;
        Ok(())
    }

    pub fn list_trusted_devices(&self) -> Result<Vec<TrustedDeviceRecord>, LedgerError> {
        let mut stmt = self.conn.prepare(
            "SELECT device_id, name, platform, pubkey_pem, created_at, last_seen_at, revoked
             FROM trusted_devices
             ORDER BY created_at ASC, device_id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let platform_s: String = row.get(2)?;
            let revoked_i: i64 = row.get(6)?;
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                platform_s,
                row.get::<_, Vec<u8>>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                revoked_i != 0,
            ))
        })?;

        let mut out = Vec::new();
        for row in rows {
            let (device_id, name, platform_s, pubkey_pem, created_at, last_seen_at, revoked) = row?;
            out.push(TrustedDeviceRecord {
                device_id,
                name,
                platform: platform_from_str(&platform_s)?,
                pubkey_pem,
                created_at,
                last_seen_at,
                revoked,
            });
        }
        Ok(out)
    }

    /// Revoke a paired device. Its network access ends in the same step and
    /// does not come back when the device is paired again.
    ///
    /// Two computers can be paired both ways, and each pairing knows another key
    /// of the same device. Only its card tells that they belong together. If the
    /// revoked device has never shown one, it could be any of those that this
    /// one merely controls. They all lose their access until the owner allows
    /// them again.
    pub fn revoke_device(&mut self, device_id: &str) -> Result<bool, LedgerError> {
        use NetworkAccess::{Allowed, Automatic, Revoked};
        let tx = self.conn.transaction()?;
        let affected = tx.execute(
            "UPDATE trusted_devices SET revoked = 1 WHERE device_id = ?1",
            params![device_id],
        )?;
        // The device may be so new that the network does not know it yet.
        let services: Vec<(String, Option<String>, String)> = tx
            .prepare(
                "SELECT DISTINCT n.scope, k.peer_id, d.platform FROM network_devices n
                 JOIN trusted_devices d
                     ON substr(d.device_id, 1, length(n.scope)) = n.scope
                 LEFT JOIN network_keys k
                     ON k.scope = n.scope AND k.public_key = d.pubkey_pem
                 WHERE d.device_id = ?1",
            )?
            .query_map(params![device_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect::<Result<_, _>>()?;
        for (scope, revoked, platform) in services {
            if let Some(peer_id) = &revoked {
                forget_ssh_out(&tx, &scope, peer_id)?;
                write_network_access(&tx, &scope, peer_id, Revoked, None)?;
            }
            let devices = read_network_devices(&tx, &scope)?;
            // Nobody controls a phone, and a card names all keys of a device.
            let is_computer = matches!(
                platform_from_str(&platform)?,
                DevicePlatform::MacOs | DevicePlatform::Windows
            );
            let has_shown_its_card = devices
                .iter()
                .any(|device| Some(&device.peer_id) == revoked.as_ref() && device.keys.len() > 1);
            if !is_computer || has_shown_its_card {
                continue;
            }
            let controllers = controller_keys(&tx, &scope)?;
            // Either switch lets in every device that nothing was decided about.
            let automatic = allows_all(&tx, &scope)? || allows_ssh(&tx, &scope)?;
            for device in devices {
                let open = device.access == Allowed || device.access == Automatic && automatic;
                let is_controller = |key: &Vec<u8>| controllers.contains(&(key.clone(), true));
                // What was let out to one removed before goes as well, as this may be it again.
                if (open || device.ssh_out) && !device.keys.iter().any(is_controller) {
                    forget_ssh_out(&tx, &scope, &device.peer_id)?;
                    // Its fixed ports stay, in case it was another device.
                    tx.execute(
                        "UPDATE network_devices SET access = ?3, ports = NULL
                         WHERE scope = ?1 AND peer_id = ?2",
                        params![scope, device.peer_id, access_to_str(Revoked)],
                    )?;
                }
            }
        }
        tx.commit()?;
        Ok(affected > 0)
    }

    /// Whether the owner allows all paired devices, including future ones.
    pub fn network_allows_all(&self, scope: &str) -> Result<bool, LedgerError> {
        allows_all(&self.conn, scope)
    }

    /// Whether any device is allowed on its own, as opposed to by the switch.
    pub fn network_allows_specific(&self, scope: &str) -> Result<bool, LedgerError> {
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM network_devices WHERE scope = ?1 AND access = ?2 LIMIT 1",
                params![scope, access_to_str(NetworkAccess::Allowed)],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    pub fn set_network_allows_all(
        &mut self,
        scope: &str,
        allow_all: bool,
    ) -> Result<(), LedgerError> {
        self.conn.execute(
            "INSERT INTO network_settings (scope, allow_all) VALUES (?1, ?2)
             ON CONFLICT(scope) DO UPDATE SET allow_all = excluded.allow_all",
            params![scope, allow_all],
        )?;
        Ok(())
    }

    /// Whether the owner lets every paired Mac reach this one's SSH server.
    pub fn network_allows_ssh(&self, scope: &str) -> Result<bool, LedgerError> {
        allows_ssh(&self.conn, scope)
    }

    /// Whether a fixed port leads to the SSH server of a paired device that was not revoked, which
    /// takes no further permission here, or that the owner lets this computer reach all the same.
    /// `hosts` are the keys of the devices this one may control, which the ledger does not store.
    pub fn network_reaches_ssh(&self, scope: &str, hosts: &[Vec<u8>]) -> Result<bool, LedgerError> {
        let controllers = controller_keys(&self.conn, scope)?;
        let mut stmt = self.conn.prepare(
            "SELECT p.public_key FROM network_forwards f
                 JOIN network_devices d ON d.scope = f.scope AND d.peer_id = f.peer_id
                 JOIN network_keys p ON p.scope = f.scope AND p.peer_id = f.peer_id
             WHERE f.scope = ?1 AND f.remote_port = ?2
                 AND f.local_port BETWEEN ?4 AND ?5 AND (d.access != ?3 OR EXISTS (
                 SELECT 1 FROM network_keys k JOIN network_ssh_out a
                     ON a.scope = k.scope AND a.public_key = k.public_key
                 WHERE k.scope = f.scope AND k.peer_id = f.peer_id))",
        )?;
        let keys = stmt.query_map(
            params![
                scope,
                crate::network::SSH_PORT,
                access_to_str(NetworkAccess::Revoked),
                crate::network::FORWARD_PORTS.start(),
                crate::network::FORWARD_PORTS.end(),
            ],
            |row| row.get::<_, Vec<u8>>(0),
        )?;
        // A record whose pairings are all gone only keeps the decision: nothing is opened for it.
        for key in keys {
            let key = key?;
            if hosts.contains(&key) || controllers.contains(&(key, true)) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Let this computer reach the SSH server of a device although it was removed. It opens
    /// nothing here, and ends when the device is removed again.
    pub fn approve_network_ssh_out(
        &mut self,
        scope: &str,
        peer_id: &str,
    ) -> Result<(), LedgerError> {
        self.conn.execute(
            "INSERT OR IGNORE INTO network_ssh_out (scope, public_key)
             SELECT scope, public_key FROM network_keys WHERE scope = ?1 AND peer_id = ?2",
            params![scope, peer_id],
        )?;
        Ok(())
    }

    pub fn set_network_allows_ssh(&mut self, scope: &str, allow: bool) -> Result<(), LedgerError> {
        self.conn.execute(
            "INSERT INTO network_ssh (scope, allow) VALUES (?1, ?2)
             ON CONFLICT(scope) DO UPDATE SET allow = excluded.allow",
            params![scope, allow],
        )?;
        Ok(())
    }

    /// Bring the devices of a service in line with its pairings and list them,
    /// oldest first. `hosts` are the keys of the devices this one may control,
    /// which the ledger does not store.
    ///
    /// Every pairing gets an entry, even a revoked one, so that pairing again
    /// does not look like a new device. Entries whose pairing is gone disappear.
    pub fn sync_network_devices(
        &mut self,
        scope: &str,
        hosts: &[Vec<u8>],
    ) -> Result<Vec<NetworkDeviceRecord>, LedgerError> {
        let tx = self.conn.transaction()?;
        let mut pairings: Vec<(Vec<u8>, bool)> =
            hosts.iter().map(|key| (key.clone(), true)).collect();
        pairings.extend(controller_keys(&tx, scope)?);
        let mut devices = read_network_devices(&tx, scope)?;
        let mut changed = false;
        for device in &devices {
            let paired = |key| {
                pairings
                    .iter()
                    .any(|(paired, valid)| *valid && paired == key)
            };
            if device.access != NetworkAccess::Revoked && !device.keys.iter().any(paired) {
                changed = true;
                tx.execute(
                    "DELETE FROM network_devices WHERE scope = ?1 AND peer_id = ?2",
                    params![scope, device.peer_id],
                )?;
            }
        }
        for (key, valid) in &pairings {
            if !devices.iter().any(|device| device.keys.contains(key)) {
                changed = true;
                let peer_id = peer_id(key);
                let access = if *valid {
                    NetworkAccess::Automatic
                } else {
                    NetworkAccess::Revoked
                };
                tx.execute(
                    "INSERT OR IGNORE INTO network_devices (scope, peer_id, access)
                     VALUES (?1, ?2, ?3)",
                    params![scope, peer_id, access_to_str(access)],
                )?;
                write_network_key(&tx, scope, &peer_id, key)?;
            }
        }
        if changed {
            devices = read_network_devices(&tx, scope)?;
        }
        tx.commit()?;
        Ok(devices)
    }

    /// Record what the owner decided about a device. Returns false if there is
    /// no such device.
    pub fn set_network_access(
        &mut self,
        scope: &str,
        peer_id: &str,
        access: NetworkAccess,
        ports: Option<&[u16]>,
    ) -> Result<bool, LedgerError> {
        let tx = self.conn.transaction()?;
        if access == NetworkAccess::Revoked {
            forget_ssh_out(&tx, scope, peer_id)?;
        }
        let known = write_network_access(&tx, scope, peer_id, access, ports)?;
        tx.commit()?;
        Ok(known)
    }

    /// Record what the verified card of a known device says about it: its keys,
    /// and the name its hostname is made from.
    ///
    /// If the device was paired more than once, by different keys, its entries
    /// become one. A revocation wins over everything, and an explicit decision
    /// wins over the switch. A key that turns out to belong to a revoked
    /// pairing counts as a revocation as well. A device that keeps showing new
    /// keys is refused at some point.
    pub fn record_network_card(
        &mut self,
        scope: &str,
        keys: &[Vec<u8>],
        name: &str,
    ) -> Result<(), LedgerError> {
        use NetworkAccess::{Allowed, Automatic, Revoked};
        let tx = self.conn.transaction()?;
        let devices = read_network_devices(&tx, scope)?;
        let (mut known, strangers): (Vec<_>, Vec<_>) = devices
            .into_iter()
            .partition(|device| device.keys.iter().any(|key| keys.contains(key)));
        if known.is_empty() {
            return Ok(());
        }
        let mut merged = known.remove(0);
        for other in known {
            (merged.access, merged.ports) = match (merged.access, other.access) {
                (Revoked, _) | (_, Revoked) => (Revoked, None),
                (Allowed, Automatic) => (Allowed, merged.ports),
                (Automatic, _) => (other.access, other.ports),
                (Allowed, Allowed) => {
                    let ports = merged.ports.zip(other.ports).map(|(mut a, b)| {
                        a.extend(b);
                        a.sort_unstable();
                        a.dedup();
                        a
                    });
                    (Allowed, ports)
                }
            };
            merged.hostname = merged.hostname.or(other.hostname);
            for table in ["network_forwards", "network_keys"] {
                tx.execute(
                    &format!(
                        "UPDATE {table} SET peer_id = ?3
                         WHERE scope = ?1 AND peer_id = ?2"
                    ),
                    params![scope, other.peer_id, merged.peer_id],
                )?;
            }
            tx.execute(
                "DELETE FROM network_devices WHERE scope = ?1 AND peer_id = ?2",
                params![scope, other.peer_id],
            )?;
            merged.keys.extend(other.keys);
        }
        let new: Vec<&Vec<u8>> = keys
            .iter()
            .filter(|key| !merged.keys.contains(key))
            .collect();
        if !new.is_empty() && merged.keys.len() + new.len() > MAX_DEVICE_KEYS {
            return Err(LedgerError::InvalidData("too many identity keys".into()));
        }
        let controllers = controller_keys(&tx, scope)?;
        for key in new {
            if controllers.contains(&(key.clone(), false)) {
                merged.access = Revoked;
            }
            write_network_key(&tx, scope, &merged.peer_id, key)?;
        }
        write_network_access(
            &tx,
            scope,
            &merged.peer_id,
            merged.access,
            merged.ports.as_deref(),
        )?;
        let hostname = merged.hostname.unwrap_or_else(|| {
            let base = hostname_from_name(name).unwrap_or_else(|| "device".into());
            let free = |hostname: &String| {
                !strangers
                    .iter()
                    .any(|device| device.hostname.as_ref() == Some(hostname))
            };
            std::iter::once(base.clone())
                .chain((2..).map(|n: u32| format!("{base}-{n}")))
                .find(free)
                .expect("the numbers do not run out")
        });
        tx.execute(
            "UPDATE network_devices SET hostname = ?3 WHERE scope = ?1 AND peer_id = ?2",
            params![scope, merged.peer_id, hostname],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn add_network_forward(
        &mut self,
        scope: &str,
        forward: &NetworkForwardRecord,
    ) -> Result<(), LedgerError> {
        self.conn.execute(
            "INSERT INTO network_forwards (local_port, scope, peer_id, remote_port)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                forward.local_port,
                scope,
                forward.peer_id,
                forward.remote_port
            ],
        )?;
        Ok(())
    }

    pub fn remove_network_forward(
        &mut self,
        scope: &str,
        local_port: u16,
    ) -> Result<bool, LedgerError> {
        let removed = self.conn.execute(
            "DELETE FROM network_forwards WHERE scope = ?1 AND local_port = ?2",
            params![scope, local_port],
        )?;
        Ok(removed > 0)
    }

    pub fn list_network_forwards(
        &self,
        scope: &str,
    ) -> Result<Vec<NetworkForwardRecord>, LedgerError> {
        let mut stmt = self.conn.prepare(
            "SELECT local_port, peer_id, remote_port FROM network_forwards
             WHERE scope = ?1 ORDER BY local_port",
        )?;
        let rows = stmt.query_map(params![scope], |row| {
            Ok(NetworkForwardRecord {
                local_port: row.get(0)?,
                peer_id: row.get(1)?,
                remote_port: row.get(2)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Whether any service, not just `scope`, already uses a loopback port.
    pub fn network_port_taken(&self, local_port: u16) -> Result<bool, LedgerError> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM network_forwards WHERE local_port = ?1",
                params![local_port],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    pub fn is_device_revoked(&self, device_id: &str) -> Result<Option<bool>, LedgerError> {
        let revoked = self
            .conn
            .query_row(
                "SELECT revoked FROM trusted_devices WHERE device_id = ?1",
                params![device_id],
                |row| Ok(row.get::<_, i64>(0)? != 0),
            )
            .optional()?;
        Ok(revoked)
    }

    pub fn upsert_virtual_screen_profile(
        &mut self,
        profile: &VirtualScreenProfileRecord,
    ) -> Result<(), LedgerError> {
        self.conn.execute(
            "INSERT INTO virtual_screen_profiles
                (profile_id, device_key, orientation, base_width, aspect_w, aspect_h, font_step, behavior)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(profile_id) DO UPDATE SET
                device_key = excluded.device_key,
                orientation = excluded.orientation,
                base_width = excluded.base_width,
                aspect_w = excluded.aspect_w,
                aspect_h = excluded.aspect_h,
                font_step = excluded.font_step,
                behavior = excluded.behavior",
            params![
                profile.profile_id,
                profile.device_key,
                orientation_to_str(profile.orientation),
                profile.base_width as i64,
                profile.aspect_w as i64,
                profile.aspect_h as i64,
                profile.font_step,
                profile.behavior,
            ],
        )?;
        Ok(())
    }

    pub fn get_virtual_screen_profile(
        &self,
        profile_id: &str,
    ) -> Result<Option<VirtualScreenProfileRecord>, LedgerError> {
        let row = self
            .conn
            .query_row(
                "SELECT profile_id, device_key, orientation, base_width, aspect_w, aspect_h, font_step, behavior
                 FROM virtual_screen_profiles WHERE profile_id = ?1",
                params![profile_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, u32>(3)?,
                        r.get::<_, u32>(4)?,
                        r.get::<_, u32>(5)?,
                        r.get::<_, i32>(6)?,
                        r.get::<_, String>(7)?,
                    ))
                },
            )
            .optional()?;

        match row {
            None => Ok(None),
            Some((
                profile_id,
                device_key,
                orient_s,
                base_width,
                aspect_w,
                aspect_h,
                font_step,
                behavior,
            )) => Ok(Some(VirtualScreenProfileRecord {
                profile_id,
                device_key,
                orientation: orientation_from_str(&orient_s)?,
                base_width,
                aspect_w,
                aspect_h,
                font_step,
                behavior,
            })),
        }
    }

    pub fn record_window_placement_atomic(
        &mut self,
        screen_id: u32,
        record: &PlacedWindowRecord,
        modes: &[SavedDisplayModeRecord],
    ) -> Result<(), LedgerError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO virtual_display_recovery (display_id) VALUES (?1)",
            params![screen_id],
        )?;
        for mode in modes {
            tx.execute(
                "INSERT INTO saved_display_modes (display_id, mode_json, saved_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(display_id) DO NOTHING",
                params![mode.display_id as i64, mode.mode_json, mode.saved_at],
            )?;
        }
        tx.execute(
            "INSERT INTO placed_windows
                (id, screen_id, pid, window_id, orig_x, orig_y, orig_w, orig_h, was_fullscreen, was_minimized, font_delta, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(id) DO UPDATE SET
                screen_id = excluded.screen_id,
                font_delta = placed_windows.font_delta + excluded.font_delta,
                updated_at = excluded.updated_at",
            params![
                record.id,
                screen_id as i64,
                record.pid,
                record.window_id as i64,
                record.orig_x,
                record.orig_y,
                record.orig_w,
                record.orig_h,
                if record.was_fullscreen { 1i64 } else { 0i64 },
                if record.was_minimized { 1i64 } else { 0i64 },
                record.font_delta,
                record.updated_at,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn record_virtual_display(&mut self, display_id: u32) -> Result<(), LedgerError> {
        self.conn.execute(
            "INSERT INTO virtual_display_recovery (display_id, retired) VALUES (?1, 0)
             ON CONFLICT(display_id) DO UPDATE SET retired = 0",
            params![display_id],
        )?;
        Ok(())
    }

    pub fn ensure_virtual_display_tracked(&mut self, display_id: u32) -> Result<(), LedgerError> {
        self.conn.execute(
            "INSERT OR IGNORE INTO virtual_display_recovery (display_id) VALUES (?1)",
            params![display_id],
        )?;
        Ok(())
    }

    pub fn mark_virtual_display_retired(&mut self, display_id: u32) -> Result<(), LedgerError> {
        self.conn.execute(
            "UPDATE virtual_display_recovery SET retired = 1 WHERE display_id = ?1",
            params![display_id],
        )?;
        Ok(())
    }

    pub fn adjust_window_font_delta(&mut self, id: &str, delta: i32) -> Result<(), LedgerError> {
        let updated = self.conn.execute(
            "UPDATE placed_windows SET font_delta = font_delta + ?1 WHERE id = ?2",
            params![delta, id],
        )?;
        if updated != 1 {
            return Err(LedgerError::InvalidData(format!(
                "missing placed window {id}"
            )));
        }
        Ok(())
    }

    pub fn build_recovery_plan(&self) -> Result<Vec<RecoveryStep>, LedgerError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, screen_id, pid, window_id, orig_x, orig_y, orig_w, orig_h, was_fullscreen, was_minimized, font_delta, updated_at
             FROM placed_windows
             ORDER BY updated_at DESC, id DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(PlacedWindowRecord {
                id: row.get(0)?,
                screen_id: row.get(1)?,
                pid: row.get(2)?,
                window_id: row.get(3)?,
                orig_x: row.get(4)?,
                orig_y: row.get(5)?,
                orig_w: row.get(6)?,
                orig_h: row.get(7)?,
                was_fullscreen: row.get::<_, i64>(8)? != 0,
                was_minimized: row.get::<_, i64>(9)? != 0,
                font_delta: row.get(10)?,
                updated_at: row.get(11)?,
            })
        })?;

        let mut windows = Vec::new();
        for row in rows {
            windows.push(row?);
        }

        let mut steps = Vec::new();
        for w in &windows {
            if w.font_delta != 0 {
                steps.push(RecoveryStep::UndoFontDelta {
                    pid: w.pid,
                    window_id: w.window_id,
                    steps: -w.font_delta,
                });
            }
        }
        for w in windows {
            steps.push(RecoveryStep::RestoreWindowFrame(w));
        }

        let mut mode_stmt = self.conn.prepare(
            "SELECT display_id, mode_json, saved_at FROM saved_display_modes ORDER BY display_id ASC",
        )?;
        let mode_rows = mode_stmt.query_map([], |row| {
            Ok(SavedDisplayModeRecord {
                display_id: row.get(0)?,
                mode_json: row.get(1)?,
                saved_at: row.get(2)?,
            })
        })?;
        for mode in mode_rows {
            steps.push(RecoveryStep::RestoreDisplayMode(mode?));
        }

        let mut display_stmt = self.conn.prepare(
            "SELECT display_id FROM virtual_display_recovery WHERE retired = 0 ORDER BY display_id",
        )?;
        let display_ids = display_stmt.query_map([], |row| row.get::<_, u32>(0))?;
        for display_id in display_ids {
            steps.push(RecoveryStep::RetireVirtualDisplay {
                screen_id: display_id?,
            });
        }

        Ok(steps)
    }

    pub fn mark_window_restored(&mut self, id: &str) -> Result<(), LedgerError> {
        self.conn
            .execute("DELETE FROM placed_windows WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn defer_missing_window(
        &mut self,
        record: &PlacedWindowRecord,
        deferred_at: i64,
    ) -> Result<(), LedgerError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO deferred_windows
                (id, screen_id, pid, window_id, orig_x, orig_y, orig_w, orig_h, was_fullscreen, was_minimized, font_delta, deferred_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(id) DO UPDATE SET
                orig_x = excluded.orig_x,
                orig_y = excluded.orig_y,
                orig_w = excluded.orig_w,
                orig_h = excluded.orig_h,
                was_fullscreen = excluded.was_fullscreen,
                was_minimized = excluded.was_minimized,
                font_delta = excluded.font_delta,
                deferred_at = excluded.deferred_at",
            params![
                record.id,
                record.screen_id as i64,
                record.pid,
                record.window_id as i64,
                record.orig_x,
                record.orig_y,
                record.orig_w,
                record.orig_h,
                if record.was_fullscreen { 1i64 } else { 0i64 },
                if record.was_minimized { 1i64 } else { 0i64 },
                record.font_delta,
                deferred_at,
            ],
        )?;
        tx.execute(
            "DELETE FROM placed_windows WHERE id = ?1",
            params![record.id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn find_matching_deferred_window(
        &self,
        pid: i32,
        width: f64,
        height: f64,
    ) -> Result<Option<PlacedWindowRecord>, LedgerError> {
        let found: Option<PlacedWindowRecord> = self
            .conn
            .query_row(
                "SELECT id, screen_id, pid, window_id, orig_x, orig_y, orig_w, orig_h, was_fullscreen, was_minimized, font_delta, deferred_at
                 FROM deferred_windows
                 WHERE pid = ?1 AND ABS(orig_w - ?2) <= 2.0 AND ABS(orig_h - ?3) <= 2.0
                 ORDER BY deferred_at DESC
                 LIMIT 1",
                params![pid, width, height],
                |row| {
                    Ok(PlacedWindowRecord {
                        id: row.get(0)?,
                        screen_id: row.get(1)?,
                        pid: row.get(2)?,
                        window_id: row.get(3)?,
                        orig_x: row.get(4)?,
                        orig_y: row.get(5)?,
                        orig_w: row.get(6)?,
                        orig_h: row.get(7)?,
                        was_fullscreen: row.get::<_, i64>(8)? != 0,
                        was_minimized: row.get::<_, i64>(9)? != 0,
                        font_delta: row.get(10)?,
                        updated_at: row.get(11)?,
                    })
                },
            )
            .optional()?;
        Ok(found)
    }

    /// The deferred record of one window, matched by its owner process and its
    /// window id.
    ///
    /// The window id is what makes the match exact: a window id can be reused
    /// by another process, and restoring that other window's frame would move
    /// a window the user never placed. A window that was closed and reopened
    /// comes back with a new id and is therefore not restored; matching by
    /// size instead would restore the wrong window when two windows of the
    /// same application have the same size.
    pub fn find_deferred_window_by_identity(
        &self,
        pid: i32,
        window_id: u32,
    ) -> Result<Option<PlacedWindowRecord>, LedgerError> {
        let found = self.conn.query_row(
            "SELECT id, screen_id, pid, window_id, orig_x, orig_y, orig_w, orig_h, was_fullscreen, was_minimized, font_delta, deferred_at
             FROM deferred_windows WHERE pid = ?1 AND window_id = ?2
             ORDER BY deferred_at DESC LIMIT 1",
            params![pid, window_id as i64],
            |row| Ok(PlacedWindowRecord {
                id: row.get(0)?,
                screen_id: row.get(1)?,
                pid: row.get(2)?,
                window_id: row.get(3)?,
                orig_x: row.get(4)?,
                orig_y: row.get(5)?,
                orig_w: row.get(6)?,
                orig_h: row.get(7)?,
                was_fullscreen: row.get::<_, i64>(8)? != 0,
                was_minimized: row.get::<_, i64>(9)? != 0,
                font_delta: row.get(10)?,
                updated_at: row.get(11)?,
            }),
        ).optional()?;
        Ok(found)
    }

    pub fn mark_deferred_window_restored(&mut self, id: &str) -> Result<(), LedgerError> {
        self.conn
            .execute("DELETE FROM deferred_windows WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn take_matching_deferred_window(
        &mut self,
        pid: i32,
        width: f64,
        height: f64,
    ) -> Result<Option<PlacedWindowRecord>, LedgerError> {
        let found = self.find_matching_deferred_window(pid, width, height)?;
        if let Some(record) = &found {
            self.mark_deferred_window_restored(&record.id)?;
        }
        Ok(found)
    }

    pub fn clear_saved_display_mode(&mut self, display_id: u32) -> Result<(), LedgerError> {
        self.conn.execute(
            "DELETE FROM saved_display_modes WHERE display_id = ?1",
            params![display_id as i64],
        )?;
        Ok(())
    }

    pub fn get_host_account_binding(&self) -> Result<Option<HostAccountBinding>, LedgerError> {
        self.conn
            .query_row(
                "SELECT owner_id, owner_pubkey_b64, device_id, signal_url, display_name, sharing_enabled, device_cert_json, bound_at
                 FROM host_account_binding WHERE id = 1",
                [],
                |row| {
                    Ok(HostAccountBinding {
                        owner_id: row.get(0)?,
                        owner_pubkey_b64: row.get(1)?,
                        device_id: row.get(2)?,
                        signal_url: row.get(3)?,
                        display_name: row.get(4)?,
                        sharing_enabled: row.get::<_, i64>(5)? != 0,
                        device_cert_json: row.get(6)?,
                        bound_at: row.get(7)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn bind_host_account_clearing_legacy(
        &mut self,
        binding: &HostAccountBinding,
    ) -> Result<(), LedgerError> {
        let existing_owner: Option<String> = self
            .conn
            .query_row(
                "SELECT owner_id FROM host_account_binding WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM trusted_devices", [])?;
        if existing_owner.as_deref() != Some(binding.owner_id.as_str()) {
            tx.execute("DELETE FROM revocation_events", [])?;
        }
        tx.execute(
            "INSERT INTO host_account_binding
             (id, owner_id, owner_pubkey_b64, device_id, signal_url, display_name, sharing_enabled, device_cert_json, bound_at)
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
               owner_id = excluded.owner_id,
               owner_pubkey_b64 = excluded.owner_pubkey_b64,
               device_id = excluded.device_id,
               signal_url = excluded.signal_url,
               display_name = excluded.display_name,
               sharing_enabled = excluded.sharing_enabled,
               device_cert_json = excluded.device_cert_json,
               bound_at = excluded.bound_at",
            params![
                binding.owner_id,
                binding.owner_pubkey_b64,
                binding.device_id,
                binding.signal_url,
                binding.display_name,
                i64::from(binding.sharing_enabled),
                binding.device_cert_json,
                binding.bound_at,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn unbind_host_account(&mut self) -> Result<(), LedgerError> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM host_account_binding", [])?;
        tx.execute("DELETE FROM revocation_events", [])?;
        tx.commit()?;
        Ok(())
    }

    pub fn set_host_sharing_enabled(&mut self, enabled: bool) -> Result<bool, LedgerError> {
        let affected = self.conn.execute(
            "UPDATE host_account_binding SET sharing_enabled = ?1 WHERE id = 1",
            params![i64::from(enabled)],
        )?;
        Ok(affected > 0)
    }

    pub fn update_host_display_name(&mut self, display_name: &str) -> Result<bool, LedgerError> {
        let trimmed = display_name.trim();
        let len = trimmed.chars().count();
        if !(1..=40).contains(&len) {
            return Err(LedgerError::InvalidData(
                "display_name must be 1..=40 characters".into(),
            ));
        }
        let affected = self.conn.execute(
            "UPDATE host_account_binding SET display_name = ?1 WHERE id = 1",
            params![trimmed],
        )?;
        Ok(affected > 0)
    }

    pub fn apply_revocation_events(
        &mut self,
        owner_pubkey: &[u8; 32],
        events: &[RevocationEvent],
    ) -> Result<u64, LedgerError> {
        for ev in events {
            ev.verify(owner_pubkey)?;
        }
        let tx = self.conn.transaction()?;
        for ev in events {
            let json = serde_json::to_string(ev)?;
            tx.execute(
                "INSERT OR IGNORE INTO revocation_events (seq, revoked_device_id, event_json)
                 VALUES (?1, ?2, ?3)",
                params![ev.seq as i64, ev.revoked_device_id, json],
            )?;
        }
        tx.commit()?;
        self.max_revocation_seq()
    }

    pub fn list_revocation_events(&self) -> Result<Vec<RevocationEvent>, LedgerError> {
        let mut stmt = self
            .conn
            .prepare("SELECT event_json FROM revocation_events ORDER BY seq ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            let ev: RevocationEvent = serde_json::from_str(&row?)?;
            out.push(ev);
        }
        Ok(out)
    }

    pub fn max_revocation_seq(&self) -> Result<u64, LedgerError> {
        let max_seq: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM revocation_events",
            [],
            |row| row.get(0),
        )?;
        Ok(max_seq.max(0) as u64)
    }

    pub fn is_account_device_revoked(&self, device_id: &str) -> Result<bool, LedgerError> {
        let found = self
            .conn
            .query_row(
                "SELECT 1 FROM revocation_events WHERE revoked_device_id = ?1 LIMIT 1",
                params![device_id],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persists_trusted_devices_and_revocation() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        let rec = TrustedDeviceRecord {
            device_id: "iphone-17".into(),
            name: "iPhone 17 Pro".into(),
            platform: DevicePlatform::Ios,
            pubkey_pem: vec![1, 2, 3, 4],
            created_at: 1000,
            last_seen_at: 1005,
            revoked: false,
        };
        store.upsert_trusted_device(&rec).unwrap();
        assert_eq!(store.is_device_revoked("iphone-17").unwrap(), Some(false));
        assert_eq!(store.list_trusted_devices().unwrap(), vec![rec.clone()]);

        assert!(store.revoke_device("iphone-17").unwrap());
        assert_eq!(store.is_device_revoked("iphone-17").unwrap(), Some(true));
        assert_eq!(store.is_device_revoked("unknown").unwrap(), None);
    }

    fn paired(store: &mut LedgerStore, scope: &str, id: &str, key: &[u8]) {
        store
            .upsert_trusted_device(&TrustedDeviceRecord {
                device_id: format!("{scope}{id}"),
                name: "Mac".into(),
                platform: DevicePlatform::MacOs,
                pubkey_pem: key.to_vec(),
                created_at: 1,
                last_seen_at: 1,
                revoked: false,
            })
            .unwrap();
    }

    /// Access per device, oldest first, named by the keys the tests use.
    fn access(store: &mut LedgerStore, hosts: &[&[u8]]) -> Vec<(String, NetworkAccess)> {
        let hosts: Vec<Vec<u8>> = hosts.iter().map(|key| key.to_vec()).collect();
        store
            .sync_network_devices("a:", &hosts)
            .unwrap()
            .into_iter()
            .map(|device| {
                let keys: Vec<_> = device
                    .keys
                    .iter()
                    .map(|key| String::from_utf8_lossy(key))
                    .collect();
                (keys.join("+"), device.access)
            })
            .collect()
    }

    fn entry(keys: &str, access: NetworkAccess) -> (String, NetworkAccess) {
        (keys.into(), access)
    }

    fn decide(store: &mut LedgerStore, key: &[u8], access: NetworkAccess, ports: Option<&[u16]>) {
        assert!(
            store
                .set_network_access("a:", &peer_id(key), access, ports)
                .unwrap()
        );
    }

    fn card(store: &mut LedgerStore, keys: &[&[u8]], name: &str) {
        let keys: Vec<Vec<u8>> = keys.iter().map(|key| key.to_vec()).collect();
        store.record_network_card("a:", &keys, name).unwrap();
    }

    fn forward(local_port: u16, key: &[u8], remote_port: u16) -> NetworkForwardRecord {
        NetworkForwardRecord {
            local_port,
            peer_id: peer_id(key),
            remote_port,
        }
    }

    #[test]
    fn pairing_alone_decides_nothing_and_decisions_belong_to_one_service() {
        use NetworkAccess::{Allowed, Automatic};
        let mut store = LedgerStore::open_in_memory().unwrap();
        paired(&mut store, "a:", "mac", b"ctrl");
        assert_eq!(
            access(&mut store, &[b"host"]),
            [entry("host", Automatic), entry("ctrl", Automatic)]
        );
        assert!(!store.network_allows_all("a:").unwrap());

        decide(&mut store, b"host", Allowed, Some(&[22]));
        store.set_network_allows_all("a:", true).unwrap();
        assert!(store.network_allows_all("a:").unwrap());
        assert_eq!(access(&mut store, &[b"host"])[0].1, Allowed);
        // Neither carries over to another server or key.
        let elsewhere = store
            .sync_network_devices("b:", &[b"host".to_vec()])
            .unwrap();
        assert_eq!(elsewhere.len(), 1);
        assert_eq!(elsewhere[0].access, Automatic);
        assert!(!store.network_allows_all("b:").unwrap());

        // An entry lives as long as its pairing.
        assert_eq!(access(&mut store, &[]), [entry("ctrl", Automatic)]);
        assert_eq!(access(&mut store, &[b"host"])[1], entry("host", Automatic));
        assert!(!store.set_network_access("a:", "?", Allowed, None).unwrap());
    }

    #[test]
    fn revoking_a_pairing_counts_only_for_its_own_service() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        for scope in ["a:", "b:"] {
            paired(&mut store, scope, "mac", b"ctrl");
            store.sync_network_devices(scope, &[]).unwrap();
        }
        store.revoke_device("a:mac").unwrap();
        assert_eq!(
            access(&mut store, &[]),
            [entry("ctrl", NetworkAccess::Revoked)]
        );
        let other = store.sync_network_devices("b:", &[]).unwrap();
        assert_eq!(other[0].access, NetworkAccess::Automatic);
        assert_eq!(store.is_device_revoked("b:mac").unwrap(), Some(false));
    }

    #[test]
    fn revoked_access_returns_only_by_a_decision_about_that_device() {
        use NetworkAccess::{Allowed, Automatic, Revoked};
        let mut store = LedgerStore::open_in_memory().unwrap();
        // One pairing was revoked before anybody looked at the network.
        for (id, key) in [("early", b"early" as &[u8]), ("mac", b"ctrl")] {
            paired(&mut store, "a:", id, key);
        }
        store.revoke_device("a:early").unwrap();
        access(&mut store, &[b"host"]);
        // The card shows that both pairings are the same device. Revoking one
        // ends the access that was given to the other.
        card(&mut store, &[b"host", b"ctrl"], "Studio");
        decide(&mut store, b"host", Allowed, None);
        store
            .add_network_forward("a:", &forward(42001, b"host", 445))
            .unwrap();
        assert!(store.revoke_device("a:mac").unwrap());
        assert_eq!(store.list_network_forwards("a:").unwrap(), []);

        store.set_network_allows_all("a:", true).unwrap();
        for (id, key) in [("early", b"early" as &[u8]), ("mac", b"ctrl")] {
            paired(&mut store, "a:", id, key);
        }
        paired(&mut store, "a:", "new", b"new");
        assert_eq!(
            access(&mut store, &[b"host"]),
            [
                entry("host+ctrl", Revoked),
                entry("early", Revoked),
                entry("new", Automatic),
            ]
        );
        decide(&mut store, b"early", Allowed, None);
        assert_eq!(access(&mut store, &[b"host"])[1].1, Allowed);
    }

    #[test]
    fn revoking_a_computer_that_never_showed_its_card_closes_all_it_could_be() {
        use NetworkAccess::{Allowed, Automatic, Revoked};
        let mut store = LedgerStore::open_in_memory().unwrap();
        for (id, key) in [
            ("mac", b"ctrl" as &[u8]),
            ("shown", b"shown"),
            ("own", b"own"),
        ] {
            paired(&mut store, "a:", id, key);
        }
        store
            .upsert_trusted_device(&TrustedDeviceRecord {
                device_id: "a:phone".into(),
                name: "iPhone".into(),
                platform: DevicePlatform::Ios,
                pubkey_pem: b"phone".to_vec(),
                created_at: 1,
                last_seen_at: 1,
                revoked: false,
            })
            .unwrap();
        // This computer may control all three, and one of them has said that it
        // is also the one that may control this computer.
        let hosts: [&[u8]; 3] = [b"host", b"other", b"studio"];
        access(&mut store, &hosts);
        card(&mut store, &[b"studio", b"shown"], "Studio");
        decide(&mut store, b"host", Allowed, Some(&[22]));
        let fixed = forward(42001, b"host", 445);
        store.add_network_forward("a:", &fixed).unwrap();
        store.set_network_allows_all("a:", true).unwrap();
        let mut expected = [
            entry("host", Allowed),
            entry("other", Automatic),
            entry("studio+shown", Automatic),
            entry("ctrl", Automatic),
            entry("own", Automatic),
            entry("phone", Automatic),
        ];
        assert_eq!(access(&mut store, &hosts), expected);

        // Nobody else can be a phone, or a device that has shown its card.
        for (id, index) in [("a:phone", 5), ("a:shown", 2)] {
            store.revoke_device(id).unwrap();
            expected[index].1 = Revoked;
            assert_eq!(access(&mut store, &hosts), expected);
        }
        // This one could be either of the two that only this computer controls.
        store.revoke_device("a:mac").unwrap();
        for index in [0, 1, 3] {
            expected[index].1 = Revoked;
        }
        assert_eq!(access(&mut store, &hosts), expected);
        // If it was none of them, allowing them again restores everything.
        assert_eq!(store.list_network_forwards("a:").unwrap(), [fixed]);

        // What was not open at that moment is a later decision.
        store.set_network_allows_all("a:", false).unwrap();
        access(&mut store, &[b"host", b"later"]);
        store.revoke_device("a:own").unwrap();
        let later = access(&mut store, &[b"host", b"later"]);
        assert!(later.contains(&entry("later", Automatic)));

        // It makes no difference whether anybody has looked at the network
        // between the pairing and its end.
        store.set_network_allows_all("a:", true).unwrap();
        paired(&mut store, "a:", "quick", b"quick");
        store.revoke_device("a:quick").unwrap();
        let after = access(&mut store, &[b"host", b"later"]);
        assert!(after.contains(&entry("later", Revoked)));
        assert!(after.contains(&entry("quick", Revoked)));
    }

    #[test]
    fn removing_a_computer_again_takes_back_what_was_let_out_to_it() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        store.set_network_allows_all("a:", true).unwrap();
        paired(&mut store, "a:", "mac", b"ctrl");
        access(&mut store, &[b"host"]);
        store.revoke_device("a:mac").unwrap();
        let host = crate::network::peer_id(b"host");
        store.approve_network_ssh_out("a:", &host).unwrap();
        // It pairs again with new keys, and is removed again.
        paired(&mut store, "a:", "mac2", b"ctrl2");
        store.revoke_device("a:mac2").unwrap();
        let devices = store.sync_network_devices("a:", &[b"host".to_vec()]);
        assert!(devices.unwrap().iter().all(|device| !device.ssh_out));
    }

    #[test]
    fn a_device_cannot_fill_the_ledger_with_keys() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        access(&mut store, &[b"host"]);
        let accepted = (0..=255)
            .filter(|key| {
                let keys = [b"host".to_vec(), vec![*key]];
                store.record_network_card("a:", &keys, "Studio").is_ok()
            })
            .count();
        assert_eq!(accepted, MAX_DEVICE_KEYS - 1);
        let devices = store
            .sync_network_devices("a:", &[b"host".to_vec()])
            .unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].keys.len(), MAX_DEVICE_KEYS);
    }

    #[test]
    fn a_revoked_device_never_keeps_ports_whatever_set_them() {
        use NetworkAccess::{Allowed, Revoked};
        let mut store = LedgerStore::open_in_memory().unwrap();
        paired(&mut store, "a:", "mac", b"ctrl");
        access(&mut store, &[b"host"]);
        let entry = |store: &mut LedgerStore| {
            store
                .sync_network_devices("a:", &[b"host".to_vec()])
                .unwrap()
                .into_iter()
                .find(|device| device.keys.contains(&b"host".to_vec()))
                .unwrap()
        };
        decide(&mut store, b"host", Allowed, Some(&[22, 445]));
        assert_eq!(entry(&mut store).ports, Some(vec![22, 445]));

        // Whatever a caller leaves behind, a revoked entry has no ports.
        assert!(
            store
                .set_network_access("a:", &peer_id(b"host"), Revoked, Some(&[22]))
                .unwrap()
        );
        assert_eq!(entry(&mut store).ports, None);
        decide(&mut store, b"host", Allowed, Some(&[22, 445]));
        assert_eq!(entry(&mut store).access, Allowed);

        // And a card that meets a revoked key gives it none either.
        store.revoke_device("a:mac").unwrap();
        card(&mut store, &[b"host", b"ctrl"], "Studio");
        let after = entry(&mut store);
        assert_eq!((after.access, after.ports), (Revoked, None));
    }

    #[test]
    fn a_card_that_shows_a_revoked_key_ends_access() {
        use NetworkAccess::{Allowed, Revoked};
        let mut store = LedgerStore::open_in_memory().unwrap();
        // The same key is still paired on another service. That changes nothing.
        paired(&mut store, "a:", "mac", b"ctrl");
        paired(&mut store, "b:", "mac", b"ctrl");
        access(&mut store, &[b"host"]);
        store.revoke_device("a:mac").unwrap();
        decide(&mut store, b"host", Allowed, None);
        card(&mut store, &[b"host", b"ctrl"], "Studio");
        assert_eq!(
            access(&mut store, &[b"host"]),
            [entry("host+ctrl", Revoked)]
        );
        // Now the owner knows which device it is, so a new decision stands.
        decide(&mut store, b"host", Allowed, None);
        card(&mut store, &[b"host", b"ctrl"], "Studio");
        assert_eq!(access(&mut store, &[b"host"])[0].1, Allowed);
    }

    #[test]
    fn two_pairings_of_the_same_device_become_one_entry() {
        use NetworkAccess::{Allowed, Automatic, Revoked};
        type Decision<'a> = (NetworkAccess, Option<&'a [u16]>);
        let cases: [[Decision; 3]; 7] = [
            // Everything the owner allowed either way.
            [
                (Allowed, Some(&[22])),
                (Allowed, Some(&[80, 22])),
                (Allowed, Some(&[22, 80])),
            ],
            [(Allowed, Some(&[22])), (Allowed, None), (Allowed, None)],
            // An explicit decision is narrower than the switch.
            [
                (Automatic, None),
                (Allowed, Some(&[22])),
                (Allowed, Some(&[22])),
            ],
            [
                (Allowed, Some(&[22])),
                (Automatic, None),
                (Allowed, Some(&[22])),
            ],
            [(Automatic, None), (Automatic, None), (Automatic, None)],
            // Taking access away always wins.
            [(Allowed, None), (Revoked, None), (Revoked, None)],
            [(Revoked, None), (Automatic, None), (Revoked, None)],
        ];
        for [first, second, expected] in cases {
            let mut store = LedgerStore::open_in_memory().unwrap();
            paired(&mut store, "a:", "mac", b"ctrl");
            access(&mut store, &[b"host"]);
            for entry in [
                forward(42001, b"host", 22),
                forward(42002, b"ctrl", 22),
                forward(42003, b"ctrl", 80),
            ] {
                store.add_network_forward("a:", &entry).unwrap();
            }
            decide(&mut store, b"host", first.0, first.1);
            decide(&mut store, b"ctrl", second.0, second.1);
            card(&mut store, &[b"ctrl", b"host"], "Studio");
            let devices = store
                .sync_network_devices("a:", &[b"host".to_vec()])
                .unwrap();
            assert_eq!(devices.len(), 1);
            assert_eq!(devices[0].peer_id, peer_id(b"host"));
            assert_eq!((devices[0].access, devices[0].ports.as_deref()), expected);
            assert_eq!(devices[0].keys.len(), 2);
            let forwards = store.list_network_forwards("a:").unwrap();
            if expected.0 == Revoked {
                assert_eq!(forwards, []);
            } else {
                // Every port that was fixed stays what it was.
                assert_eq!(
                    forwards,
                    [
                        forward(42001, b"host", 22),
                        forward(42002, b"host", 22),
                        forward(42003, b"host", 80)
                    ]
                );
            }
        }
    }

    #[test]
    fn hostnames_come_from_the_card_once_and_stay_unique() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        let hosts: Vec<Vec<u8>> = [b"one", b"two", b"six"].map(|key| key.to_vec()).to_vec();
        store.sync_network_devices("a:", &hosts).unwrap();
        for (key, name) in [
            (b"one", "Studio"),
            (b"two", "studio"),
            (b"six", "工作室"),
            // A new name does not change addresses people already use.
            (b"one", "Office"),
        ] {
            card(&mut store, &[key], name);
        }
        card(&mut store, &[b"stranger"], "Stranger");
        let hostnames: Vec<_> = store
            .sync_network_devices("a:", &hosts)
            .unwrap()
            .into_iter()
            .map(|device| device.hostname.unwrap())
            .collect();
        assert_eq!(hostnames, ["studio", "studio-2", "device"]);
    }

    #[test]
    fn forwards_need_a_known_device_and_a_free_port() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        let ssh = forward(42001, b"host", 22);
        assert!(store.add_network_forward("a:", &ssh).is_err());
        access(&mut store, &[b"host"]);
        store.add_network_forward("a:", &ssh).unwrap();
        assert!(store.network_port_taken(42001).unwrap());
        assert!(!store.network_port_taken(42002).unwrap());
        assert!(!store.remove_network_forward("b:", 42001).unwrap());
        assert!(store.remove_network_forward("a:", 42001).unwrap());
        assert!(!store.network_port_taken(42001).unwrap());
    }

    #[test]
    fn persists_windows_trusted_device_platform() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        let device = TrustedDeviceRecord {
            device_id: "windows-1".into(),
            name: "Windows PC".into(),
            platform: DevicePlatform::Windows,
            pubkey_pem: vec![1, 2, 3],
            created_at: 1000,
            last_seen_at: 1005,
            revoked: false,
        };
        store.upsert_trusted_device(&device).unwrap();
        assert_eq!(store.list_trusted_devices().unwrap(), vec![device]);
    }

    #[test]
    fn persists_virtual_screen_profiles_and_saved_display_modes() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        let profile = VirtualScreenProfileRecord {
            profile_id: "iphone:portrait".into(),
            device_key: "iphone".into(),
            orientation: Orientation::Portrait,
            base_width: 540,
            aspect_w: 9,
            aspect_h: 19,
            font_step: 2,
            behavior: "fill".into(),
        };
        store.upsert_virtual_screen_profile(&profile).unwrap();
        assert_eq!(
            store
                .get_virtual_screen_profile("iphone:portrait")
                .unwrap()
                .as_ref(),
            Some(&profile)
        );
    }

    #[test]
    fn recovery_orders_font_undo_and_marks_closed_windows_deferred() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        let modes = [SavedDisplayModeRecord {
            display_id: 1,
            mode_json: r#"{"width":2560,"height":1440,"hz":60}"#.into(),
            saved_at: 2000,
        }];
        let win_a = PlacedWindowRecord {
            id: "w1".into(),
            screen_id: 99,
            pid: 500,
            window_id: 101,
            orig_x: 100.0,
            orig_y: 80.0,
            orig_w: 1200.0,
            orig_h: 800.0,
            was_fullscreen: false,
            was_minimized: false,
            font_delta: 2,
            updated_at: 2001,
        };
        let win_b = PlacedWindowRecord {
            id: "w2".into(),
            screen_id: 99,
            pid: 501,
            window_id: 102,
            orig_x: 200.0,
            orig_y: 120.0,
            orig_w: 900.0,
            orig_h: 700.0,
            was_fullscreen: true,
            was_minimized: false,
            font_delta: 0,
            updated_at: 2002,
        };

        store
            .record_window_placement_atomic(99, &win_a, &modes)
            .unwrap();
        store
            .record_window_placement_atomic(99, &win_b, &[])
            .unwrap();

        let plan = store.build_recovery_plan().unwrap();
        assert_eq!(
            plan,
            vec![
                RecoveryStep::UndoFontDelta {
                    pid: 500,
                    window_id: 101,
                    steps: -2,
                },
                RecoveryStep::RestoreWindowFrame(win_b.clone()),
                RecoveryStep::RestoreWindowFrame(win_a.clone()),
                RecoveryStep::RestoreDisplayMode(modes[0].clone()),
                RecoveryStep::RetireVirtualDisplay { screen_id: 99 },
            ]
        );

        store.mark_window_restored("w1").unwrap();
        store.mark_window_restored("w2").unwrap();
        store.clear_saved_display_mode(1).unwrap();
        store.mark_virtual_display_retired(99).unwrap();
        assert!(store.build_recovery_plan().unwrap().is_empty());

        // Second placement on existing id must NOT clobber original physical frame;
        // missing window deferred + matched when window reappears.
        let win_virtual_move = PlacedWindowRecord {
            id: "w-zoom".into(),
            screen_id: 99,
            pid: 700,
            window_id: 201,
            orig_x: 10.0,
            orig_y: 20.0,
            orig_w: 1000.0,
            orig_h: 700.0,
            was_fullscreen: true,
            was_minimized: false,
            font_delta: 2,
            updated_at: 3000,
        };
        store
            .record_window_placement_atomic(99, &win_virtual_move, &[])
            .unwrap();
        let font_zoom_again = PlacedWindowRecord {
            orig_x: 0.0,
            orig_y: 24.0,
            orig_w: 540.0,
            orig_h: 1140.0,
            was_fullscreen: false,
            font_delta: 1,
            updated_at: 3001,
            ..win_virtual_move.clone()
        };
        store
            .record_window_placement_atomic(99, &font_zoom_again, &[])
            .unwrap();
        let plan_zoom = store.build_recovery_plan().unwrap();
        assert_eq!(
            plan_zoom[0],
            RecoveryStep::UndoFontDelta {
                pid: 700,
                window_id: 201,
                steps: -3
            }
        );
        if let RecoveryStep::RestoreWindowFrame(rec) = &plan_zoom[1] {
            assert_eq!(rec.orig_x, 10.0);
            assert_eq!(rec.orig_w, 1000.0);
            assert!(rec.was_fullscreen);
            store.defer_missing_window(rec, 3005).unwrap();
        } else {
            panic!("expected RestoreWindowFrame");
        }
        assert!(
            store
                .take_matching_deferred_window(700, 540.0, 1140.0)
                .unwrap()
                .is_none()
        );
        let restored = store
            .take_matching_deferred_window(700, 1000.0, 700.0)
            .unwrap()
            .expect("matching reopened window must dequeue from deferred_windows");
        assert_eq!(restored.orig_x, 10.0);
    }

    #[test]
    fn virtual_displays_remain_tracked_until_retired_and_can_be_reused() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        store.record_virtual_display(99).unwrap();
        assert_eq!(
            store.build_recovery_plan().unwrap(),
            vec![RecoveryStep::RetireVirtualDisplay { screen_id: 99 },]
        );
        let window = PlacedWindowRecord {
            id: "w1".into(),
            screen_id: 99,
            pid: 1,
            window_id: 2,
            orig_x: 0.0,
            orig_y: 0.0,
            orig_w: 100.0,
            orig_h: 100.0,
            was_fullscreen: false,
            was_minimized: false,
            font_delta: 0,
            updated_at: 1,
        };
        store
            .record_window_placement_atomic(99, &window, &[])
            .unwrap();
        store.mark_virtual_display_retired(99).unwrap();
        let mut store = LedgerStore::init(store.conn).unwrap();
        assert_eq!(
            store.build_recovery_plan().unwrap(),
            vec![RecoveryStep::RestoreWindowFrame(window.clone()),]
        );
        store.record_virtual_display(99).unwrap();
        assert_eq!(
            store.build_recovery_plan().unwrap(),
            vec![
                RecoveryStep::RestoreWindowFrame(window),
                RecoveryStep::RetireVirtualDisplay { screen_id: 99 },
            ]
        );
    }

    #[test]
    fn binding_host_account_clears_legacy_trusted_devices_and_tracks_monotonic_revocations() {
        use crate::account::{
            DeviceCapabilities, DeviceCertParams, DeviceCertificate, OwnerId, RevocationEvent,
        };
        use crate::auth::{DeviceSubkeyVerifyingKey, MasterIdentity};
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD;

        let mut store = LedgerStore::open_in_memory().unwrap();
        store
            .upsert_trusted_device(&TrustedDeviceRecord {
                device_id: "old-iphone".into(),
                name: "Old iPhone".into(),
                platform: DevicePlatform::Ios,
                pubkey_pem: vec![1, 2, 3],
                created_at: 100,
                last_seen_at: 100,
                revoked: false,
            })
            .unwrap();
        assert_eq!(store.list_trusted_devices().unwrap().len(), 1);

        let owner = MasterIdentity::generate();
        let owner_id = OwnerId::from_owner_pubkey(&owner.public_key_bytes());
        let cert = DeviceCertificate::sign(
            &owner,
            DeviceCertParams {
                cert_version: 1,
                device_id: "dev_mac_1".into(),
                device_pubkey: DeviceSubkeyVerifyingKey::Ed25519([3u8; 32]),
                host_pubkey_b64: Some(STANDARD.encode([4u8; 32])),
                platform: DevicePlatform::MacOs,
                capabilities: DeviceCapabilities {
                    can_be_controlled: true,
                    can_control: true,
                },
                issued_at_unix: 100,
            },
        );
        let binding = HostAccountBinding {
            owner_id: owner_id.as_str().to_string(),
            owner_pubkey_b64: STANDARD.encode(owner.public_key_bytes()),
            device_id: "dev_mac_1".into(),
            signal_url: "wss://signal.example.com/ws".into(),
            display_name: "Studio Mac".into(),
            sharing_enabled: true,
            device_cert_json: serde_json::to_string(&cert).unwrap(),
            bound_at: 100,
        };
        store.bind_host_account_clearing_legacy(&binding).unwrap();
        assert!(store.list_trusted_devices().unwrap().is_empty());
        assert_eq!(
            store.get_host_account_binding().unwrap().unwrap().device_id,
            "dev_mac_1"
        );

        let ev1 = RevocationEvent::sign(&owner, 1, "dev_lost".into(), 200);
        assert_eq!(
            store
                .apply_revocation_events(&owner.public_key_bytes(), &[ev1])
                .unwrap(),
            1
        );
        assert!(store.is_account_device_revoked("dev_lost").unwrap());
        assert_eq!(store.max_revocation_seq().unwrap(), 1);
    }
}
