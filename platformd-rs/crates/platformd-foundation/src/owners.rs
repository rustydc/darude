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
    let rights = if owner_roles.is_empty() { vec!["owner".into()] } else { owner_roles.to_vec() };
    broker.grant_capability(&GrantParams {
        subject_id: user_id.into(),
        object_id: instance_id.into(),
        rights,
        parent_id: Some(root),
        logical: Some("owner".into()),
        display_tag: None,
        offerer_username: None,
        offer_label: None,
        offer_interface: None,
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

/// Nearest live user owner, including the owner of a spawned grain's
/// ancestor. The access and sharing paths use the same capability graph.
pub fn subtree_owner_id(
    broker: &Broker,
    c: &rusqlite::Connection,
    instance_id: &str,
) -> Result<Option<String>> {
    let mut cur = instance_id.to_owned();
    let mut seen = std::collections::HashSet::new();
    let mut stmt = c.prepare(
        "SELECT cap.id, u.id FROM capabilities cap JOIN users u ON u.id = cap.subject_id
         WHERE cap.object_id = ? AND cap.logical = 'owner' AND cap.revoked_at IS NULL
         ORDER BY cap.created_at DESC",
    )?;
    while seen.insert(cur.clone()) {
        let mut rows = stmt.query([&cur])?;
        while let Some(row) = rows.next()? {
            if !broker.is_severed(&row.get::<_, String>(0)?) {
                return Ok(Some(row.get(1)?));
            }
        }
        let Some(parent) = instance_parent(c, &cur)? else { break };
        cur = parent;
    }
    Ok(None)
}

pub fn list_instances_for_user(broker: &Broker, db: &Db, user_id: &str) -> Result<Vec<String>> {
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
    // Disabled grains must not conduct guest access to spawned grains
    // through a shelf or a directly held ancestor.
    let denied = db.with(|c| -> Result<std::collections::HashSet<String>> {
        if !is_guest(c, user_id)? {
            return Ok(Default::default());
        }
        let mut stmt = c.prepare("SELECT id FROM app_instances WHERE guest_links = 'disabled'")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })?;
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (cap_id, instance_id) in rows {
        if !denied.contains(&instance_id)
            && !broker.is_severed(&cap_id)
            && seen.insert(instance_id.clone())
        {
            out.push(instance_id);
        }
    }
    // Shelf-mediated: grains reachable through shelves the user holds
    // (live shelf cap ∧ live item ∧ live authority — the same
    // conjunction check_app_access_full walks). Folded in BEFORE the
    // descendant pass so grains a shelf-shared grain spawned surface
    // too, exactly as they would under a direct share.
    for id in crate::shelves::shelf_instances_for_user(broker, db, user_id)? {
        if !denied.contains(&id) && seen.insert(id.clone()) {
            out.push(id);
        }
    }
    // Descendants of what the user holds: spawned grains are
    // grain-held (no user row), so surface them by the same rule
    // check_app_access_full derives access from — an instance is
    // visible iff some ancestor is directly held. One pass over the
    // live tree, memoized per ancestor chain.
    let tree: Vec<(String, Option<String>)> =
        db.with(|c| -> Result<Vec<(String, Option<String>)>> {
            let mut stmt = c.prepare(
                "SELECT id, parent_id FROM app_instances
                 WHERE deleted_at IS NULL ORDER BY created_at ASC",
            )?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
    let parent_of: std::collections::HashMap<&str, Option<&str>> =
        tree.iter().map(|(id, p)| (id.as_str(), p.as_deref())).collect();
    for (id, _) in &tree {
        if seen.contains(id) {
            continue;
        }
        // Walk up until a held ancestor or a root; cycle-guarded.
        // Spawn order means ancestors sort (and get added) before
        // their descendants, so one upward hop into `seen` usually
        // resolves immediately.
        let mut cur = id.as_str();
        let mut hops = std::collections::HashSet::new();
        while !denied.contains(cur) && hops.insert(cur) {
            let Some(p) = parent_of.get(cur).copied().flatten() else { break };
            if seen.contains(p) {
                seen.insert(id.clone());
                out.push(id.clone());
                break;
            }
            cur = p;
        }
    }
    Ok(out)
}

pub(crate) fn is_guest(c: &rusqlite::Connection, id: &str) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM users WHERE id = ? AND is_anonymous = 1)",
        [id],
        |r| r.get(0),
    )?)
}

