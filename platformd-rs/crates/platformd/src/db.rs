// Control-plane SQLite — direct port of packages/platformd/src/db.ts.
//
// Same `control.sqlite` file, same migration files (copied verbatim
// from packages/platformd/src/migrations/), same schema_meta versioning.
// Migrations are embedded into the binary via include_str! so the
// resulting platformd has no external file dependency at run time.

use anyhow::{Context, Result};
use rusqlite::Connection;
use std::path::Path;

/// Migration files, applied in numeric order. Order matters: the file
/// list IS the ordering, since each migration ends with
/// `UPDATE schema_meta SET value = 'N' WHERE key = 'version';`.
const MIGRATIONS: &[(u32, &str, &str)] = &[
    (1, "0001_init.sql", include_str!("../migrations/0001_init.sql")),
    (2, "0002_secrets_and_bindings.sql", include_str!("../migrations/0002_secrets_and_bindings.sql")),
    (3, "0003_users_and_sessions.sql", include_str!("../migrations/0003_users_and_sessions.sql")),
    (4, "0004_display_tags.sql", include_str!("../migrations/0004_display_tags.sql")),
    (5, "0005_share_tokens.sql", include_str!("../migrations/0005_share_tokens.sql")),
    (6, "0006_anon_and_signup.sql", include_str!("../migrations/0006_anon_and_signup.sql")),
    (7, "0007_instance_route_port.sql", include_str!("../migrations/0007_instance_route_port.sql")),
    (8, "0008_route_host.sql", include_str!("../migrations/0008_route_host.sql")),
];

pub fn open(data_dir: &Path) -> Result<Connection> {
    std::fs::create_dir_all(data_dir)
        .with_context(|| format!("create data dir {}", data_dir.display()))?;
    let path = data_dir.join("control.sqlite");
    let conn = Connection::open(&path)
        .with_context(|| format!("open sqlite {}", path.display()))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    run_migrations(&conn)?;
    Ok(conn)
}

/// In-memory DB for tests and the membrane check. No file on disk.
pub fn open_memory() -> Result<Connection> {
    let conn = Connection::open_in_memory()?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    run_migrations(&conn)?;
    Ok(conn)
}

fn run_migrations(conn: &Connection) -> Result<()> {
    let current = current_version(conn)?;
    for (version, name, sql) in MIGRATIONS {
        if *version <= current {
            continue;
        }
        conn.execute_batch("BEGIN")?;
        match conn.execute_batch(sql) {
            Ok(()) => {
                conn.execute_batch("COMMIT")?;
                tracing::info!(migration = %name, "applied");
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(anyhow::anyhow!("migration {name} failed: {e}"));
            }
        }
    }
    Ok(())
}

fn current_version(conn: &Connection) -> Result<u32> {
    let has_meta: bool = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name='schema_meta'")?
        .query_row([], |row| row.get::<_, String>(0))
        .map(|_| true)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(false),
            other => Err(other),
        })?;
    if !has_meta {
        return Ok(0);
    }
    let v: String = conn
        .query_row("SELECT value FROM schema_meta WHERE key='version'", [], |row| {
            row.get(0)
        })
        .unwrap_or_else(|_| "0".to_string());
    Ok(v.parse().unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_db_runs_all_migrations() {
        let conn = open_memory().unwrap();
        let version: String = conn
            .query_row("SELECT value FROM schema_meta WHERE key='version'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, MIGRATIONS.last().unwrap().0.to_string());
    }

    #[test]
    fn migration_is_idempotent() {
        let dir = tempdir();
        let _ = open(&dir).unwrap();
        let conn = open(&dir).unwrap();
        // Second open should be a no-op; tables should exist.
        let table_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(table_count > 5);
    }

    fn tempdir() -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("darude-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }
}
