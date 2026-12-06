//! Test support: per-test PostgreSQL databases.
//!
//! This module is compiled into the crate unconditionally (not cfg(test)) so that
//! integration tests of this crate AND of dependent crates (rsdesk-hostd spawns an
//! in-process signal server in its own integration tests) can share one implementation.
//! It is not part of the public API surface and is doc(hidden).
//!
//! Strategy: every call to [`TestDatabase::new`] creates a fresh database
//! `rsdesk_test_<pid>_<counter>_<rand>` on the server pointed at by
//! `RSDESK_TEST_DATABASE_URL` (default `postgres://postgres@127.0.0.1/postgres`,
//! which matches both the shared dev container and the CI runner provisioning),
//! runs the schema migrations in it, and hands out a storage handle.
//! [`TestDatabase::drop`] removes the database again; on panic the database leaks
//! harmlessly (cleanup: `psql -c "SELECT pg_terminate_backend(pid) ... "` or simply
//! drop any database matching `rsdesk_test_%`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, mpsc};

use anyhow::{Context as _, Result};
use sqlx::PgPool;

use crate::storage::SignalStorage;

static TEST_DB_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Channel to the cleanup worker: (admin_url, database_name).
///
/// Why not `tokio::spawn` from Drop: test runtimes (either flavor) stop driving
/// tasks the moment the test body finishes, so a task spawned in Drop would never
/// run. Instead a dedicated std::thread with its own current-thread runtime drains
/// drop requests in the background for the whole lifetime of the test process.
static CLEANUP_TX: OnceLock<mpsc::Sender<(String, String)>> = OnceLock::new();

fn cleanup_sender() -> &'static mpsc::Sender<(String, String)> {
    CLEANUP_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<(String, String)>();
        std::thread::Builder::new()
            .name("rsdesk-testdb-cleanup".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(_) => return,
                };
                rt.block_on(async move {
                    while let Ok((admin_url, name)) = rx.recv() {
                        if let Ok(admin) = PgPool::connect(&admin_url).await {
                            let _ = sqlx::query(&format!(
                                "DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"
                            ))
                            .execute(&admin)
                            .await;
                            admin.close().await;
                        }
                    }
                });
            })
            .expect("spawn testdb cleanup thread");
        tx
    })
}

pub const DEFAULT_ADMIN_URL: &str = "postgres://postgres@127.0.0.1/postgres";

/// Resolve the admin/maintenance connection URL used to create test databases.
pub fn admin_url() -> String {
    std::env::var("RSDESK_TEST_DATABASE_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_ADMIN_URL.to_string())
}

#[doc(hidden)]
pub struct TestDatabase {
    name: String,
    admin_url: String,
    database_url: String,
    storage: SignalStorage,
}

impl TestDatabase {
    /// Create a fresh, empty, migrated test database.
    pub async fn new() -> Self {
        let admin_url = admin_url();
        let admin = PgPool::connect(&admin_url).await.unwrap_or_else(|e| {
            panic!(
                "cannot connect to test PostgreSQL at {admin_url}: {e}\n\
                 set RSDESK_TEST_DATABASE_URL to a reachable postgres database, e.g.\n\
                 RSDESK_TEST_DATABASE_URL=postgres://postgres@127.0.0.1/postgres"
            )
        });
        let n = TEST_DB_COUNTER.fetch_add(1, Ordering::Relaxed);
        let rand: u32 = rand::random();
        let name = format!("rsdesk_test_{}_{}_{rand:08x}", std::process::id(), n);
        sqlx::query(&format!("CREATE DATABASE \"{name}\""))
            .execute(&admin)
            .await
            .unwrap_or_else(|e| panic!("failed to create test database {name}: {e}"));
        admin.close().await;

        // sqlx database URLs use the last path segment as the database name; reuse
        // the admin URL's credentials/host/port and swap the database.
        let db_url = replace_db_name(&admin_url, &name);
        let storage = SignalStorage::connect(&db_url)
            .await
            .unwrap_or_else(|e| panic!("failed to migrate/connect test database {name}: {e}"));
        Self {
            name,
            admin_url,
            database_url: db_url,
            storage,
        }
    }

    /// The full connection URL of this test database, for wiring `SignalConfig`.
    pub fn database_url(&self) -> &str {
        &self.database_url
    }

    pub fn storage(&self) -> SignalStorage {
        self.storage.clone()
    }

    /// Database name, for diagnostics.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Drop the test database. Consumes self; called automatically if you drop the
    /// handle asynchronously, but explicit use is preferred so failures surface.
    pub async fn cleanup(self) {
        if let Err(e) = self.drop_database().await {
            eprintln!("warning: failed to drop test database {}: {e}", self.name);
        }
    }

    async fn drop_database(&self) -> Result<()> {
        // Terminate leftover connections (pool clones may still be alive in spawned
        // server tasks of integration tests) and drop. PG 13+ supports WITH (FORCE).
        let admin = PgPool::connect(&self.admin_url)
            .await
            .context("reconnect to admin database")?;
        sqlx::query(&format!(
            "DROP DATABASE IF EXISTS \"{}\" WITH (FORCE)",
            self.name
        ))
        .execute(&admin)
        .await
        .with_context(|| format!("drop database {}", self.name))?;
        admin.close().await;
        Ok(())
    }
}

impl Drop for TestDatabase {
    fn drop(&mut self) {
        // Hand the database to the cleanup worker thread. Best-effort: if the
        // process exits before the worker finishes, the database leaks harmlessly
        // (named rsdesk_test_* for easy bulk cleanup).
        let _ = cleanup_sender().send((self.admin_url.clone(), self.name.clone()));
    }
}

/// Replace the database-name path segment of a postgres URL, preserving
/// credentials, host, port and query parameters. Test databases names are
/// ASCII-only so no URL escaping is needed.
fn replace_db_name(admin_url: &str, db_name: &str) -> String {
    // Split off query string if present.
    let (base, query) = match admin_url.split_once('?') {
        Some((b, q)) => (b.to_string(), format!("?{q}")),
        None => (admin_url.to_string(), String::new()),
    };
    // The database name is everything after the first '/' following the scheme
    // and authority. postgres://user:pass@host:port/dbname
    if let Some(scheme_end) = base.find("://") {
        let rest = &base[scheme_end + 3..];
        if let Some(slash) = rest.find('/') {
            let prefix = &base[..scheme_end + 3 + slash];
            return format!("{prefix}/{db_name}{query}");
        }
        // No path at all: append one.
        return format!("{base}/{db_name}{query}");
    }
    // Not a URL-shaped string (maybe a key=value DSN); fall back to appending,
    // which will fail loudly at connect time if wrong.
    format!("{admin_url}/{db_name}")
}

#[cfg(test)]
mod tests {
    use super::replace_db_name;

    #[test]
    fn replace_db_name_rewrites_path() {
        assert_eq!(
            replace_db_name("postgres://postgres@127.0.0.1/postgres", "rsdesk_test_1"),
            "postgres://postgres@127.0.0.1/rsdesk_test_1"
        );
        assert_eq!(
            replace_db_name(
                "postgres://user:pw@host.example.com:5544/postgres?sslmode=disable",
                "rsdesk_test_x"
            ),
            "postgres://user:pw@host.example.com:5544/rsdesk_test_x?sslmode=disable"
        );
        assert_eq!(
            replace_db_name("postgres://postgres@127.0.0.1", "rsdesk_test_1"),
            "postgres://postgres@127.0.0.1/rsdesk_test_1"
        );
    }
}