/// True iff `user_id` may currently access `instance_id` — owner OR
/// has an unrevoked share cap on it. (Grants are grain-level since
/// migration 0012; the grain decides which interfaces the rights
/// expose at handshake time.)
pub fn check_app_access(
    broker: &Broker,
    db: &Db,
    user_id: &str,
    instance_id: &str,
) -> Result<Option<String>> {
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

impl AccessGrant {
    /// Shared by immediate and deferred grants. Agents must hold each
    /// requested right explicitly, even when they hold the owner marker.
    pub fn can_delegate(&self, permissions: &[String], via_agent: bool) -> bool {
        let Ok(held) = serde_json::from_str::<Vec<String>>(&self.rights_json) else {
            return false;
        };
        (!via_agent && held.iter().any(|p| p == "owner"))
            || permissions.iter().all(|p| held.contains(p))
    }
}

pub fn check_app_access_full(
    broker: &Broker,
    db: &Db,
    user_id: &str,
    instance_id: &str,
) -> Result<Option<AccessGrant>> {
    db.with(|c| check_app_access_on(broker, c, user_id, instance_id, None))
}

/// For deferred sharing, evaluate the original delegation path inside the
/// redemption transaction. A newer access path cannot replace a revoked one.
pub(crate) fn check_app_access_on(
    broker: &Broker,
    c: &rusqlite::Connection,
    user_id: &str,
    instance_id: &str,
    required_cap: Option<&str>,
) -> Result<Option<AccessGrant>> {
    // A severed root cap is a suspended account: deny everything,
    // including shares granted by *others* (which chain under the
    // granter, not under this user's root).
    if let Some(root) = crate::users::user_root_cap_id_on(c, user_id)? {
        if broker.is_severed(&root) {
            return Ok(None);
        }
    }
    let guest = is_guest(c, user_id)?;
    // Direct grant on the instance itself, or — for spawned grains,
    // which are grain-held and never carry user rows — a derived
    // grant from the nearest ancestor the user holds. One rule:
    // whoever can reach a grain can reach everything it spawned.
    // Access is evaluated live at each request, so severing or
    // attenuating the ancestor grant re-shapes the whole subtree
    // view with no per-child bookkeeping. The walk is bounded and
    // cycle-guarded; app_instances.parent_id is platform-written
    // (create_instance, from the spawner id) and never grain-
    // settable — it is an AUTHORIZATION input here, not just the
    // shell's nesting hint.
    let mut cur = instance_id.to_string();
    let mut seen = std::collections::HashSet::new();
    while seen.insert(cur.clone()) {
        if guest && c.query_row(
            "SELECT EXISTS(SELECT 1 FROM app_instances WHERE id = ? AND guest_links = 'disabled')",
            [&cur], |r| r.get::<_, bool>(0),
        )? {
            return Ok(None);
        }
        if let Some(grant) = direct_grant(broker, c, user_id, &cur, required_cap)? {
            return Ok(Some(grant));
        }
        // Shelf leg — the third grant source (docs/shelves.md): a live
        // shelf cap the user holds ∧ a live item for this instance ∧
        // the item's authority cap alive. Evaluated per request like
        // everything else here, so unsharing the shelf, removing the
        // item, or the adder losing their own grant all converge on
        // the next request. Checked per ancestor level so a shelf
        // containing a grain also reaches what that grain spawned —
        // the same one rule as direct grants. cap_id is the USER'S
        // shelf cap: onward delegation chains under their shelf
        // access and severs with it.
        if let Some((rights, shelf_cap_id)) =
            crate::shelves::shelf_mediated_grant_on(broker, c, user_id, &cur, required_cap)?
        {
            return Ok(Some(AccessGrant {
                rights_json: serde_json::to_string(&rights).unwrap_or_else(|_| "[]".into()),
                display_tag: None,
                cap_id: Some(shelf_cap_id),
            }));
        }
        match instance_parent(c, &cur)? {
            Some(p) => cur = p,
            None => break,
        }
    }
    Ok(None)
}

/// The user's best live grant directly on `object_id`, if any: owner
/// cap first. Severed-ancestor checks only exist in the broker's
/// in-memory chain, so walk candidates until one survives is_severed
/// (an old severed owner cap must not mask a newer live share).
fn direct_grant(
    broker: &Broker,
    c: &rusqlite::Connection,
    user_id: &str,
    object_id: &str,
    required_cap: Option<&str>,
) -> Result<Option<AccessGrant>> {
    // Link token caps delegate to others. A redeemed grant inherits the
    // link's display tag when it has none of its own.
    let mut stmt = c.prepare(
        "SELECT g.id, g.rights_json, COALESCE(g.display_tag, p.display_tag)
         FROM capabilities g LEFT JOIN capabilities p ON p.id = g.parent_id
         WHERE g.subject_id = ?1 AND g.object_id = ?2 AND g.revoked_at IS NULL
           AND (?3 IS NULL OR g.id = ?3)
           AND NOT EXISTS (SELECT 1 FROM share_tokens WHERE capability_id = g.id)
         ORDER BY (g.logical = 'owner') DESC, g.created_at DESC",
    )?;
    let mut rows = stmt.query(params![user_id, object_id, required_cap])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        if !broker.is_severed(&id) {
            return Ok(Some(AccessGrant {
                cap_id: Some(id),
                rights_json: row.get(1)?,
                display_tag: row.get(2)?,
            }));
        }
    }
    Ok(None)
}

