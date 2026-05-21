// Users + grain ownership — direct port of packages/platformd/src/users.ts.
//
// A user is a row in the unified `objects` table (type='user') with a
// matching row in `users`. Capabilities reference users by their object
// id, so a sharing grant looks exactly like an app-to-app grant —
// subject=user:<uuid>, object=instance:<uuid>, interface=http.route.v1.

use anyhow::{anyhow, Result};
use darude_broker::Db;
use rusqlite::params;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::auth::{hash_password, wall_clock_millis};

#[derive(Debug, Clone)]
pub struct UserRow {
    pub id: String,
    pub handle: String,
    pub display_name: String,
    pub is_admin: bool,
    pub is_anonymous: bool,
    pub created_at: i64,
}

pub fn create_user(
    db: &Db,
    handle: &str,
    display_name: &str,
    password: &str,
    is_admin: bool,
) -> Result<UserRow> {
    let now = wall_clock_millis();
    let id = Uuid::new_v4().to_string();
    let handle = handle.trim().to_lowercase();
    if !is_valid_handle(&handle) {
        return Err(anyhow!("handle must be 2-32 chars of [a-z0-9_-]"));
    }
    if password.len() < 8 {
        return Err(anyhow!("password must be at least 8 characters"));
    }
    let existing: i64 = db.with(|c| {
        c.query_row(
            "SELECT COUNT(*) FROM users WHERE handle = ?1",
            params![handle],
            |r| r.get(0),
        )
    })?;
    if existing > 0 {
        return Err(anyhow!("handle {handle} is taken"));
    }
    let hashed = hash_password(password)?;
    db.with(|c| -> Result<()> {
        let tx = c.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO objects (id, type, name, metadata_json, created_at)
             VALUES (?1, 'user', ?2, '{}', ?3)",
            params![id, display_name, now],
        )?;
        tx.execute(
            "INSERT INTO users (id, handle, display_name, is_admin, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, handle, display_name, if is_admin { 1 } else { 0 }, now],
        )?;
        tx.execute(
            "INSERT INTO user_credentials (user_id, kind, identifier, secret_blob, created_at)
             VALUES (?1, 'password', '', ?2, ?3)",
            params![id, hashed, now],
        )?;
        tx.commit()?;
        Ok(())
    })?;
    Ok(UserRow {
        id,
        handle,
        display_name: display_name.into(),
        is_admin,
        is_anonymous: false,
        created_at: now,
    })
}

/// Ephemeral anonymous user — no creds, no admin. Used when a
/// logged-out visitor redeems a share link marked allow_anonymous.
pub fn create_anonymous_user(db: &Db) -> Result<UserRow> {
    let now = wall_clock_millis();
    let id = Uuid::new_v4().to_string();
    let handle = format!("anon-{}", Uuid::new_v4().to_string().replace('-', "")[..12].to_string());
    db.with(|c| -> Result<()> {
        let tx = c.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO objects (id, type, name, metadata_json, created_at)
             VALUES (?1, 'user', 'Anonymous', '{\"anonymous\":true}', ?2)",
            params![id, now],
        )?;
        tx.execute(
            "INSERT INTO users (id, handle, display_name, is_admin, is_anonymous, created_at)
             VALUES (?1, ?2, 'Anonymous', 0, 1, ?3)",
            params![id, handle, now],
        )?;
        tx.commit()?;
        Ok(())
    })?;
    Ok(UserRow {
        id,
        handle,
        display_name: "Anonymous".into(),
        is_admin: false,
        is_anonymous: true,
        created_at: now,
    })
}

pub fn get_user_by_handle(db: &Db, handle: &str) -> Result<Option<UserRow>> {
    let h = handle.trim().to_lowercase();
    db.with(|c| -> Result<Option<UserRow>> {
        let res = c
            .query_row(
                "SELECT id, handle, display_name, is_admin, is_anonymous, created_at
                 FROM users WHERE handle = ?1",
                params![h],
                row_to_user,
            )
            .ok();
        Ok(res)
    })
}

