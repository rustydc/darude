// Named, shareable shelves — labeled collections of grains
// (migration 0038; the design discussion lives in docs/shelves.md).
//
// A shelf is a platform object, not a grain: rows here, an objects row
// (type 'shelf'), and an owner capability parented to the owner's root
// cap. Items are labeled edges to instances; each rides the authority
// cap its adder held at add time. Sharing a shelf is an ordinary
// capability grant on the shelf object, chained under the granter's own
// shelf cap — the same delegation discipline as grain shares.
//
// Access THROUGH a shelf is never materialized. The shelf leg of
// owners::check_app_access_full calls shelf_mediated_grant per request:
//
//     holder's live shelf cap
//   ∧ item row present
//   ∧ item's authority cap alive (is_severed walk)
//   → rights = item.rights ∩ authority cap's live rights, minus 'owner'
//
// so every revocation path — unshare the shelf, remove the item, sever
// or attenuate the adder's own grant, suspend the owner — converges on
// the holder's next request with no per-holder bookkeeping. This is the
// same live-walk choice the ancestor rule in owners.rs documents; a
// conjunction of two chains cannot be one materialized parent chain.
//
// Rights vocabulary ON the shelf itself: 'view' (list + open entries)
// and 'edit' (add/remove/relabel/reorder items). Edit is a delegation
// amplifier — adding a grain shares it with every holder — which the
// share UI states explicitly. Rights an item conveys on its GRAIN are
// the grain's own vocabulary, chosen by the adder as a subset of what
// they hold; the shelf-level right never remaps them.

use anyhow::{anyhow, Result};
use darude_broker::{Broker, Db, GrantParams};
use rusqlite::params;
use uuid::Uuid;

use crate::auth::wall_clock_millis;
use crate::users::UserRow;

pub const RIGHT_VIEW: &str = "view";
pub const RIGHT_EDIT: &str = "edit";

#[derive(Debug, Clone)]
pub struct ShelfRow {
    pub id: String,
    pub owner_id: String,
    pub name: String,
    pub owner_cap: String,
    pub created_at: i64,
}

#[derive(Debug, Clone)]
pub struct ShelfItemRow {
    pub id: String,
    pub shelf_id: String,
    pub instance_id: String,
    pub label: String,
    pub rights: Vec<String>,
    pub authority_cap: String,
    pub position: i64,
    pub added_by: String,
}

/// The caller's live grant on a shelf: their best surviving cap row.
#[derive(Debug, Clone)]
pub struct ShelfGrant {
    pub cap_id: String,
    pub rights: Vec<String>,
    pub is_owner: bool,
}

impl ShelfGrant {
    pub fn can(&self, right: &str) -> bool {
        self.is_owner || self.rights.iter().any(|r| r == right)
    }
}

fn parse_rights(json: &str) -> Vec<String> {
    serde_json::from_str(json).unwrap_or_default()
}

// --- shelf lifecycle ----------------------------------------------------

/// Create a shelf owned by `owner`. Mints the objects row and the owner
/// cap (parented to the owner's root cap, so account suspension severs
/// the shelf and every share chained beneath it).
pub fn create_shelf(broker: &Broker, db: &Db, owner: &UserRow, name: &str) -> Result<ShelfRow> {
    let name = name.trim();
    if name.is_empty() {
        return Err(anyhow!("shelf name required"));
    }
    let id = format!("shelf-{}", Uuid::new_v4());
    let now = wall_clock_millis();
    db.with(|c| -> Result<()> {
        c.execute(
            "INSERT INTO objects (id, type, name, created_at) VALUES (?1, 'shelf', ?2, ?3)",
            params![id, name, now],
        )?;
        Ok(())
    })?;
    let root = crate::users::ensure_user_root_cap(db, &owner.id)?;
    let owner_cap = broker.grant_capability(&GrantParams {
        subject_id: owner.id.clone(),
        object_id: id.clone(),
        rights: vec![RIGHT_VIEW.into(), RIGHT_EDIT.into()],
        parent_id: Some(root),
        logical: Some("owner".into()),
        display_tag: None,
        offerer_username: None,
        offer_label: None,
        offer_interface: None,
    })?;
    db.with(|c| -> Result<()> {
        c.execute(
            "INSERT INTO shelves (id, owner_id, name, owner_cap, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, owner.id, name, owner_cap, now],
        )?;
        Ok(())
    })?;
    Ok(ShelfRow { id, owner_id: owner.id.clone(), name: name.into(), owner_cap, created_at: now })
}

