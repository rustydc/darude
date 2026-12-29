//! Account invitations reserve a handle without creating a principal, a
//! password or a grain grant. The handle and secret must match one row.
use super::{insert_user, is_valid_handle, UserRow};
use crate::auth::{hash_password, random_token, wall_clock_millis};
use anyhow::{ensure, Result};
use darude_broker::Db;
use rusqlite::params;
use sha2::{Digest, Sha256};
use uuid::Uuid;

const LIFETIME_MS: i64 = 7 * 24 * 60 * 60 * 1000;

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Invite {
    pub id: String,
    pub handle: String,
    pub expires_at: i64,
}

/// The secret is returned once, separately from the listable metadata.
/// None means an account or another invitation already owns this handle.
pub fn create(db: &Db, creator: &str, handle: &str) -> Result<Option<(Invite, String)>> {
    ensure!(is_valid_handle(handle), "Invalid username");
    let token = random_token(32);
    let digest = Sha256::digest(token.as_bytes());
    let id = Uuid::new_v4().to_string();
    db.with(|c| {
        let tx = c.unchecked_transaction()?;
        let now = wall_clock_millis();
        let expires_at = now + LIFETIME_MS;
        tx.execute("DELETE FROM account_invites WHERE expires_at <= ?", [now])?;
        let inserted = tx.execute(
            "INSERT INTO account_invites(id, handle, token_hash, created_by, created_at, expires_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6 WHERE NOT EXISTS (SELECT 1 FROM users WHERE handle = ?2)
             ON CONFLICT(handle) DO NOTHING",
            params![id, handle, &digest[..], creator, now, expires_at],
        )?;
        tx.commit()?;
        Ok((inserted == 1).then(|| (Invite { id, handle: handle.into(), expires_at }, token)))
    })
}

pub fn pending(db: &Db) -> Result<Vec<Invite>> {
    db.with(|c| {
        let mut stmt = c.prepare(
            "SELECT id, handle, expires_at FROM account_invites WHERE expires_at > ? ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([wall_clock_millis()], |row| {
            Ok(Invite { id: row.get(0)?, handle: row.get(1)?, expires_at: row.get(2)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

pub fn revoke(db: &Db, id: &str) -> Result<bool> {
    db.with(|c| Ok(c.execute("DELETE FROM account_invites WHERE id = ?", [id])? == 1))
}

pub fn valid(db: &Db, handle: &str, token: &str) -> Result<bool> {
    if token.len() != 43 || !is_valid_handle(handle) {
        return Ok(false);
    }
    let digest = Sha256::digest(token.as_bytes());
    db.with(|c| {
        Ok(c.query_row(
            "SELECT EXISTS (SELECT 1 FROM account_invites
         WHERE handle = ? AND token_hash = ? AND expires_at > ?)",
            params![handle, &digest[..], wall_clock_millis()],
            |r| r.get(0),
        )?)
    })
}

pub fn redeem(
    db: &Db,
    handle: &str,
    token: &str,
    display: &str,
    password: &str,
) -> Result<Option<UserRow>> {
    // Cheap rejection before scrypt. A concurrent redemption, expiration or
    // revocation during hashing is checked again inside the transaction.
    if !valid(db, handle, token)? {
        return Ok(None);
    }
    ensure!(!display.trim().is_empty() && password.chars().count() >= 8, "Invalid account details");
    let hashed = hash_password(password)?;
    let digest = Sha256::digest(token.as_bytes());
    db.with(|c| {
        let tx = c.unchecked_transaction()?;
        if tx.execute(
            "DELETE FROM account_invites WHERE handle = ? AND token_hash = ? AND expires_at > ?",
            params![handle, &digest[..], wall_clock_millis()],
        )? == 0
        {
            return Ok(None);
        }
        let user = insert_user(&tx, handle.to_owned(), display.trim().to_owned(), hashed, false)?;
        tx.commit()?;
        Ok(Some(user))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::users::{
        create_service_account, create_user, get_user_by_handle, prepare_user, user_root_cap_id,
    };
    use darude_broker::Broker;

    #[test]
    fn reservation_survives_restart_and_releases_on_expiry_or_revocation() {
        let dir = std::env::temp_dir().join(format!("darude-invites-{}", Uuid::new_v4()));
        let db = Db::open(&dir).unwrap();
        let admin = create_user(&db, "owner", "Owner", "password123", true).unwrap();
        let delayed = prepare_user(&db, "ash", "Ash", "password123", false).unwrap();
        assert!(create(&db, &admin.id, "owner").unwrap().is_none());
        let (invite, token) = create(&db, &admin.id, "ash").unwrap().unwrap();
        assert!(create(&db, &admin.id, "ash").unwrap().is_none());
        assert!(delayed(&db).is_err());
        assert!(create_user(&db, "ASH", "Ash", "password123", false).is_err());
        let broker = Broker::new(db.clone()).unwrap();
        assert!(create_service_account(&broker, &admin.id, "ash", "Ash").is_err());
        drop(broker);
        drop(db);
        let db = Db::open(&dir).unwrap();
        assert!(valid(&db, "ash", &token).unwrap());
        assert!(!valid(&db, "ann", &token).unwrap());
        assert!(revoke(&db, &invite.id).unwrap());
        let (_, replacement) = create(&db, &admin.id, "ash").unwrap().unwrap();
        assert!(!valid(&db, "ash", &token).unwrap());
        assert!(!revoke(&db, &invite.id).unwrap());
        assert!(valid(&db, "ash", &replacement).unwrap());
        db.with(|c| c.execute("UPDATE account_invites SET expires_at=0", [])).unwrap();
        assert!(pending(&db).unwrap().is_empty());
        assert!(redeem(&db, "ash", &replacement, "Ash", "password123").unwrap().is_none());
        create_user(&db, "ash", "Ash", "password123", false).unwrap();
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn one_winner_even_when_two_people_submit_at_once() {
        let db = Db::memory().unwrap();
        let admin = create_user(&db, "owner", "Owner", "password123", true).unwrap();
        let (_, token) = create(&db, &admin.id, "river").unwrap().unwrap();
        let claim = || redeem(&db, "river", &token, " River ", "password123").unwrap();
        let (a, b) = std::thread::scope(|s| {
            let other = s.spawn(claim);
            (claim(), other.join().unwrap())
        });
        assert_ne!(a.is_some(), b.is_some());
        assert!(pending(&db).unwrap().is_empty());
        let user = get_user_by_handle(&db, "river").unwrap().unwrap();
        assert!(!user.is_admin && !user.is_anonymous && !user.is_agent());
        assert_eq!(user.display_name, "River");
        assert!(user_root_cap_id(&db, &user.id).unwrap().is_some());
    }
}
