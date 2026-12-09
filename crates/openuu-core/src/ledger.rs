use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rusqlite::{Connection, OptionalExtension as _, params};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::account::{AccountError, RevocationEvent};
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

    pub fn revoke_device(&mut self, device_id: &str) -> Result<bool, LedgerError> {
        let affected = self.conn.execute(
            "UPDATE trusted_devices SET revoked = 1 WHERE device_id = ?1",
            params![device_id],
        )?;
        Ok(affected > 0)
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