pub fn get_user_by_id(db: &Db, id: &str) -> Result<Option<UserRow>> {
    db.with(|c| -> Result<Option<UserRow>> {
        let res = c
            .query_row(
                "SELECT id, handle, display_name, is_admin, is_anonymous, created_at
                 FROM users WHERE id = ?1",
                params![id],
                row_to_user,
            )
            .ok();
        Ok(res)
    })
}

pub fn get_password_hash(db: &Db, user_id: &str) -> Result<Option<String>> {
    db.with(|c| -> Result<Option<String>> {
        let res = c
            .query_row(
                "SELECT secret_blob FROM user_credentials
                 WHERE user_id = ?1 AND kind = 'password'",
                params![user_id],
                |r| r.get::<_, String>(0),
            )
            .ok();
        Ok(res)
    })
}

pub fn list_users(db: &Db) -> Result<Vec<UserRow>> {
    db.with(|c| -> Result<Vec<UserRow>> {
        let mut stmt = c.prepare(
            "SELECT id, handle, display_name, is_admin, is_anonymous, created_at
             FROM users ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map([], row_to_user)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    })
}

pub fn count_admins(db: &Db) -> Result<i64> {
    db.with(|c| {
        Ok(c.query_row("SELECT COUNT(*) FROM users WHERE is_admin = 1", [], |r| {
            r.get::<_, i64>(0)
        })?)
    })
}

fn row_to_user(r: &rusqlite::Row<'_>) -> rusqlite::Result<UserRow> {
    Ok(UserRow {
        id: r.get(0)?,
        handle: r.get(1)?,
        display_name: r.get(2)?,
        is_admin: r.get::<_, i64>(3)? != 0,
        is_anonymous: r.get::<_, i64>(4)? != 0,
        created_at: r.get(5)?,
    })
}

fn is_valid_handle(h: &str) -> bool {
    if h.len() < 2 || h.len() > 32 {
        return false;
    }
    h.chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// Per-instance opaque user id. Two instances cannot collude to track
/// that the same user accessed both — Sandstorm's unlinkability
/// property. Derived from server_salt + instance_id + user_id, base64-
/// url-truncated to 22 chars to match the TS.
pub fn compute_app_user_id(server_salt: &str, instance_id: &str, user_id: &str) -> String {
    use base64::Engine;
    let mut h = Sha256::new();
    h.update(b"darude-app-user-id");
    h.update([0u8]);
    h.update(server_salt.as_bytes());
    h.update([0u8]);
    h.update(instance_id.as_bytes());
    h.update([0u8]);
    h.update(user_id.as_bytes());
    let digest = h.finalize();
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    b64[..22].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_and_lookup_user() {
        let db = Db::memory().unwrap();
        let u = create_user(&db, "Alice", "Alice", "hunter2hunter2", true).unwrap();
        assert_eq!(u.handle, "alice");
        assert!(u.is_admin);
        let back = get_user_by_handle(&db, "alice").unwrap().unwrap();
        assert_eq!(back.id, u.id);
        let by_id = get_user_by_id(&db, &u.id).unwrap().unwrap();
        assert_eq!(by_id.handle, "alice");
    }

    #[test]
    fn duplicate_handle_rejected() {
        let db = Db::memory().unwrap();
        create_user(&db, "alice", "A", "hunter2hunter2", false).unwrap();
        let err = create_user(&db, "ALICE", "A", "hunter2hunter2", false).unwrap_err();
        assert!(err.to_string().contains("taken"));
    }

    #[test]
    fn handle_validation() {
        let db = Db::memory().unwrap();
        assert!(create_user(&db, "a", "A", "hunter2hunter2", false).is_err());
        assert!(create_user(&db, "Alice!", "A", "hunter2hunter2", false).is_err());
    }

    #[test]
    fn app_user_id_is_stable_and_unlinkable() {
        let salt = "salt";
        let a = compute_app_user_id(salt, "i1", "u1");
        let a2 = compute_app_user_id(salt, "i1", "u1");
        let b = compute_app_user_id(salt, "i2", "u1");
        assert_eq!(a, a2);
        assert_ne!(a, b);
        assert_eq!(a.len(), 22);
    }
}