/// The live parent of an instance in the app tree, or None for a
/// root (or a deleted / unknown instance — a tombstoned link must
/// not conduct access).
fn instance_parent(c: &rusqlite::Connection, instance_id: &str) -> Result<Option<String>> {
    use rusqlite::OptionalExtension;
    Ok(c.query_row(
        "SELECT parent_id FROM app_instances
             WHERE id = ?1 AND deleted_at IS NULL",
        params![instance_id],
        |r| r.get::<_, Option<String>>(0),
    )
    .optional()?
    .flatten())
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
                offer_interface: None,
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

    // --- derived (ancestor-walk) access -----------------------------
    // Spawned grains are grain-held: no user ever gets a row on them.
    // Access derives, live and per-request, from the nearest ancestor
    // the user holds. These tests pin that rule — including the parts
    // that make it safe: severs and deletions cut the whole subtree
    // view, cycles terminate, and the walk never conducts DOWN-tree
    // (holding a child says nothing about the parent).

    /// A spawned-grain stand-in: instance row with a parent link and
    /// no user-subject capability rows.
    fn seed_child(db: &Db, id: &str, parent: &str) {
        db.with(|c| {
            c.execute(
                "INSERT INTO objects (id, type, name, created_at) VALUES (?1, 'app_instance', ?1, 1)",
                rusqlite::params![id],
            )
            .unwrap();
            c.execute(
                "INSERT INTO app_instances (id, package_id, name, state_path, route_path, status, created_at, parent_id)
                 VALUES (?1, 'pkg', ?1, '', '', 'running', 1, ?2)",
                rusqlite::params![id, parent],
            )
            .unwrap();
        });
    }

    #[test]
    fn derived_access_reaches_spawned_descendants() {
        let (broker, db) = fresh();
        seed(&db);
        seed_child(&db, "child", "inst");
        seed_child(&db, "grandchild", "child");
        set_owner(&broker, "inst", "alice", &["owner".into()]).unwrap();

        // The derived grant carries the ANCESTOR row: its rights (live
        // attenuation) and its cap_id (so onward shares chain under —
        // and sever with — the user's own access).
        let owner_cap =
            check_app_access_full(&broker, &db, "alice", "inst").unwrap().unwrap().cap_id;
        for inst in ["child", "grandchild"] {
            let g = check_app_access_full(&broker, &db, "alice", inst).unwrap().unwrap();
            assert_eq!(g.rights_json, "[\"owner\"]", "{inst}");
            assert_eq!(g.cap_id, owner_cap, "{inst}: derived cap must be the ancestor's");
        }
        assert_eq!(
            list_instances_for_user(&broker, &db, "alice").unwrap(),
            vec!["inst", "child", "grandchild"]
        );
        // Derivation is strictly up-tree: bob holding only the CHILD
        // gets nothing on the parent.
        share(&broker, "bob", "child", None);
        assert!(check_app_access_full(&broker, &db, "bob", "inst").unwrap().is_none());
        assert_eq!(
            list_instances_for_user(&broker, &db, "bob").unwrap(),
            vec!["child", "grandchild"]
        );
    }

    #[test]
    fn derived_access_tracks_share_rights_and_sever() {
        let (broker, db) = fresh();
        seed(&db);
        seed_child(&db, "child", "inst");
        set_owner(&broker, "inst", "alice", &["owner".into()]).unwrap();
        let cap_id = share(&broker, "bob", "inst", Some("review"));

        // A view of the parent is a view of its children, with the
        // SAME rights and tag — a read-only collaborator stays
        // read-only in the subtree.
        let g = check_app_access_full(&broker, &db, "bob", "child").unwrap().unwrap();
        assert_eq!(g.rights_json, "[\"edit\"]");
        assert_eq!(g.display_tag.as_deref(), Some("review"));
        assert_eq!(list_instances_for_user(&broker, &db, "bob").unwrap(), vec!["inst", "child"]);

        // Severing the parent grant blanks the subtree at the next
        // request — the revocation-correctness the runtime walk buys.
        broker.sever(&cap_id, "test").unwrap();
        assert!(check_app_access_full(&broker, &db, "bob", "child").unwrap().is_none());
        assert!(list_instances_for_user(&broker, &db, "bob").unwrap().is_empty());
        // Alice (owner) is unaffected.
        assert!(check_app_access_full(&broker, &db, "alice", "child").unwrap().is_some());
    }

    #[test]
    fn deleted_intermediate_does_not_conduct_access() {
        let (broker, db) = fresh();
        seed(&db);
        seed_child(&db, "child", "inst");
        seed_child(&db, "grandchild", "child");
        set_owner(&broker, "inst", "alice", &["owner".into()]).unwrap();
        db.with(|c| {
            c.execute("UPDATE app_instances SET deleted_at = 99 WHERE id = 'child'", []).unwrap();
        });
        // A tombstoned link is not an authorization edge: the walk
        // stops at it in both directions of use.
        assert!(check_app_access_full(&broker, &db, "alice", "grandchild").unwrap().is_none());
        assert_eq!(list_instances_for_user(&broker, &db, "alice").unwrap(), vec!["inst"]);
    }

    // --- shelf-mediated access --------------------------------------
    // The third grant source: live shelf cap ∧ live item ∧ live
    // authority, evaluated per request. These pin every revocation
    // path and the attenuation intersection.

    fn seed_user(db: &Db, id: &str) {
        db.with(|c| {
            c.execute(
                "INSERT INTO objects (id, type, name, created_at) VALUES (?1, 'user', ?1, 0)",
                rusqlite::params![id],
            )
            .unwrap();
            c.execute(
                "INSERT INTO users (id, handle, display_name, is_admin, created_at)
                 VALUES (?1, ?1, ?1, 0, 0)",
                rusqlite::params![id],
            )
            .unwrap();
        });
    }

    fn user_row(db: &Db, id: &str) -> crate::users::UserRow {
        crate::users::get_user_by_id(db, id).unwrap().unwrap()
    }

    /// Owner alice, a shelf with `inst` on it, shared view-only to
    /// carol. Returns (shelf, carol's share cap id, item id).
    fn shelf_fixture(broker: &Broker, db: &Db) -> (crate::shelves::ShelfRow, String, String) {
        seed_user(db, "carol");
        set_owner(broker, "inst", "alice", &["read".into(), "write".into(), "owner".into()])
            .unwrap();
        let alice = user_row(db, "alice");
        let carol = user_row(db, "carol");
        let shelf = crate::shelves::create_shelf(broker, db, &alice, "team").unwrap();
        let item =
            crate::shelves::add_item(broker, db, &alice, &shelf.id, "inst", None, None).unwrap();
        let share_cap =
            crate::shelves::share_shelf(broker, db, &alice, &shelf.id, &carol, &["view".into()])
                .unwrap();
        (shelf, share_cap, item.id)
    }

    #[test]
    fn shelf_grants_access_without_a_direct_cap() {
        let (broker, db) = fresh();
        seed(&db);
        let (shelf, share_cap, _) = shelf_fixture(&broker, &db);
        let g = check_app_access_full(&broker, &db, "carol", "inst").unwrap().unwrap();
        // Owner never conducts through a shelf; read/write do.
        assert_eq!(g.rights_json, "[\"read\",\"write\"]");
        // Onward delegation chains under carol's SHELF cap.
        assert_eq!(g.cap_id.as_deref(), Some(share_cap.as_str()));
        // And the grain shows up in her instance list + home projection.
        assert_eq!(list_instances_for_user(&broker, &db, "carol").unwrap(), vec!["inst"]);
        let _ = shelf;
    }

    #[test]
    fn unsharing_the_shelf_revokes_on_next_check() {
        let (broker, db) = fresh();
        seed(&db);
        let (_, share_cap, _) = shelf_fixture(&broker, &db);
        broker.sever(&share_cap, "unshared").unwrap();
        assert!(check_app_access_full(&broker, &db, "carol", "inst").unwrap().is_none());
        assert!(list_instances_for_user(&broker, &db, "carol").unwrap().is_empty());
    }

    #[test]
    fn removing_the_item_revokes_for_all_holders() {
        let (broker, db) = fresh();
        seed(&db);
        let (shelf, _, item_id) = shelf_fixture(&broker, &db);
        assert!(crate::shelves::remove_item(&db, &shelf.id, &item_id).unwrap());
        assert!(check_app_access_full(&broker, &db, "carol", "inst").unwrap().is_none());
    }

    #[test]
    fn severing_the_adders_authority_kills_the_item() {
        let (broker, db) = fresh();
        seed(&db);
        let (_, _, _) = shelf_fixture(&broker, &db);
        // Reassigning ownership severs alice's owner cap — the item's
        // authority — so the shelf stops conducting even though the
        // shelf share itself is untouched.
        set_owner(&broker, "inst", "bob", &["owner".into()]).unwrap();
        assert!(check_app_access_full(&broker, &db, "carol", "inst").unwrap().is_none());
    }

    #[test]
    fn suspending_the_curator_kills_the_shelf() {
        let (broker, db) = fresh();
        seed(&db);
        let (_, _, _) = shelf_fixture(&broker, &db);
        let alice_root = crate::users::ensure_user_root_cap(&db, "alice").unwrap();
        broker.sever(&alice_root, "account suspended").unwrap();
        // Both legs die at once (owner cap AND authority cap chain
        // under alice's root); either alone would deny.
        assert!(check_app_access_full(&broker, &db, "carol", "inst").unwrap().is_none());
    }

    #[test]
    fn shelf_reaches_spawned_descendants() {
        let (broker, db) = fresh();
        seed(&db);
        seed_child(&db, "child", "inst");
        let (_, _, _) = shelf_fixture(&broker, &db);
        let g = check_app_access_full(&broker, &db, "carol", "child").unwrap().unwrap();
        assert_eq!(g.rights_json, "[\"read\",\"write\"]");
        assert_eq!(
            list_instances_for_user(&broker, &db, "carol").unwrap(),
            vec!["inst", "child"],
            "descendant pass runs after the shelf fold"
        );
    }

    #[test]
    fn disabled_guest_access_stops_shelf_and_spawn_inheritance() {
        let (broker, db) = fresh();
        seed(&db);
        seed_child(&db, "child", "inst");
        seed_child(&db, "grandchild", "child");
        shelf_fixture(&broker, &db);
        db.with(|c| c.execute("UPDATE users SET is_anonymous = 1 WHERE id = 'carol'", [])).unwrap();
        let can_open = |id| check_app_access(&broker, &db, "carol", id).unwrap().is_some();
        assert!(can_open("grandchild"));
        db.with(|c| {
            c.execute("UPDATE app_instances SET guest_links='disabled' WHERE id='child'", [])
        })
        .unwrap();
        assert!(can_open("inst") && !can_open("child") && !can_open("grandchild"));
        assert_eq!(list_instances_for_user(&broker, &db, "carol").unwrap(), ["inst"]);
        assert!(check_app_access(&broker, &db, "alice", "grandchild").unwrap().is_some());
        db.with(|c| {
            c.execute("UPDATE app_instances SET guest_links='disabled' WHERE id='inst'", [])
        })
        .unwrap();
        assert!(!can_open("inst"));
    }

    #[test]
    fn direct_grant_beats_shelf_grant() {
        let (broker, db) = fresh();
        seed(&db);
        let (_, _, _) = shelf_fixture(&broker, &db);
        // Carol also gets a direct (narrower) share; the direct cap
        // wins — its rights and its cap_id.
        let direct = share(&broker, "carol", "inst", None);
        let g = check_app_access_full(&broker, &db, "carol", "inst").unwrap().unwrap();
        assert_eq!(g.cap_id.as_deref(), Some(direct.as_str()));
        assert_eq!(g.rights_json, "[\"edit\"]");
    }

    #[test]
    fn item_rights_intersect_authority_live() {
        let (broker, db) = fresh();
        seed(&db);
        seed_user(&db, "carol");
        set_owner(&broker, "inst", "alice", &["owner".into()]).unwrap();
        // dave holds read+write via a share and curates his own shelf.
        seed_user(&db, "dave");
        let dave_cap = broker
            .grant_capability(&GrantParams {
                subject_id: "dave".into(),
                object_id: "inst".into(),
                rights: vec!["read".into(), "write".into()],
                parent_id: None,
                logical: None,
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();
        let dave = user_row(&db, "dave");
        let carol = user_row(&db, "carol");
        let shelf = crate::shelves::create_shelf(&broker, &db, &dave, "mine").unwrap();
        crate::shelves::add_item(&broker, &db, &dave, &shelf.id, "inst", None, None).unwrap();
        crate::shelves::share_shelf(&broker, &db, &dave, &shelf.id, &carol, &["view".into()])
            .unwrap();
        assert_eq!(
            check_app_access_full(&broker, &db, "carol", "inst").unwrap().unwrap().rights_json,
            "[\"read\",\"write\"]"
        );
        // Attenuate dave's own grant in place: the shelf narrows with
        // it on the very next check — no propagation step.
        db.with(|c| {
            c.execute(
                "UPDATE capabilities SET rights_json = '[\"read\"]' WHERE id = ?1",
                rusqlite::params![dave_cap],
            )
            .unwrap();
        });
        assert_eq!(
            check_app_access_full(&broker, &db, "carol", "inst").unwrap().unwrap().rights_json,
            "[\"read\"]"
        );
    }

    #[test]
    fn parent_cycle_terminates_and_denies() {
        let (broker, db) = fresh();
        seed(&db);
        seed_child(&db, "a", "b");
        seed_child(&db, "b", "a");
        set_owner(&broker, "inst", "alice", &["owner".into()]).unwrap();
        // A corrupt tree (never platform-written, but pinned anyway):
        // the walk terminates and the cycle grants nothing.
        assert!(check_app_access_full(&broker, &db, "alice", "a").unwrap().is_none());
        assert_eq!(list_instances_for_user(&broker, &db, "alice").unwrap(), vec!["inst"]);
    }
}
