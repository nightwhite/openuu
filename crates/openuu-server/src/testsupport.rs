//! Test support: per-test PostgreSQL databases.
//!
//! This module is compiled into the crate unconditionally (not cfg(test)) so that
//! integration tests of this crate AND of dependent crates (openuu-hostd spawns an
//! in-process signal server in its own integration tests) can share one implementation.
//! It is not part of the public API surface and is doc(hidden).
//!
//! Strategy: every call to [`TestDatabase::new`] creates a fresh database
//! `openuu_test_<pid>_<counter>_<rand>` on the server pointed at by
//! `OPENUU_TEST_DATABASE_URL` (default `postgres://postgres@127.0.0.1/postgres`,
//! which matches both the shared dev container and the CI runner provisioning),
//! runs the schema migrations in it, and hands out a storage handle.
//! Dropping the handle waits for the cleanup worker to remove the database, including
//! during panic unwinding. An abruptly killed test process cannot run destructors.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, mpsc};

use anyhow::{Context as _, Result};
use sqlx::PgPool;

use crate::storage::SignalStorage;

static TEST_DB_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Drop cannot await on the test's runtime, so a separate thread runs the cleanup
/// and acknowledges it before the test can exit.
type CleanupRequest = (String, String, mpsc::Sender<Result<()>>);
static CLEANUP_TX: OnceLock<mpsc::Sender<CleanupRequest>> = OnceLock::new();

fn cleanup_sender() -> &'static mpsc::Sender<CleanupRequest> {
    CLEANUP_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<CleanupRequest>();
        std::thread::Builder::new()
            .name("openuu-testdb-cleanup".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(_) => return,
                };
                rt.block_on(async move {
                    while let Ok((admin_url, name, done)) = rx.recv() {
                        let result = async {
                            let admin = PgPool::connect(&admin_url)
                                .await
                                .context("reconnect to test database administrator")?;
                            sqlx::query(&format!(
                                "DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"
                            ))
                            .execute(&admin)
                            .await
                            .with_context(|| format!("drop test database {name}"))?;
                            admin.close().await;
                            Ok(())
                        }
                        .await;
                        let _ = done.send(result);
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
    std::env::var("OPENUU_TEST_DATABASE_URL")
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
                "cannot connect to test PostgreSQL: {e}\n\
                 set OPENUU_TEST_DATABASE_URL to a reachable postgres database, e.g.\n\
                 OPENUU_TEST_DATABASE_URL=postgres://postgres@127.0.0.1/postgres"
            )
        });
        let n = TEST_DB_COUNTER.fetch_add(1, Ordering::Relaxed);
        let rand: u32 = rand::random();
        let name = format!("openuu_test_{}_{}_{rand:08x}", std::process::id(), n);
        sqlx::query(&format!("CREATE DATABASE \"{name}\""))
            .execute(&admin)
            .await
            .unwrap_or_else(|e| panic!("failed to create test database {name}: {e}"));

        // sqlx database URLs use the last path segment as the database name; reuse
        // the admin URL's credentials/host/port and swap the database.
        let db_url = replace_db_name(&admin_url, &name);
        let storage = match SignalStorage::connect(&db_url).await {
            Ok(storage) => storage,
            Err(error) => {
                if let Err(cleanup_error) =
                    sqlx::query(&format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"))
                        .execute(&admin)
                        .await
                {
                    eprintln!("failed to clean up test database {name}: {cleanup_error}");
                }
                panic!("failed to migrate/connect test database {name}: {error}");
            }
        };
        admin.close().await;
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
}

impl Drop for TestDatabase {
    fn drop(&mut self) {
        let (done, result) = mpsc::channel();
        if cleanup_sender()
            .send((self.admin_url.clone(), self.name.clone(), done))
            .is_err()
        {
            eprintln!("test database cleanup worker is unavailable: {}", self.name);
            return;
        }
        match result.recv() {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                eprintln!("failed to clean up test database {}: {error:#}", self.name)
            }
            Err(error) => eprintln!(
                "test database cleanup worker failed for {}: {error}",
                self.name
            ),
        }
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
    use super::{TestDatabase, admin_url, replace_db_name};
    use sqlx::PgPool;

    #[tokio::test]
    async fn dropping_test_database_waits_for_cleanup() {
        let db = TestDatabase::new().await;
        let name = db.name().to_owned();
        drop(db);

        let admin = PgPool::connect(&admin_url()).await.unwrap();
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_database WHERE datname = $1)")
                .bind(&name)
                .fetch_one(&admin)
                .await
                .unwrap();
        assert!(!exists, "test database was not dropped: {name}");
    }

    #[test]
    fn replace_db_name_rewrites_path() {
        assert_eq!(
            replace_db_name("postgres://postgres@127.0.0.1/postgres", "openuu_test_1"),
            "postgres://postgres@127.0.0.1/openuu_test_1"
        );
        assert_eq!(
            replace_db_name(
                "postgres://user:pw@host.example.com:5544/postgres?sslmode=disable",
                "openuu_test_x"
            ),
            "postgres://user:pw@host.example.com:5544/openuu_test_x?sslmode=disable"
        );
        assert_eq!(
            replace_db_name("postgres://postgres@127.0.0.1", "openuu_test_1"),
            "postgres://postgres@127.0.0.1/openuu_test_1"
        );
    }
}
