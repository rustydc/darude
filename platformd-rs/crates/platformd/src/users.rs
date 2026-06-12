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
        insert_root_cap(&tx, &id, now)?;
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
        insert_root_cap(&tx, &id, now)?;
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

// --- the user's place in the capability lattice -------------------------
//
// Every user has a root capability (logical='user-root', subject =
// object = the user, no parent) minted at signup. Their owner caps
// chain under it, so severing the root suspends the account: every
// grain they own, and every share/introduction chained beneath those,
// dies transitively. Parentless, so a plain INSERT is safe — the
// broker's in-memory mirror only tracks parent edges and severs.

fn insert_root_cap(tx: &rusqlite::Connection, user_id: &str, now: i64) -> Result<()> {
    tx.execute(
        "INSERT INTO capabilities (id, subject_id, object_id, rights_json, logical, created_at)
         VALUES (?1, ?2, ?2, '[\"root\"]', 'user-root', ?3)",
        params![Uuid::new_v4().to_string(), user_id, now],
    )?;
    Ok(())
}

pub fn user_root_cap_id(db: &Db, user_id: &str) -> Result<Option<String>> {
    db.with(|c| -> Result<Option<String>> {
        Ok(c.query_row(
            "SELECT id FROM capabilities
             WHERE subject_id = ?1 AND logical = 'user-root'
             ORDER BY created_at ASC LIMIT 1",
            params![user_id],
            |r| r.get(0),
        )
        .ok())
    })
}

/// Root cap id for `user_id`, minting one if absent (users that predate
/// the lattice migration in odd ways, or install-time owner ids the
/// platform never saw sign up).
pub fn ensure_user_root_cap(db: &Db, user_id: &str) -> Result<String> {
    if let Some(id) = user_root_cap_id(db, user_id)? {
        return Ok(id);
    }
    let now = wall_clock_millis();
    db.with(|c| insert_root_cap(c, user_id, now))?;
    Ok(user_root_cap_id(db, user_id)?.expect("root cap just inserted"))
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

// --- avatars -----------------------------------------------------------
//
// Stored in the control plane and served by platformd; see
// migrations/0025_user_avatars.sql for why we don't keep an external URL.

/// Content types we accept for an avatar upload, paired with the leading
/// magic bytes we sniff to confirm the body matches its declared type (a
/// declared content-type alone is attacker-controlled).
pub const AVATAR_MAX_BYTES: usize = 512 * 1024;

pub fn avatar_content_type(declared: &str, bytes: &[u8]) -> Option<&'static str> {
    let declared = declared.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    let sniffed = sniff_image(bytes)?;
    // Only accept when the sniffed type matches what the caller claimed, so
    // a mislabelled body is rejected rather than silently re-typed.
    if declared == sniffed {
        Some(sniffed)
    } else {
        None
    }
}

fn sniff_image(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        Some("image/png")
    } else if b.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some("image/gif")
    } else {
        None
    }
}

pub fn set_user_avatar(db: &Db, user_id: &str, content_type: &str, bytes: &[u8]) -> Result<()> {
    let now = wall_clock_millis();
    db.with(|c| -> Result<()> {
        c.execute(
            "INSERT INTO user_avatars (user_id, content_type, bytes, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(user_id) DO UPDATE SET
               content_type = excluded.content_type,
               bytes = excluded.bytes,
               updated_at = excluded.updated_at",
            params![user_id, content_type, bytes, now],
        )?;
        Ok(())
    })
}

pub fn delete_user_avatar(db: &Db, user_id: &str) -> Result<()> {
    db.with(|c| -> Result<()> {
        c.execute("DELETE FROM user_avatars WHERE user_id = ?1", params![user_id])?;
        Ok(())
    })
}

pub fn get_user_avatar(db: &Db, user_id: &str) -> Result<Option<(String, Vec<u8>)>> {
    db.with(|c| -> Result<Option<(String, Vec<u8>)>> {
        let res = c
            .query_row(
                "SELECT content_type, bytes FROM user_avatars WHERE user_id = ?1",
                params![user_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)),
            )
            .ok();
        Ok(res)
    })
}