pub fn get_shelf(db: &Db, shelf_id: &str) -> Result<Option<ShelfRow>> {
    db.with(|c| -> Result<Option<ShelfRow>> {
        Ok(c.query_row(
            "SELECT id, owner_id, name, owner_cap, created_at FROM shelves WHERE id = ?1",
            params![shelf_id],
            |r| {
                Ok(ShelfRow {
                    id: r.get(0)?,
                    owner_id: r.get(1)?,
                    name: r.get(2)?,
                    owner_cap: r.get(3)?,
                    created_at: r.get(4)?,
                })
            },
        )
        .ok())
    })
}

pub fn rename_shelf(db: &Db, shelf_id: &str, name: &str) -> Result<()> {
    let name = name.trim();
    if name.is_empty() {
        return Err(anyhow!("shelf name required"));
    }
    db.with(|c| -> Result<()> {
        c.execute("UPDATE shelves SET name = ?2 WHERE id = ?1", params![shelf_id, name])?;
        c.execute("UPDATE objects SET name = ?2 WHERE id = ?1", params![shelf_id, name])?;
        Ok(())
    })
}

/// Delete a shelf: sever the owner cap (every share chains beneath it,
/// so all holders lose access transitively) and drop the rows. The
/// capability rows stay, revoked, for audit legibility.
pub fn delete_shelf(broker: &Broker, db: &Db, shelf: &ShelfRow) -> Result<()> {
    broker.sever(&shelf.owner_cap, "shelf deleted")?;
    db.with(|c| -> Result<()> {
        c.execute("DELETE FROM shelf_items WHERE shelf_id = ?1", params![shelf.id])?;
        c.execute("DELETE FROM shelves WHERE id = ?1", params![shelf.id])?;
        c.execute("DELETE FROM objects WHERE id = ?1", params![shelf.id])?;
        Ok(())
    })
}

// --- grants on the shelf ------------------------------------------------

/// The user's best live cap on `shelf_id` (owner cap first, same rule
/// as owners::direct_grant). None ⇒ no access to the shelf at all.
pub fn shelf_grant(
    broker: &Broker,
    db: &Db,
    user_id: &str,
    shelf_id: &str,
) -> Result<Option<ShelfGrant>> {
    db.with(|c| shelf_grant_on(broker, c, user_id, shelf_id, None))
}

/// Check a particular grant, even if the user also holds another live
/// grant for this shelf. Saved delegations must stay under their parent.
pub fn shelf_grant_by_id(
    broker: &Broker,
    db: &Db,
    user_id: &str,
    shelf_id: &str,
    cap_id: &str,
) -> Result<Option<ShelfGrant>> {
    db.with(|c| shelf_grant_on(broker, c, user_id, shelf_id, Some(cap_id)))
}

fn shelf_grant_on(
    broker: &Broker,
    c: &rusqlite::Connection,
    user_id: &str,
    shelf_id: &str,
    required_cap: Option<&str>,
) -> Result<Option<ShelfGrant>> {
    let mut stmt = c.prepare(
        "SELECT id, rights_json, logical FROM capabilities
         WHERE subject_id = ?1 AND object_id = ?2 AND revoked_at IS NULL
           AND (?3 IS NULL OR id = ?3)
         ORDER BY (logical = 'owner') DESC, created_at DESC",
    )?;
    let mut rows = stmt.query(params![user_id, shelf_id, required_cap])?;
    while let Some(row) = rows.next()? {
        let cap_id: String = row.get(0)?;
        if !broker.is_severed(&cap_id) {
            return Ok(Some(ShelfGrant {
                cap_id,
                rights: parse_rights(&row.get::<_, String>(1)?),
                is_owner: row.get::<_, Option<String>>(2)?.as_deref() == Some("owner"),
            }));
        }
    }
    Ok(None)
}

