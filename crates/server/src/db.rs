//! SQLite storage: one file, WAL mode, schema migrations embedded in the binary.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use rusqlite::{Connection, OptionalExtension};

/// Schema migrations, applied in order. Never edit a released one; append a new file.
/// The applied count is stored in SQLite's `user_version`.
const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/0001_init.sql"),
    include_str!("../migrations/0002_accounts_and_chat.sql"),
    include_str!("../migrations/0003_avatars.sql"),
    include_str!("../migrations/0004_pictures.sql"),
];

/// Handle to the database. Cheap to clone.
///
/// A single connection behind a mutex is plenty for a friend group; queries run on
/// tokio's blocking pool so they never stall the async runtime.
#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
}

impl Db {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let conn = Connection::open(path)
            .with_context(|| format!("opening database {}", path.display()))?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> anyhow::Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> anyhow::Result<Self> {
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()))?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        migrate(&mut conn)?;
        // Read from their folder at each start, see `store::set_characters`.
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        conn.execute_batch(
            "CREATE TEMP TABLE characters (
                 place INTEGER PRIMARY KEY,
                 name TEXT NOT NULL,
                 picture BLOB NOT NULL
             ) STRICT",
        )?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Run `f` with the connection on the blocking thread pool.
    pub async fn call<T, F>(&self, f: F) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        let conn = self.conn.clone();
        let result = tokio::task::spawn_blocking(move || {
            // A panic while holding the lock can't leave SQLite itself inconsistent
            // (transactions roll back), so recovering a poisoned lock is safe.
            let mut conn = conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            f(&mut conn)
        })
        .await?;
        Ok(result?)
    }

    pub async fn setting(&self, key: &'static str) -> anyhow::Result<Option<String>> {
        self.call(move |c| {
            c.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()
        })
        .await
    }

    pub async fn schema_version(&self) -> anyhow::Result<i64> {
        self.call(|c| c.pragma_query_value(None, "user_version", |r| r.get(0)))
            .await
    }
}

fn migrate(conn: &mut Connection) -> anyhow::Result<()> {
    let applied: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let known = MIGRATIONS.len() as i64;
    if applied > known {
        bail!(
            "database schema is v{applied} but this server only knows up to v{known}; upgrade the server"
        );
    }
    for (index, sql) in MIGRATIONS.iter().enumerate().skip(applied as usize) {
        let version = index as i64 + 1;
        let tx = conn.transaction()?;
        tx.execute_batch(sql)
            .with_context(|| format!("applying migration {version}"))?;
        tx.pragma_update(None, "user_version", version)?;
        tx.commit()?;
        tracing::info!(version, "applied database migration");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn write_ahead_log_stays_small() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nerve.db");
        let db = Db::open(&path).unwrap();
        for i in 0..3000 {
            db.call(move |c| {
                c.execute(
                    "INSERT INTO settings (key, value) VALUES (?1, ?2)",
                    (format!("k{i}"), "x".repeat(1000)),
                )
            })
            .await
            .unwrap();
        }
        let wal = std::fs::metadata(dir.path().join("nerve.db-wal"))
            .unwrap()
            .len();
        let main = std::fs::metadata(&path).unwrap().len();
        assert!(wal < 8 << 20, "WAL grew to {wal} bytes (main db {main})");
        assert!(
            main > 1 << 20,
            "nothing checkpointed into main db ({main} bytes)"
        );
    }

    #[tokio::test]
    async fn fresh_database_is_fully_migrated() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(db.schema_version().await.unwrap(), MIGRATIONS.len() as i64);
        assert_eq!(
            db.setting("server_name").await.unwrap().as_deref(),
            Some("Nerve")
        );
    }

    #[tokio::test]
    async fn reopening_keeps_data_and_does_not_reapply_migrations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nerve.db");

        let db = Db::open(&path).unwrap();
        db.call(|c| {
            c.execute(
                "UPDATE settings SET value = 'Friends' WHERE key = 'server_name'",
                [],
            )
        })
        .await
        .unwrap();
        drop(db);

        let db = Db::open(&path).unwrap();
        assert_eq!(
            db.setting("server_name").await.unwrap().as_deref(),
            Some("Friends")
        );
    }

    #[test]
    fn refuses_database_from_newer_server() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "user_version", 999).unwrap();
        let err = migrate(&mut conn).unwrap_err().to_string();
        assert!(err.contains("upgrade the server"), "{err}");
    }
}
