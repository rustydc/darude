// Control-plane SQLite — direct port of packages/platformd/src/db.ts.
//
// Lives in the broker crate because the broker owns the schema; other
// crates use Db (an Arc<Mutex<Connection>>) for everything else they
// need from the control DB. Migrations are embedded via include_str!
// so the binary has no external file dependency at run time.

use anyhow::{Context, Result};
use rusqlite::Connection;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Shared handle to the control-plane SQLite connection. SQLite
/// serializes writes internally; the Mutex serializes our own
/// borrow-checker concerns. Cheap to clone.
#[derive(Clone)]
pub struct Db(pub Arc<Mutex<Connection>>);

impl Db {
    pub fn open(data_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(data_dir)
            .with_context(|| format!("create data dir {}", data_dir.display()))?;
        let path = data_dir.join("control.sqlite");
        let conn =
            Connection::open(&path).with_context(|| format!("open sqlite {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // NORMAL is safe under WAL: a commit fsyncs the WAL only at
        // checkpoint, not per-transaction, so the hot path (audit flushes,
        // grants) avoids a sync per commit. The only exposure is losing
        // the last few committed transactions on power-loss/OS crash —
        // never on a clean app exit, and never corruption.
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        // Wait rather than erroring if another connection holds the write
        // lock (e.g. a checkpoint racing the flush task).
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        run_migrations(&conn)?;
        Ok(Self(Arc::new(Mutex::new(conn))))
    }

    /// In-memory DB for tests and the membrane check. No file on disk.
    pub fn memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        run_migrations(&conn)?;
        Ok(Self(Arc::new(Mutex::new(conn))))
    }

    /// Run `f` with the locked connection. Held only for the duration
    /// of the closure — keep it short.
    pub fn with<R>(&self, f: impl FnOnce(&Connection) -> R) -> R {
        let g = self.0.lock().expect("db poisoned");
        f(&g)
    }
}

/// Migration files, applied in numeric order. Order matters: each
/// migration ends with `UPDATE schema_meta SET value = 'N' ...`.
const MIGRATIONS: &[(u32, &str, &str)] = &[
    (1, "0001_init.sql", include_str!("../migrations/0001_init.sql")),
    (
        2,
        "0002_secrets_and_bindings.sql",
        include_str!("../migrations/0002_secrets_and_bindings.sql"),
    ),
    (3, "0003_users_and_sessions.sql", include_str!("../migrations/0003_users_and_sessions.sql")),
    (4, "0004_display_tags.sql", include_str!("../migrations/0004_display_tags.sql")),
    (5, "0005_share_tokens.sql", include_str!("../migrations/0005_share_tokens.sql")),
    (6, "0006_anon_and_signup.sql", include_str!("../migrations/0006_anon_and_signup.sql")),
    (7, "0007_instance_route_port.sql", include_str!("../migrations/0007_instance_route_port.sql")),
    (8, "0008_route_host.sql", include_str!("../migrations/0008_route_host.sql")),
    (9, "0009_sturdy_refs.sql", include_str!("../migrations/0009_sturdy_refs.sql")),
    (10, "0010_grain_id.sql", include_str!("../migrations/0010_grain_id.sql")),
    (
        11,
        "0011_instance_deleted_at.sql",
        include_str!("../migrations/0011_instance_deleted_at.sql"),
    ),
    (
        12,
        "0012_drop_capabilities_interface.sql",
        include_str!("../migrations/0012_drop_capabilities_interface.sql"),
    ),
    (13, "0013_scheduled_triggers.sql", include_str!("../migrations/0013_scheduled_triggers.sql")),
    (
        14,
        "0014_scheduled_trigger_method.sql",
        include_str!("../migrations/0014_scheduled_trigger_method.sql"),
    ),
    (15, "0015_interface_schemas.sql", include_str!("../migrations/0015_interface_schemas.sql")),
    (16, "0016_instance_parent.sql", include_str!("../migrations/0016_instance_cluster.sql")),
    (
        17,
        "0017_interface_schema_key_by_id.sql",
        include_str!("../migrations/0017_interface_schema_key_by_id.sql"),
    ),
    (18, "0018_offer_label.sql", include_str!("../migrations/0018_offer_label.sql")),
    (19, "0019_drop_secrets.sql", include_str!("../migrations/0019_drop_secrets.sql")),
    (
        20,
        "0020_drop_audit_model_tokens.sql",
        include_str!("../migrations/0020_drop_audit_model_tokens.sql"),
    ),
    (21, "0021_audit_coalesce.sql", include_str!("../migrations/0021_audit_coalesce.sql")),
    (
        22,
        "0022_package_content_digest.sql",
        include_str!("../migrations/0022_package_content_digest.sql"),
    ),
    (
        23,
        "0023_privileged_isolation.sql",
        include_str!("../migrations/0023_privileged_isolation.sql"),
    ),
    (24, "0024_state_templates.sql", include_str!("../migrations/0024_state_templates.sql")),
    (25, "0025_user_avatars.sql", include_str!("../migrations/0025_user_avatars.sql")),
    (26, "0026_users_in_lattice.sql", include_str!("../migrations/0026_users_in_lattice.sql")),
    (27, "0027_user_kind.sql", include_str!("../migrations/0027_user_kind.sql")),
    (28, "0028_launch_policy.sql", include_str!("../migrations/0028_launch_policy.sql")),
    (
        29,
        "0029_drop_state_templates.sql",
        include_str!("../migrations/0029_drop_state_templates.sql"),
    ),
    (30, "0030_saved_caps.sql", include_str!("../migrations/0030_saved_caps.sql")),
    (31, "0031_shelf_entries.sql", include_str!("../migrations/0031_shelf_entries.sql")),
    (32, "0032_powerbox_requests.sql", include_str!("../migrations/0032_powerbox_requests.sql")),
    (33, "0033_private_egress.sql", include_str!("../migrations/0033_private_egress.sql")),
    (34, "0034_push_subscriptions.sql", include_str!("../migrations/0034_push_subscriptions.sql")),
    (35, "0035_offer_interface.sql", include_str!("../migrations/0035_offer_interface.sql")),
    (36, "0036_egress_domains.sql", include_str!("../migrations/0036_egress_domains.sql")),
    (37, "0037_egress_prompt.sql", include_str!("../migrations/0037_egress_prompt.sql")),
    (38, "0038_shelves.sql", include_str!("../migrations/0038_shelves.sql")),
    (39, "0039_spawn_ledger.sql", include_str!("../migrations/0039_spawn_ledger.sql")),
    (40, "0040_observer_token.sql", include_str!("../migrations/0040_observer_token.sql")),
    (41, "0041_observer_flags.sql", include_str!("../migrations/0041_observer_flags.sql")),
    (42, "0042_saved_cap_name.sql", include_str!("../migrations/0042_saved_cap_name.sql")),
    (43, "0043_egress_routes.sql", include_str!("../migrations/0043_egress_routes.sql")),
    (44, "0044_egress_scopes.sql", include_str!("../migrations/0044_egress_scopes.sql")),
    (45, "0045_drop_egress_routes.sql", include_str!("../migrations/0045_drop_egress_routes.sql")),
    (46, "0046_volumes.sql", include_str!("../migrations/0046_volumes.sql")),
    (47, "0047_volume_watches.sql", include_str!("../migrations/0047_volume_watches.sql")),
    (
        48,
        "0048_capability_restore_key.sql",
        include_str!("../migrations/0048_capability_restore_key.sql"),
    ),
    (
        49,
        "0049_interface_schema_provenance.sql",
        include_str!("../migrations/0049_interface_schema_provenance.sql"),
    ),
    (50, "0050_interface_claims.sql", include_str!("../migrations/0050_interface_claims.sql")),
    (51, "0051_slot_claims.sql", include_str!("../migrations/0051_slot_claims.sql")),
    (52, "0052_principal_profiles.sql", include_str!("../migrations/0052_principal_profiles.sql")),
    (53, "0053_app_releases.sql", include_str!("../migrations/0053_app_releases.sql")),
    (54, "0054_app_submissions.sql", include_str!("../migrations/0054_app_submissions.sql")),
    (
        55,
        "0055_grain_notifications.sql",
        include_str!("../migrations/0055_grain_notifications.sql"),
    ),
    (56, "0056_callback_grants.sql", include_str!("../migrations/0056_callback_grants.sql")),
    (57, "0057_udp_ingress.sql", include_str!("../migrations/0057_udp_ingress.sql")),
    (58, "0058_account_invites.sql", include_str!("../migrations/0058_account_invites.sql")),
    (
        59,
        "0059_pending_grain_shares.sql",
        include_str!("../migrations/0059_pending_grain_shares.sql"),
    ),
    (
        60,
        "0060_grain_sharing_policy.sql",
        include_str!("../migrations/0060_grain_sharing_policy.sql"),
    ),
    (61, "0061_device_passwords.sql", include_str!("../migrations/0061_device_passwords.sql")),
    // 62 was a preview of per-shelf widgets. 63 also handles those test installs.
    (63, "0063_launcher_devices.sql", include_str!("../migrations/0063_launcher_devices.sql")),
    (64, "0064_android_signers.sql", include_str!("../migrations/0064_android_signers.sql")),
    (65, "0065_launcher_calls.sql", include_str!("../migrations/0065_launcher_calls.sql")),
];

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
        .query_row("SELECT value FROM schema_meta WHERE key='version'", [], |row| row.get(0))
        .unwrap_or_else(|_| "0".to_string());
    Ok(v.parse().unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_db_runs_all_migrations() {
        let db = Db::memory().unwrap();
        let version: String = db.with(|c| {
            c.query_row("SELECT value FROM schema_meta WHERE key='version'", [], |r| r.get(0))
                .unwrap()
        });
        assert_eq!(version, MIGRATIONS.last().unwrap().0.to_string());
    }

    #[test]
    fn pending_shares_migration_keeps_only_unexpired_invitations() {
        let c = Connection::open_in_memory().unwrap();
        c.pragma_update(None, "foreign_keys", "ON").unwrap();
        for (version, _, sql) in MIGRATIONS {
            if *version > 58 {
                break;
            }
            c.execute_batch(sql).unwrap();
        }
        c.execute_batch(
            "INSERT INTO objects(id, type, created_at) VALUES ('u', 'user', 0);
             INSERT INTO users(id, handle, display_name, is_admin, created_at) VALUES ('u','host','Host',1,0);
             INSERT INTO account_invites VALUES ('old','past',X'01','u',0,1),
                 ('new','current',X'02','u',0,unixepoch() * 1000 + 86400000);"
        ).unwrap();
        run_migrations(&c).unwrap();
        let remaining: String = c
            .query_row("SELECT group_concat(handle) FROM account_invites", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining, "current");
    }

    #[test]
    fn existing_grains_preserve_sharing_but_guest_links_cannot_invite_more_guests() {
        let c = Connection::open_in_memory().unwrap();
        c.pragma_update(None, "foreign_keys", "ON").unwrap();
        for (version, _, sql) in MIGRATIONS {
            if *version >= 60 {
                break;
            }
            c.execute_batch(sql).unwrap();
        }
        c.execute_batch(
            "INSERT INTO app_packages (id,source_url,source_ref,resolved_commit,manifest_json,created_at)
             VALUES ('p','','','','{}',0);
             INSERT INTO app_instances(id, package_id, name, state_path, route_path, status, created_at)
             VALUES ('old','p','Old','','','running',0);
             INSERT INTO objects(id,type,created_at) VALUES ('guest','user',0), ('old','app_instance',0);
             INSERT INTO users(id,handle,display_name,is_anonymous,created_at) VALUES ('guest','anon','Guest',1,0);
             INSERT INTO capabilities(id,subject_id,object_id,rights_json,created_at) VALUES ('cap','guest','old','[]',0);
             INSERT INTO share_tokens(token,capability_id,created_by,created_at,allow_anonymous,allow_signup)
             VALUES ('link','cap','guest',0,1,1);"
        ).unwrap();
        run_migrations(&c).unwrap();
        c.execute("INSERT INTO app_instances(id, package_id, name, state_path, route_path, status, created_at)
             VALUES ('new','p','New','','','running',0)", []).unwrap();
        let policies = |id: &str| {
            c.query_row(
                "SELECT guest_links, signup_links FROM app_instances WHERE id = ?",
                [id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .unwrap()
        };
        assert_eq!(policies("old"), ("allowed".into(), "allowed".into()));
        assert_eq!(policies("new"), ("owner".into(), "owner".into()));
        assert!(!c
            .query_row(
                "SELECT allow_anonymous OR allow_signup FROM share_tokens WHERE token='link'",
                [],
                |r| r.get::<_, bool>(0)
            )
            .unwrap());
    }

    #[test]
    fn launcher_upgrade_never_widens_single_shelf_credentials() {
        let c = Connection::open_in_memory().unwrap();
        for (version, _, sql) in MIGRATIONS {
            if *version > 61 {
                break;
            }
            c.execute_batch(sql).unwrap();
        }
        c.execute_batch(
            "CREATE TABLE shelf_widgets (id TEXT PRIMARY KEY, digest BLOB NOT NULL);
             INSERT INTO shelf_widgets VALUES ('phone', X'1234');
             UPDATE schema_meta SET value='62' WHERE key='version';",
        )
        .unwrap();
        run_migrations(&c).unwrap();
        assert!(!c.table_exists(None, "shelf_widgets").unwrap());
        assert_eq!(
            c.query_row("SELECT count(*) FROM launcher_devices", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn migration_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("darude-test-{}", uuid::Uuid::new_v4()));
        let _ = Db::open(&dir).unwrap();
        let db = Db::open(&dir).unwrap();
        let table_count: i64 = db.with(|c| {
            c.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table'", [], |r| r.get(0))
                .unwrap()
        });
        assert!(table_count > 5);
    }
}