/// Share the shelf with `target`. Anyone with a live grant can pass it
/// on (the grain-share rule); the new grant chains under the granter's
/// own cap and its rights are capped to the granter's. Admins with no
/// grant share unparented, also mirroring grain shares.
pub fn share_shelf(
    broker: &Broker,
    db: &Db,
    granter: &UserRow,
    shelf_id: &str,
    target: &UserRow,
    rights: &[String],
) -> Result<String> {
    let grant = shelf_grant(broker, db, &granter.id, shelf_id)?;
    let (parent_id, cap) = match grant {
        Some(g) => (Some(g.cap_id.clone()), Some(g)),
        None if granter.is_admin => (None, None),
        None => return Err(anyhow!("no access to shelf")),
    };
    let effective: Vec<String> = rights
        .iter()
        .filter(|r| {
            (r.as_str() == RIGHT_VIEW || r.as_str() == RIGHT_EDIT)
                && cap.as_ref().map(|g| g.can(r)).unwrap_or(true)
        })
        .cloned()
        .collect();
    if effective.is_empty() {
        return Err(anyhow!("no shareable rights (pick view and/or edit)"));
    }
    broker.grant_capability(&GrantParams {
        subject_id: target.id.clone(),
        object_id: shelf_id.into(),
        rights: effective,
        parent_id,
        logical: None,
        display_tag: None,
        offerer_username: Some(granter.handle.clone()),
        offer_label: None,
        offer_interface: None,
    })
}

/// The wire interface a shelf-to-GRAIN share is granted at (the same
/// capnp Shelf type as the home shelf, under its own dotted name so
/// the grant is ordinary shareable authority — never platform-synth —
/// and lowers into an agent's tool list via Self.held()).
pub const SHELVES_IFACE: &str = "shelves.v1";

/// Share the shelf with a GRAIN (docs/shelves.md, the agent leg): the
/// grant's subject is the instance, so it lands in that grain's
/// Self.held() stash and the platform vends a shelf-scoped cap for it.
/// Same discipline as the user share — chains under the granter's own
/// shelf cap, rights capped to the granter's — plus one extra gate:
/// the granter must hold the TARGET grain (you provision your own
/// agent; you don't push shelves into someone else's grain).
/// `offer_label` carries the shelf name (frozen at share time — the
/// edge-name doctrine), which becomes the agent-side tool name.
pub fn share_shelf_with_grain(
    broker: &Broker,
    db: &Db,
    granter: &UserRow,
    shelf: &ShelfRow,
    instance_id: &str,
    rights: &[String],
) -> Result<String> {
    let grant = shelf_grant(broker, db, &granter.id, &shelf.id)?;
    let (parent_id, cap) = match grant {
        Some(g) => (Some(g.cap_id.clone()), Some(g)),
        None if granter.is_admin => (None, None),
        None => return Err(anyhow!("no access to shelf")),
    };
    if crate::owners::check_app_access_full(broker, db, &granter.id, instance_id)?.is_none()
        && !granter.is_admin
    {
        return Err(anyhow!("no access to that grain"));
    }
    let effective: Vec<String> = rights
        .iter()
        .filter(|r| {
            (r.as_str() == RIGHT_VIEW || r.as_str() == RIGHT_EDIT)
                && cap.as_ref().map(|g| g.can(r)).unwrap_or(true)
        })
        .cloned()
        .collect();
    if effective.is_empty() {
        return Err(anyhow!("no shareable rights (pick view and/or edit)"));
    }
    broker.grant_capability(&GrantParams {
        subject_id: instance_id.into(),
        object_id: shelf.id.clone(),
        rights: effective,
        parent_id,
        logical: None,
        display_tag: Some("shelf-share".into()),
        offerer_username: Some(granter.handle.clone()),
        offer_label: Some(shelf.name.clone()),
        offer_interface: Some(SHELVES_IFACE.into()),
    })
}

