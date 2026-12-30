//! Account invitations reserve a handle without creating a principal, a
//! password or a grain grant. The handle and secret must match one row.
use super::{insert_user, is_valid_handle, UserRow};
use crate::auth::{hash_password, random_token, wall_clock_millis};
use anyhow::{ensure, Result};
use darude_broker::{Broker, Db};
use rusqlite::{params, OptionalExtension};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub mod shares;

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Invite {
    pub id: String,
    pub handle: String,
}

/// The secret is returned once, separately from the listable metadata.
/// None means an account or another invitation already owns this handle.
pub fn create(db: &Db, creator: &str, handle: &str) -> Result<Option<(Invite, String)>> {
    ensure!(is_valid_handle(handle), "Invalid username");
    let token = random_token(32);
    let digest = Sha256::digest(token.as_bytes());
    let id = Uuid::new_v4().to_string();
    db.with(|c| {
        let inserted = c.execute(
            "INSERT INTO account_invites(id, handle, token_hash, created_by, created_at)
             SELECT ?1, ?2, ?3, ?4, ?5 WHERE NOT EXISTS (SELECT 1 FROM users WHERE handle = ?2)
             ON CONFLICT(handle) DO NOTHING",
            params![id, handle, &digest[..], creator, wall_clock_millis()],
        )?;
        Ok((inserted == 1).then(|| (Invite { id, handle: handle.into() }, token)))
    })
}

pub fn pending(db: &Db) -> Result<Vec<Invite>> {
    db.with(|c| {
        let mut stmt =
            c.prepare("SELECT id, handle FROM account_invites ORDER BY created_at DESC")?;
        let rows = stmt.query_map([], |row| Ok(Invite { id: row.get(0)?, handle: row.get(1)? }))?;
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
         WHERE handle = ? AND token_hash = ?)",
            params![handle, &digest[..]],
            |r| r.get(0),
        )?)
    })
}

