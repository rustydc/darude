// Per-user grain provisioning helpers. The auto-chat-per-user
// behavior is gone — users land empty and explicitly launch apps
// from the shell. Only set_owner / get_owner / access-check helpers
// remain.

use anyhow::Result;
use darude_broker::{Broker, Db};
use rusqlite::params;

pub fn set_owner(db: &Db, instance_id: &str, user_id: &str) -> Result<()> {
    let now = crate::auth::wall_clock_millis();
    db.with(|c| -> Result<()> {
        c.execute(
            "DELETE FROM instance_owners WHERE instance_id = ?1",
            params![instance_id],
        )?;
        c.execute(
            "INSERT INTO instance_owners (instance_id, user_id, created_at)
             VALUES (?1, ?2, ?3)",
            params![instance_id, user_id, now],
        )?;
        Ok(())
    })
}

pub fn get_owner(db: &Db, instance_id: &str) -> Result<Option<String>> {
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
    db: &Db,
    user_id: &str,
) -> Result<Vec<String>> {
    db.with(|c| -> Result<Vec<String>> {
        // Tombstoned grains (app_instances.deleted_at set) are excluded:
        // the owners arm joins app_instances, and the share-cap arm is
        // naturally clean because delete_instance severs those caps.
        let mut stmt = c.prepare(
            "SELECT io.instance_id FROM instance_owners io
               JOIN app_instances ai ON ai.id = io.instance_id
              WHERE io.user_id = ?1 AND ai.deleted_at IS NULL
             UNION
             SELECT object_id FROM capabilities
              WHERE subject_id = ?1 AND revoked_at IS NULL",
        )?;
        let rows = stmt.query_map(params![user_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    })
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
    /// Id of the capability row that grants this access, if the user
    /// reached the instance via a share-grant. None for owners (whose
    /// access is by row-membership in instance_owners, not a cap row).
    /// Powerbox-offer uses this as the `parent_id` for the
    /// introduction grant so revoking the user's source-share also
    /// severs anywhere they introduced it.
    pub cap_id: Option<String>,
}

pub fn check_app_access_full(
    broker: &Broker,
    db: &Db,
    user_id: &str,
    instance_id: &str,
) -> Result<Option<AccessGrant>> {
    if let Some(owner) = get_owner(db, instance_id)? {
        if owner == user_id {
            return Ok(Some(AccessGrant {
                rights_json: "[\"owner\"]".into(),
                display_tag: None,
                cap_id: None,
            }));
        }
    }
    // Any unrevoked cap for this user/instance pair.
    let cap: Option<(String, String, Option<String>, Option<String>)> = db.with(|c| {
        c.query_row(
            "SELECT id, rights_json, parent_id, display_tag FROM capabilities
             WHERE subject_id = ?1 AND object_id = ?2 AND revoked_at IS NULL
             ORDER BY created_at DESC LIMIT 1",
            params![user_id, instance_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .ok()
    });
    let Some((cap_id, rights_json, parent_id, display_tag)) = cap else {
        return Ok(None);
    };
    if broker.is_severed(&cap_id) {
        return Ok(None);
    }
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
        set_owner(&db, "inst", "alice").unwrap();
        let grant = check_app_access_full(&broker, &db, "alice", "inst").unwrap().unwrap();
        assert_eq!(grant.rights_json, "[\"owner\"]");
        assert_eq!(list_instances_for_user(&db, "alice").unwrap(), vec!["inst"]);
    }

    #[test]
    fn share_cap_grants_access_and_lists() {
        let (broker, db) = fresh();
        seed(&db);
        set_owner(&db, "inst", "alice").unwrap();
        let cap_id = share(&broker, "bob", "inst", Some("review"));

        let grant = check_app_access_full(&broker, &db, "bob", "inst").unwrap().unwrap();
        assert_eq!(grant.cap_id.as_deref(), Some(cap_id.as_str()));
        assert_eq!(grant.rights_json, "[\"edit\"]");
        assert_eq!(grant.display_tag.as_deref(), Some("review"));
        assert_eq!(list_instances_for_user(&db, "bob").unwrap(), vec!["inst"]);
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
        set_owner(&db, "inst", "alice").unwrap();
        assert!(check_app_access_full(&broker, &db, "bob", "inst").unwrap().is_none());
        assert!(list_instances_for_user(&db, "bob").unwrap().is_empty());
    }
}