/// Insert an item on behalf of a GRAIN holder (the capnp Shelf.add
/// path): the authority cap is the broker row behind the caretaker the
/// grain passed — already validated by the caller as subject == the
/// grain. Conveyed rights are that row's, minus 'owner' (a grain adds
/// what it holds; there is no narrower pick on this surface). Label
/// defaults to the instance's display name.
pub fn add_item_with_authority(
    db: &Db,
    shelf_id: &str,
    instance_id: &str,
    label: Option<&str>,
    conveyed: Vec<String>,
    authority_cap: &str,
    added_by: &str,
) -> Result<ShelfItemRow> {
    let conveyed: Vec<String> = conveyed.into_iter().filter(|r| r != "owner").collect();
    let label: String = match label.map(str::trim).filter(|s| !s.is_empty()) {
        Some(l) => l.to_string(),
        None => db
            .with(|c| {
                c.query_row(
                    "SELECT name FROM app_instances WHERE id = ?1 AND deleted_at IS NULL",
                    params![instance_id],
                    |r| r.get::<_, String>(0),
                )
                .ok()
            })
            .ok_or_else(|| anyhow!("no such instance"))?,
    };
    let id = format!("item-{}", Uuid::new_v4());
    let now = wall_clock_millis();
    let rights_json = serde_json::to_string(&conveyed)?;
    let position: i64 = db.with(|c| {
        c.query_row(
            "SELECT COALESCE(MAX(position) + 1, 0) FROM shelf_items WHERE shelf_id = ?1",
            params![shelf_id],
            |r| r.get(0),
        )
        .unwrap_or(0)
    });
    db.with(|c| -> Result<()> {
        c.execute(
            "INSERT INTO shelf_items
               (id, shelf_id, instance_id, label, rights_json, authority_cap, position, added_by, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![id, shelf_id, instance_id, label, rights_json, authority_cap, position, added_by, now],
        )?;
        Ok(())
    })
    .map_err(|e| {
        if e.to_string().contains("UNIQUE") {
            anyhow!("grain is already on this shelf")
        } else {
            e
        }
    })?;
    Ok(ShelfItemRow {
        id,
        shelf_id: shelf_id.into(),
        instance_id: instance_id.into(),
        label,
        rights: conveyed,
        authority_cap: authority_cap.into(),
        position,
        added_by: added_by.into(),
    })
}

/// A GRAIN's live grant on a shelf (the shelves.v1 share): its best
/// surviving cap row, same shape as the user-side `shelf_grant`.
pub fn grain_shelf_grant(
    broker: &Broker,
    db: &Db,
    instance_id: &str,
    shelf_id: &str,
) -> Result<Option<ShelfGrant>> {
    shelf_grant(broker, db, instance_id, shelf_id)
}

/// Live non-owner caps on the shelf, for the owner's share list.
/// Returns (cap_id, subject user id, rights, granter handle).
pub fn list_shares(
    broker: &Broker,
    db: &Db,
    shelf_id: &str,
) -> Result<Vec<(String, String, Vec<String>, Option<String>)>> {
    let rows: Vec<(String, String, String, Option<String>, Option<String>)> =
        db.with(|c| -> Result<_> {
            let mut stmt = c.prepare(
                "SELECT id, subject_id, rights_json, logical, offerer_username
                 FROM capabilities
                 WHERE object_id = ?1 AND revoked_at IS NULL
                 ORDER BY created_at ASC",
            )?;
            let rows = stmt.query_map(params![shelf_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
    Ok(rows
        .into_iter()
        .filter(|(id, _, _, logical, _)| {
            logical.as_deref() != Some("owner") && !broker.is_severed(id)
        })
        .map(|(id, subject, rights_json, _, offerer)| {
            (id, subject, parse_rights(&rights_json), offerer)
        })
        .collect())
}

// --- items --------------------------------------------------------------

/// Add a grain to a shelf. Requires 'edit' on the shelf AND a live
/// grant on the grain (the item's authority — an admin with no cap row
/// cannot add, because the item would have nothing to ride on).
/// `label` defaults to the adder's home-shelf alias for the grain, else
/// the instance's display name — then freezes (edge-name doctrine).
/// `rights` defaults to everything the adder holds minus 'owner'.
pub fn add_item(
    broker: &Broker,
    db: &Db,
    adder: &UserRow,
    shelf_id: &str,
    instance_id: &str,
    label: Option<&str>,
    rights: Option<&[String]>,
) -> Result<ShelfItemRow> {
    let grant = shelf_grant(broker, db, &adder.id, shelf_id)?
        .ok_or_else(|| anyhow!("no access to shelf"))?;
    if !grant.can(RIGHT_EDIT) {
        return Err(anyhow!("shelf grant does not include edit"));
    }
    let access = crate::owners::check_app_access_full(broker, db, &adder.id, instance_id)?
        .ok_or_else(|| anyhow!("no access to grain"))?;
    let authority_cap =
        access.cap_id.ok_or_else(|| anyhow!("no capability row to anchor the item on"))?;
    let held: Vec<String> = parse_rights(&access.rights_json);
    let conveyed: Vec<String> = match rights {
        Some(req) => held.iter().filter(|r| req.contains(r)).cloned().collect(),
        None => held.clone(),
    }
    .into_iter()
    .filter(|r| r != "owner")
    .collect();

    // Default label: the adder's alias if they set one, else the
    // instance's display name (the owner's default label).
    let label: String = match label.map(str::trim).filter(|s| !s.is_empty()) {
        Some(l) => l.to_string(),
        None => {
            let alias: Option<String> = db.with(|c| {
                c.query_row(
                    "SELECT label FROM shelf_entries
                     WHERE user_id = ?1 AND kind = 'grain' AND ref_id = ?2",
                    params![adder.id, instance_id],
                    |r| r.get::<_, Option<String>>(0),
                )
                .ok()
                .flatten()
            });
            match alias {
                Some(a) => a,
                None => db
                    .with(|c| {
                        c.query_row(
                            "SELECT name FROM app_instances WHERE id = ?1 AND deleted_at IS NULL",
                            params![instance_id],
                            |r| r.get::<_, String>(0),
                        )
                        .ok()
                    })
                    .ok_or_else(|| anyhow!("no such instance"))?,
            }
        }
    };

    let id = format!("item-{}", Uuid::new_v4());
    let now = wall_clock_millis();
    let rights_json = serde_json::to_string(&conveyed)?;
    let position: i64 = db.with(|c| {
        c.query_row(
            "SELECT COALESCE(MAX(position) + 1, 0) FROM shelf_items WHERE shelf_id = ?1",
            params![shelf_id],
            |r| r.get(0),
        )
        .unwrap_or(0)
    });
    db.with(|c| -> Result<()> {
        c.execute(
            "INSERT INTO shelf_items
               (id, shelf_id, instance_id, label, rights_json, authority_cap, position, added_by, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![id, shelf_id, instance_id, label, rights_json, authority_cap, position, adder.id, now],
        )?;
        Ok(())
    })
    .map_err(|e| {
        // UNIQUE(shelf_id, instance_id) — surfacing it beats a bare 500.
        if e.to_string().contains("UNIQUE") {
            anyhow!("grain is already on this shelf")
        } else {
            e
        }
    })?;
    Ok(ShelfItemRow {
        id,
        shelf_id: shelf_id.into(),
        instance_id: instance_id.into(),
        label,
        rights: conveyed,
        authority_cap,
        position,
        added_by: adder.id.clone(),
    })
}

pub fn remove_item(db: &Db, shelf_id: &str, item_id: &str) -> Result<bool> {
    let n = db.with(|c| -> Result<usize> {
        Ok(c.execute(
            "DELETE FROM shelf_items WHERE id = ?1 AND shelf_id = ?2",
            params![item_id, shelf_id],
        )?)
    })?;
    Ok(n > 0)
}

pub fn relabel_item(db: &Db, shelf_id: &str, item_id: &str, label: &str) -> Result<()> {
    let label = label.trim();
    if label.is_empty() {
        return Err(anyhow!("label required"));
    }
    db.with(|c| -> Result<()> {
        c.execute(
            "UPDATE shelf_items SET label = ?3 WHERE id = ?1 AND shelf_id = ?2",
            params![item_id, shelf_id, label],
        )?;
        Ok(())
    })
}

pub fn reorder_items(db: &Db, shelf_id: &str, order: &[String]) -> Result<()> {
    db.with(|c| -> Result<()> {
        for (pos, item_id) in order.iter().enumerate() {
            c.execute(
                "UPDATE shelf_items SET position = ?3 WHERE id = ?1 AND shelf_id = ?2",
                params![item_id, shelf_id, pos as i64],
            )?;
        }
        Ok(())
    })
}

/// Items of a shelf, position-ordered, DEAD ITEMS INCLUDED — callers
/// that render filter through `item_is_live`; the access walk does its
/// own liveness check.
pub fn list_items(db: &Db, shelf_id: &str) -> Result<Vec<ShelfItemRow>> {
    db.with(|c| -> Result<Vec<ShelfItemRow>> {
        let mut stmt = c.prepare(
            "SELECT id, shelf_id, instance_id, label, rights_json, authority_cap, position, added_by
             FROM shelf_items WHERE shelf_id = ?1 ORDER BY position ASC, created_at ASC",
        )?;
        let rows = stmt.query_map(params![shelf_id], |r| {
            Ok(ShelfItemRow {
                id: r.get(0)?,
                shelf_id: r.get(1)?,
                instance_id: r.get(2)?,
                label: r.get(3)?,
                rights: parse_rights(&r.get::<_, String>(4)?),
                authority_cap: r.get(5)?,
                position: r.get(6)?,
                added_by: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })
}

/// An item conducts access iff its authority cap survives (directly and
/// through its sever chain) and its instance isn't tombstoned.
pub fn item_is_live(broker: &Broker, db: &Db, item: &ShelfItemRow) -> bool {
    if broker.is_severed(&item.authority_cap) {
        return false;
    }
    let revoked: Option<i64> =
        broker.get_capability(&item.authority_cap).ok().flatten().and_then(|c| c.revoked_at);
    if revoked.is_some() {
        return false;
    }
    db.with(|c| {
        c.query_row(
            "SELECT 1 FROM app_instances WHERE id = ?1 AND deleted_at IS NULL",
            params![item.instance_id],
            |_| Ok(()),
        )
        .is_ok()
    })
}

/// The item's rights as conducted TODAY: what it conveys, intersected
/// with the authority cap's current rights (live attenuation — if the
/// adder's own grant was narrowed after the add, the shelf narrows
/// with it), never 'owner'.
pub fn item_effective_rights(broker: &Broker, item: &ShelfItemRow) -> Vec<String> {
    let authority: Vec<String> = broker
        .get_capability(&item.authority_cap)
        .ok()
        .flatten()
        .map(|c| parse_rights(&c.rights_json))
        .unwrap_or_default();
    effective_rights(&item.rights, &authority)
}

fn effective_rights(rights: &[String], authority: &[String]) -> Vec<String> {
    rights
        .iter()
        .filter(|r| r.as_str() != "owner" && authority.iter().any(|a| a == *r))
        .cloned()
        .collect()
}

// --- the access leg -----------------------------------------------------

/// Shelf-mediated grant of `instance_id` to `user_id`, if any: the
/// conjunction the module header describes, evaluated live. Among
/// multiple conducting shelves, the widest rights win. Returns the
/// effective grain rights plus the USER'S SHELF CAP id — onward
/// delegation chains under the holder's shelf access, so unsharing the
/// shelf severs everything they passed on, transitively.
pub fn shelf_mediated_grant(
    broker: &Broker,
    db: &Db,
    user_id: &str,
    instance_id: &str,
) -> Result<Option<(Vec<String>, String)>> {
    db.with(|c| shelf_mediated_grant_on(broker, c, user_id, instance_id, None))
}

pub(crate) fn shelf_mediated_grant_on(
    broker: &Broker,
    c: &rusqlite::Connection,
    user_id: &str,
    instance_id: &str,
    required_cap: Option<&str>,
) -> Result<Option<(Vec<String>, String)>> {
    let mut stmt = c.prepare(
        "SELECT i.shelf_id, i.rights_json, a.id, a.rights_json
         FROM shelf_items i
         JOIN capabilities a ON a.id = i.authority_cap AND a.revoked_at IS NULL
         JOIN app_instances g ON g.id = i.instance_id AND g.deleted_at IS NULL
         WHERE i.instance_id = ?1",
    )?;
    let mut rows = stmt.query([instance_id])?;
    let mut best: Option<(Vec<String>, String)> = None;
    while let Some(row) = rows.next()? {
        if broker.is_severed(&row.get::<_, String>(2)?) {
            continue;
        }
        let shelf_id: String = row.get(0)?;
        let Some(grant) = shelf_grant_on(broker, c, user_id, &shelf_id, required_cap)? else {
            continue;
        };
        if !grant.is_owner && !grant.can(RIGHT_VIEW) {
            continue;
        }
        let rights = effective_rights(
            &parse_rights(&row.get::<_, String>(1)?),
            &parse_rights(&row.get::<_, String>(3)?),
        );
        if rights.is_empty() {
            continue;
        }
        if best.as_ref().map(|(r, _)| rights.len() > r.len()).unwrap_or(true) {
            best = Some((rights, grant.cap_id));
        }
    }
    Ok(best)
}

/// Instances reachable via shelves the user holds — the projection
/// source list_instances_for_user folds in so shelf-shared grains show
/// up in the recipient's grain list like any other access.
pub fn shelf_instances_for_user(broker: &Broker, db: &Db, user_id: &str) -> Result<Vec<String>> {
    // Shelves the user holds a live cap on.
    let shelf_ids: Vec<String> = db.with(|c| -> Result<Vec<String>> {
        let mut stmt = c.prepare(
            "SELECT DISTINCT s.id FROM shelves s
               JOIN capabilities cap ON cap.object_id = s.id
              WHERE cap.subject_id = ?1 AND cap.revoked_at IS NULL",
        )?;
        let rows = stmt.query_map(params![user_id], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    let mut out = Vec::new();
    for shelf_id in shelf_ids {
        if shelf_grant(broker, db, user_id, &shelf_id)?.is_none() {
            continue;
        }
        for item in list_items(db, &shelf_id)? {
            if item_is_live(broker, db, &item) && !item_effective_rights(broker, &item).is_empty() {
                out.push(item.instance_id);
            }
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}
