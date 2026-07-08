// Grain ownership and user access — all of it in the capability
// lattice. Ownership is an ordinary capability row (logical='owner',
// rights ["owner"]) parented to the user's root cap (see
// users::ensure_user_root_cap and migration 0026), so suspending a
// user severs everything they own, and everything chained beneath
// those caps, transitively. `instance_owners` survives only as a
// read-only view for display joins.

use anyhow::Result;
use darude_broker::{Broker, Db, GrantParams};
use rusqlite::params;

/// Record `user_id` as the owner of `instance_id`. `owner_roles` is the
/// grain's owner vocabulary (`grain_owner_roles` — declared rights plus
/// the `owner` marker); it becomes the owner cap's rights, so every
/// downstream path (console, `X-Darude-Permissions`, the warm session)
/// reads the owner's concrete, enforceable rights with no `owner`
/// special-casing. Pass `&["owner".into()]` where no manifest is
/// available (tests).
pub fn set_owner(
    broker: &Broker,
    instance_id: &str,
    user_id: &str,
    owner_roles: &[String],
) -> Result<()> {
    let db = broker.db();
    // Reassignment severs the prior owner cap — and with it, by the
    // parent chain, every share/introduction the old owner delegated.
    let prior: Vec<String> = db.with(|c| -> Result<Vec<String>> {
        let mut stmt = c.prepare(
            "SELECT id FROM capabilities
             WHERE object_id = ?1 AND logical = 'owner' AND revoked_at IS NULL",
        )?;
        let rows = stmt.query_map(params![instance_id], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    for id in prior {
        broker.sever(&id, "ownership reassigned")?;
    }
    let root = crate::users::ensure_user_root_cap(&db, user_id)?;
    // Ownership is identified by `logical = "owner"`, not by the rights;
    // the rights are the grain's owner vocabulary so the owner acts with
    // concrete, enforceable rights (and still carries the `owner` marker
    // for apps that key an admin tier off it).
    let rights = if owner_roles.is_empty() {
        vec!["owner".into()]
    } else {
        owner_roles.to_vec()
    };
    broker.grant_capability(&GrantParams {
        subject_id: user_id.into(),
        object_id: instance_id.into(),
        rights,
        parent_id: Some(root),
        logical: Some("owner".into()),
        display_tag: None,
        offerer_username: None,
        offer_label: None,
    })?;
    Ok(())
}

pub fn get_owner(db: &Db, instance_id: &str) -> Result<Option<String>> {
    // The instance_owners view filters to unrevoked owner caps.
    db.with(|c| -> Result<Option<String>> {
        Ok(c.query_row(
            "SELECT user_id FROM instance_owners WHERE instance_id = ?1",
            params![instance_id],
            |r| r.get(0),
        )
        .ok())
    })
}

pub fn list_instances_for_user(
    broker: &Broker,
    db: &Db,
    user_id: &str,
) -> Result<Vec<String>> {
    // Owned and shared alike: any live cap whose subject is the user
    // and whose object is a live instance. The app_instances join
    // excludes tombstoned grains and non-instance objects (the
    // user-root cap's object is the user). Transitive severs only
    // exist in the broker's in-memory chain, so filter through
    // is_severed rather than trusting revoked_at alone.
    let rows: Vec<(String, String)> = db.with(|c| -> Result<Vec<(String, String)>> {
        let mut stmt = c.prepare(
            "SELECT c.id, c.object_id FROM capabilities c
               JOIN app_instances ai ON ai.id = c.object_id
              WHERE c.subject_id = ?1 AND c.revoked_at IS NULL
                AND ai.deleted_at IS NULL
              ORDER BY c.created_at ASC",
        )?;
        let rows = stmt.query_map(params![user_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (cap_id, instance_id) in rows {
        if !broker.is_severed(&cap_id) && seen.insert(instance_id.clone()) {
            out.push(instance_id);
        }
    }
    Ok(out)
}

/// True iff `user_id` may currently access `instance_id` — owner OR
/// has an unrevoked share cap on it. (Grants are grain-level since
/// migration 0012; the grain decides which interfaces the rights
/// expose at handshake time.)
pub fn check_app_access(broker: &Broker, db: &Db, user_id: &str, instance_id: &str) -> Result<Option<String>> {
    check_app_access_full(broker, db, user_id, instance_id).map(|opt| opt.map(|a| a.rights_json))
}

#[derive(Debug, Clone)]
pub struct AccessGrant {
    pub rights_json: String,
    /// display_tag on the access-granting cap (the user's own row),
    /// OR the tag inherited from the parent share-link cap if the
    /// user got access via a share-link. Used by /_handoff to thread
    /// X-Darude-Share-Tag onto subsequent grain requests.
    pub display_tag: Option<String>,
    /// Id of the capability row that grants this access — the owner
    /// cap for owners, the share cap otherwise. Shares, share-links,
    /// and powerbox introductions use it as the new grant's
    /// `parent_id`, so revoking the granter's own access transitively
    /// severs everything they passed on.
    pub cap_id: Option<String>,
}

pub fn check_app_access_full(
    broker: &Broker,
    db: &Db,
    user_id: &str,
    instance_id: &str,
) -> Result<Option<AccessGrant>> {
    // A severed root cap is a suspended account: deny everything,
    // including shares granted by *others* (which chain under the
    // granter, not under this user's root).
    if let Some(root) = crate::users::user_root_cap_id(db, user_id)? {
        if broker.is_severed(&root) {
            return Ok(None);
        }
    }
    // All unrevoked caps for this user/instance pair, owner cap first.
    // Severed-ancestor checks only exist in the broker's in-memory
    // chain, so walk candidates until one survives is_severed (an old
    // severed owner cap must not mask a newer live share).
    let caps: Vec<(String, String, Option<String>, Option<String>)> =
        db.with(|c| -> Result<Vec<(String, String, Option<String>, Option<String>)>> {
            let mut stmt = c.prepare(
                "SELECT id, rights_json, parent_id, display_tag FROM capabilities
                 WHERE subject_id = ?1 AND object_id = ?2 AND revoked_at IS NULL
                 ORDER BY (logical = 'owner') DESC, created_at DESC",
            )?;
            let rows = stmt.query_map(params![user_id, instance_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
    let Some((cap_id, rights_json, parent_id, display_tag)) = caps
        .into_iter()
        .find(|(id, _, _, _)| !broker.is_severed(id))
    else {
        return Ok(None);
    };
    // If this cap was minted via share-link redeem, parent_id points
    // at the link's parent token cap which carries the display_tag.
    let display_tag = match (display_tag, parent_id) {
        (Some(t), _) => Some(t),
        (None, Some(pid)) => broker.get_capability(&pid).ok().flatten().and_then(|c| c.display_tag),
        (None, None) => None,
    };
    Ok(Some(AccessGrant {
        rights_json,
        display_tag,
        cap_id: Some(cap_id),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use darude_broker::GrantParams;

    // These run against the real migrated schema, so a query that
    // references a column a later migration drops (the 0012 interface
    // regression) fails here instead of silently denying shares at
    // runtime.

    fn fresh() -> (Broker, Db) {
        let db = Db::memory().unwrap();
        let broker = Broker::new(db.clone()).unwrap();
        (broker, db)
    }

    fn seed(db: &Db) {
        db.with(|c| {
            for (id, ty) in [("alice", "user"), ("bob", "user"), ("inst", "app_instance")] {
                c.execute(
                    "INSERT INTO objects (id, type, name, created_at) VALUES (?1, ?2, ?3, 0)",
                    rusqlite::params![id, ty, id],
                )
                .unwrap();
            }
            c.execute(
                "INSERT INTO users (id, handle, display_name, is_admin, created_at)
                 VALUES ('alice','alice','Alice',0,0), ('bob','bob','Bob',0,0)",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO app_packages (id, source_url, source_ref, resolved_commit, manifest_json, created_at)
                 VALUES ('pkg','','','','{}',0)",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO app_instances (id, package_id, name, state_path, route_path, status, created_at)
                 VALUES ('inst','pkg','inst','','','running',0)",
                [],
            )
            .unwrap();
        });
    }

    fn share(broker: &Broker, subject: &str, object: &str, tag: Option<&str>) -> String {
        broker
            .grant_capability(&GrantParams {
                subject_id: subject.into(),
                object_id: object.into(),
                rights: vec!["edit".into()],
                parent_id: None,
                logical: None,
                display_tag: tag.map(|t| t.into()),
                offerer_username: None,
                offer_label: None,
            })
            .unwrap()
    }

    #[test]
    fn owner_access_and_listing() {
        let (broker, db) = fresh();
        seed(&db);
        set_owner(&broker, "inst", "alice", &["owner".into()]).unwrap();
        assert_eq!(get_owner(&db, "inst").unwrap().as_deref(), Some("alice"));
        let grant = check_app_access_full(&broker, &db, "alice", "inst").unwrap().unwrap();
        assert_eq!(grant.rights_json, "[\"owner\"]");
        assert!(grant.cap_id.is_some(), "owner access is a cap row now");
        assert_eq!(list_instances_for_user(&broker, &db, "alice").unwrap(), vec!["inst"]);
    }

    #[test]
    fn share_cap_grants_access_and_lists() {
        let (broker, db) = fresh();
        seed(&db);
        set_owner(&broker, "inst", "alice", &["owner".into()]).unwrap();
        let cap_id = share(&broker, "bob", "inst", Some("review"));

        let grant = check_app_access_full(&broker, &db, "bob", "inst").unwrap().unwrap();
        assert_eq!(grant.cap_id.as_deref(), Some(cap_id.as_str()));
        assert_eq!(grant.rights_json, "[\"edit\"]");
        assert_eq!(grant.display_tag.as_deref(), Some("review"));
        assert_eq!(list_instances_for_user(&broker, &db, "bob").unwrap(), vec!["inst"]);
    }

    #[test]
    fn severed_share_denies_access() {
        let (broker, db) = fresh();
        seed(&db);
        let cap_id = share(&broker, "bob", "inst", None);
        broker.sever(&cap_id, "test").unwrap();
        assert!(check_app_access_full(&broker, &db, "bob", "inst").unwrap().is_none());
    }

    #[test]
    fn stranger_has_no_access() {
        let (broker, db) = fresh();
        seed(&db);
        set_owner(&broker, "inst", "alice", &["owner".into()]).unwrap();
        assert!(check_app_access_full(&broker, &db, "bob", "inst").unwrap().is_none());
        assert!(list_instances_for_user(&broker, &db, "bob").unwrap().is_empty());
    }

    #[test]
    fn severing_user_root_suspends_everything() {
        let (broker, db) = fresh();
        seed(&db);
        set_owner(&broker, "inst", "alice", &["owner".into()]).unwrap();
        // Bob's access chains under alice's grant of his own share —
        // but root-sever must also cut shares granted TO the suspended
        // user by others, so give bob a parentless share too.
        share(&broker, "bob", "inst", None);

        let alice_root = crate::users::ensure_user_root_cap(&db, "alice").unwrap();
        broker.sever(&alice_root, "account suspended").unwrap();
        // Alice's ownership dies through the parent chain.
        assert!(check_app_access_full(&broker, &db, "alice", "inst").unwrap().is_none());
        assert!(list_instances_for_user(&broker, &db, "alice").unwrap().is_empty());
        // Bob is unaffected.
        assert!(check_app_access_full(&broker, &db, "bob", "inst").unwrap().is_some());

        let bob_root = crate::users::ensure_user_root_cap(&db, "bob").unwrap();
        broker.sever(&bob_root, "account suspended").unwrap();
        // Bob's share isn't chained under his root, but a suspended
        // account is denied outright.
        assert!(check_app_access_full(&broker, &db, "bob", "inst").unwrap().is_none());
    }

    #[test]
    fn severed_owner_cap_does_not_mask_live_share() {
        let (broker, db) = fresh();
        seed(&db);
        set_owner(&broker, "inst", "alice", &["owner".into()]).unwrap();
        share(&broker, "alice", "inst", None);
        // Reassign ownership: alice's owner cap is severed, her share
        // (granted independently) must still let her in.
        set_owner(&broker, "inst", "bob", &["owner".into()]).unwrap();
        let grant = check_app_access_full(&broker, &db, "alice", "inst").unwrap().unwrap();
        assert_eq!(grant.rights_json, "[\"edit\"]");
        assert_eq!(get_owner(&db, "inst").unwrap().as_deref(), Some("bob"));
    }
}