/// `updated_at` for a single user's avatar, or None if they have none. Used
/// to populate `avatar_updated_at` in API responses (a cache-buster for the
/// shell and a "has avatar?" signal so it can fall back to initials).
pub fn get_avatar_updated_at(db: &Db, user_id: &str) -> Result<Option<i64>> {
    db.with(|c| -> Result<Option<i64>> {
        let res = c
            .query_row(
                "SELECT updated_at FROM user_avatars WHERE user_id = ?1",
                params![user_id],
                |r| r.get::<_, i64>(0),
            )
            .ok();
        Ok(res)
    })
}

/// Bulk variant for the admin user list — one query instead of N.
pub fn avatar_updated_map(db: &Db) -> Result<std::collections::HashMap<String, i64>> {
    db.with(|c| -> Result<std::collections::HashMap<String, i64>> {
        let mut stmt = c.prepare("SELECT user_id, updated_at FROM user_avatars")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        let mut out = std::collections::HashMap::new();
        for r in rows {
            let (id, ts) = r?;
            out.insert(id, ts);
        }
        Ok(out)
    })
}

/// Invert an opaque per-instance user id back to a real user id. The id is a
/// one-way hash (`compute_app_user_id`), so there is nothing to look up — we
/// recompute it over each user for this instance and match. O(users), which
/// is fine at this scale and keeps the mapping stateless.
pub fn resolve_app_user_id(
    db: &Db,
    server_salt: &str,
    instance_id: &str,
    opaque_id: &str,
) -> Result<Option<String>> {
    for u in list_users(db)? {
        if compute_app_user_id(server_salt, instance_id, &u.id) == opaque_id {
            return Ok(Some(u.id));
        }
    }
    Ok(None)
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
    fn avatar_roundtrip_and_resolve() {
        let db = Db::memory().unwrap();
        let u = create_user(&db, "alice", "Alice", "hunter2hunter2", false).unwrap();
        assert!(get_user_avatar(&db, &u.id).unwrap().is_none());
        assert!(get_avatar_updated_at(&db, &u.id).unwrap().is_none());

        let png = b"\x89PNG\r\n\x1a\nfake-body";
        set_user_avatar(&db, &u.id, "image/png", png).unwrap();
        let (ct, bytes) = get_user_avatar(&db, &u.id).unwrap().unwrap();
        assert_eq!(ct, "image/png");
        assert_eq!(bytes, png);
        assert!(get_avatar_updated_at(&db, &u.id).unwrap().is_some());
        assert_eq!(avatar_updated_map(&db).unwrap().len(), 1);

        // Opaque per-instance id round-trips back to the real user, and a
        // foreign id resolves to nobody.
        let opaque = compute_app_user_id("salt", "inst-1", &u.id);
        assert_eq!(
            resolve_app_user_id(&db, "salt", "inst-1", &opaque).unwrap(),
            Some(u.id.clone())
        );
        assert_eq!(resolve_app_user_id(&db, "salt", "inst-1", "nope").unwrap(), None);
        // Same user, different instance → different opaque id, so an id minted
        // for inst-1 does not resolve under inst-2 (unlinkability holds).
        assert_eq!(resolve_app_user_id(&db, "salt", "inst-2", &opaque).unwrap(), None);

        delete_user_avatar(&db, &u.id).unwrap();
        assert!(get_user_avatar(&db, &u.id).unwrap().is_none());
    }

    #[test]
    fn avatar_content_type_sniffs_and_rejects_mismatch() {
        let png = b"\x89PNG\r\n\x1a\nrest";
        assert_eq!(avatar_content_type("image/png", png), Some("image/png"));
        // Declared type must match the sniffed bytes.
        assert_eq!(avatar_content_type("image/jpeg", png), None);
        // Unknown/again non-image body is rejected outright.
        assert_eq!(avatar_content_type("image/png", b"<svg>"), None);
        assert_eq!(avatar_content_type("image/webp", b"RIFF\0\0\0\0WEBPmore"), Some("image/webp"));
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