pub fn redeem(
    broker: &Broker,
    handle: &str,
    token: &str,
    display: &str,
    password: &str,
) -> Result<Option<UserRow>> {
    // Reject cheaply before scrypt. Recheck after hashing under the DB lock.
    if !valid(&broker.db(), handle, token)? {
        return Ok(None);
    }
    ensure!(!display.trim().is_empty() && password.chars().count() >= 8, "Invalid account details");
    let hashed = hash_password(password)?;
    let digest = Sha256::digest(token.as_bytes());
    broker.transaction_with_grants(|tx| {
        let id: Option<String> = tx
            .query_row(
                "SELECT id FROM account_invites WHERE handle = ? AND token_hash = ?",
                params![handle, &digest[..]],
                |r| r.get(0),
            )
            .optional()?;
        let Some(id) = id else { return Ok((None, vec![])) };
        // Load before the cascading delete. Rollback retains both the
        // reservation and every pending share if any insert fails.
        let shares = shares::live_shares(broker, tx, shares::Scope::Invite(&id))?;
        tx.execute("DELETE FROM account_invites WHERE id = ?", [&id])?;
        let user = insert_user(tx, handle.to_owned(), display.trim().to_owned(), hashed, false)?;
        let grants = shares.into_iter().map(|s| s.grant(&user.id)).collect();
        Ok((Some(user), grants))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::users::{
        create_service_account, create_user, get_user_by_handle, prepare_user, user_root_cap_id,
    };

    #[test]
    fn reservation_survives_restart_and_age_until_revocation() {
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
        let (next, replacement) = create(&db, &admin.id, "ash").unwrap().unwrap();
        assert!(!valid(&db, "ash", &token).unwrap());
        assert!(!revoke(&db, &invite.id).unwrap());
        assert!(valid(&db, "ash", &replacement).unwrap());
        db.with(|c| c.execute("UPDATE account_invites SET created_at=0", [])).unwrap();
        assert_eq!(pending(&db).unwrap().len(), 1);
        assert!(valid(&db, "ash", &replacement).unwrap());
        assert!(create_user(&db, "ash", "Ash", "password123", false).is_err());
        assert!(revoke(&db, &next.id).unwrap());
        create_user(&db, "ash", "Ash", "password123", false).unwrap();
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pending_shares_are_bound_to_the_invite_and_original_authority() -> Result<()> {
        use crate::{owners, shelves};
        use darude_broker::GrantParams;
        use shares::{queue, NewShare};

        let db = Db::memory()?;
        let broker = Broker::new(db.clone())?;
        let admin = create_user(&db, "admin", "Admin", "password123", true)?;
        let sender = create_user(&db, "alex", "Alex", "password123", false)?;
        let edit = vec!["edit".to_string()];
        db.with(|c| c.execute_batch(
            "INSERT INTO app_packages (id,source_url,source_ref,resolved_commit,manifest_json,created_at)
             VALUES ('pkg','','','','{}',0);
             INSERT INTO app_instances (id,package_id,name,state_path,route_path,status,created_at)
             SELECT value,'pkg',value,'',value,'running',0 FROM json_each(
               '[\"kept\",\"narrowed\",\"severed\",\"removed\",\"deleted\",\"old\"]');"
        ))?;
        let reserve = |invite: &str, grain: &str, parent: &str| {
            queue(
                &db,
                &sender,
                NewShare {
                    handle: "river",
                    invite_id: Some(invite),
                    instance_id: grain,
                    parent_id: Some(parent),
                    offerer: &sender.handle,
                    permissions: &edit,
                    tag: None,
                },
            )
        };
        let delegate = |grain: &str, parent_id: Option<String>| {
            broker.grant_capability(&GrantParams {
                subject_id: sender.id.clone(),
                object_id: grain.into(),
                rights: edit.clone(),
                parent_id,
                logical: None,
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
        };
        let (old, _) = create(&db, &admin.id, "river")?.unwrap();
        let first = delegate("old", None)?;
        assert!(reserve(&old.id, "old", &first)?.is_some());
        assert!(revoke(&db, &old.id)?);
        let (invite, token) = create(&db, &admin.id, "river")?.unwrap();
        assert!(reserve(&old.id, "old", &first)?.is_none());
        assert!(shares::list(&broker, "old", None)?.is_empty());

        // A still-valid replacement grant must not rescue the original path.
        let ancestor = user_root_cap_id(&db, &admin.id)?.unwrap();
        let parent = delegate("severed", Some(ancestor.clone()))?;
        reserve(&invite.id, "severed", &parent)?;
        let narrow = delegate("narrowed", None)?;
        reserve(&invite.id, "narrowed", &narrow)?;
        broker.set_capability_rights(&narrow, &["view".into()])?;
        reserve(&invite.id, "deleted", &delegate("deleted", None)?)?;
        db.with(|c| c.execute("UPDATE app_instances SET deleted_at=1 WHERE id='deleted'", []))?;
        let shelf = shelves::create_shelf(&broker, &db, &admin, "Work")?;
        let shelf_cap =
            shelves::share_shelf(&broker, &db, &admin, &shelf.id, &sender, &["view".into()])?;
        owners::set_owner(&broker, "removed", &admin.id, &edit)?;
        let item = shelves::add_item(&broker, &db, &admin, &shelf.id, "removed", None, None)?;
        reserve(&invite.id, "removed", &shelf_cap)?;
        assert_eq!(shares::list(&broker, "removed", None)?.len(), 1);
        shelves::remove_item(&db, &shelf.id, &item.id)?;
        assert!(shares::list(&broker, "removed", None)?.is_empty());
        broker.sever(&ancestor, "withdraw authority")?;
        delegate("severed", None)?;
        let kept = delegate("kept", None)?;
        reserve(&invite.id, "kept", &kept)?;

        // Rehydrate the graph and simulate a failure after inserting the user.
        let restarted = Broker::new(db.clone())?;
        let claim = || redeem(&restarted, "river", &token, "River", "password123");
        db.with(|c| {
            c.execute_batch(
                "CREATE TRIGGER fail_share BEFORE INSERT ON capabilities WHEN NEW.object_id='kept'
             BEGIN SELECT RAISE(ABORT,'test grant failure'); END;",
            )
        })?;
        assert!(claim().is_err());
        assert!(valid(&db, "river", &token)?);
        assert!(get_user_by_handle(&db, "river")?.is_none());
        assert_eq!(shares::list(&restarted, "kept", None)?.len(), 1);
        db.with(|c| c.execute_batch("DROP TRIGGER fail_share"))?;
        let river = claim()?.unwrap();
        assert_eq!(owners::list_instances_for_user(&restarted, &db, &river.id)?, ["kept"]);
        restarted.sever(&kept, "withdraw after acceptance")?;
        assert!(owners::list_instances_for_user(&restarted, &db, &river.id)?.is_empty());
        Ok(())
    }

    #[test]
    fn one_winner_even_when_two_people_submit_at_once() {
        let db = Db::memory().unwrap();
        let admin = create_user(&db, "owner", "Owner", "password123", true).unwrap();
        let (_, token) = create(&db, &admin.id, "river").unwrap().unwrap();
        let broker = Broker::new(db.clone()).unwrap();
        let claim = || redeem(&broker, "river", &token, " River ", "password123").unwrap();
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
