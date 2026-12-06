use std::collections::BTreeSet;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension as _, params};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::protocol::{DevicePlatform, Orientation};

#[derive(Debug, Error)]
pub enum LedgerError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("invalid platform value stored in database: {0}")]
    InvalidPlatform(String),
    #[error("invalid orientation value stored in database: {0}")]
    InvalidOrientation(String),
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
    }
}

fn platform_from_str(s: &str) -> Result<DevicePlatform, LedgerError> {
    match s {
        "ios" => Ok(DevicePlatform::Ios),
        "ipad_os" => Ok(DevicePlatform::IpadOs),
        "android" => Ok(DevicePlatform::Android),
        "mac_os" => Ok(DevicePlatform::MacOs),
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
        let mut screen_ids = BTreeSet::new();
        for row in rows {
            let rec = row?;
            screen_ids.insert(rec.screen_id);
            windows.push(rec);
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

        for screen_id in screen_ids {
            steps.push(RecoveryStep::RetireVirtualDisplay { screen_id });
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

    pub fn take_matching_deferred_window(
        &mut self,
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
        if let Some(rec) = &found {
            self.conn.execute(
                "DELETE FROM deferred_windows WHERE id = ?1",
                params![rec.id],
            )?;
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
}
