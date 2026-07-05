// Powerbox consent requests (docs/powerbox.md) — the queue side.
//
// A grain files a request for an interface it was never wired with
// (via the platform-served powerbox_request.v1 cap); the grain's OWNER
// resolves it from the shell. This module is the Send, Db-only core
// both doors share: the capnp server inserts here, the HTTP handlers
// list/resolve here. No authority moves through this table — approval
// rides the ordinary offer machinery (rpc::offer), and the row just
// records the decision.

use anyhow::{anyhow, Result};
use darude_broker::Db;
use rusqlite::params;

#[derive(Debug, Clone)]
pub struct RequestRow {
    pub id: String,
    pub instance_id: String,
    pub interface: String,
    pub reason: String,
    pub label: String,
    pub slot: String,
    pub status: String,
    pub source_instance_id: Option<String>,
    pub resolved_by: Option<String>,
    pub created_at: i64,
    pub resolved_at: Option<i64>,
}

fn row_from(r: &rusqlite::Row<'_>) -> rusqlite::Result<RequestRow> {
    Ok(RequestRow {
        id: r.get(0)?,
        instance_id: r.get(1)?,
        interface: r.get(2)?,
        reason: r.get(3)?,
        label: r.get(4)?,
        slot: r.get(5)?,
        status: r.get(6)?,
        source_instance_id: r.get(7)?,
        resolved_by: r.get(8)?,
        created_at: r.get(9)?,
        resolved_at: r.get(10)?,
    })
}

const COLS: &str = "id, instance_id, interface, reason, label, slot, status, \
                    source_instance_id, resolved_by, created_at, resolved_at";

/// File a request. Idempotent while pending: an identical
/// (instance, interface, label, slot) pending request returns the
/// existing id instead of piling up duplicates — a grain that retries
/// on restart doesn't spam its owner.
pub fn create_request(
    db: &Db,
    instance_id: &str,
    interface: &str,
    reason: &str,
    label: &str,
    slot: &str,
) -> Result<String> {
    if interface.is_empty() {
        return Err(anyhow!("request needs an interface name"));
    }
    // The consent surface lists requests by owner; platform-synthesized
    // interfaces are never introducible (they're platform-granted at
    // launch, and handing one over would be an authority-class jump).
    if crate::rpc::is_platform_synth(interface) {
        return Err(anyhow!("{interface} is platform-synthesized; it cannot be requested"));
    }
    let existing: Option<String> = db.with(|c| {
        c.query_row(
            "SELECT id FROM powerbox_requests
             WHERE instance_id = ?1 AND interface = ?2 AND label = ?3 AND slot = ?4
               AND status = 'pending'",
            params![instance_id, interface, label, slot],
            |r| r.get(0),
        )
        .ok()
    });
    if let Some(id) = existing {
        return Ok(id);
    }
    let id = uuid::Uuid::new_v4().to_string();
    db.with(|c| {
        c.execute(
            "INSERT INTO powerbox_requests
               (id, instance_id, interface, reason, label, slot, status, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7)",
            params![id, instance_id, interface, reason, label, slot, now_millis()],
        )
    })?;
    Ok(id)
}

pub fn get_request(db: &Db, id: &str) -> Result<Option<RequestRow>> {
    Ok(db.with(|c| {
        c.query_row(
            &format!("SELECT {COLS} FROM powerbox_requests WHERE id = ?1"),
            params![id],
            |r| row_from(r),
        )
        .ok()
    }))
}

/// Pending requests the given user is entitled to decide: requests
/// from instances they OWN (via the instance_owners view — live owner
/// caps only, so a suspended owner's queue goes dark with their root).
/// Admins pass `None` and see everything pending.
pub fn list_pending(db: &Db, decider_user_id: Option<&str>) -> Result<Vec<RequestRow>> {
    db.with(|c| -> Result<Vec<RequestRow>> {
        let rows = match decider_user_id {
            Some(uid) => {
                let mut stmt = c.prepare(&format!(
                    "SELECT {COLS} FROM powerbox_requests r
                     WHERE r.status = 'pending'
                       AND EXISTS (SELECT 1 FROM instance_owners io
                                   WHERE io.instance_id = r.instance_id
                                     AND io.user_id = ?1)
                     ORDER BY r.created_at ASC"
                ))?;
                let out = stmt
                    .query_map(params![uid], |r| row_from(r))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                out
            }
            None => {
                let mut stmt = c.prepare(&format!(
                    "SELECT {COLS} FROM powerbox_requests
                     WHERE status = 'pending' ORDER BY created_at ASC"
                ))?;
                let out = stmt
                    .query_map([], |r| row_from(r))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                out
            }
        };
        Ok(rows)
    })
}

/// Whether `user_id` may decide this request: owner of the requesting
/// instance. (Admins are handled at the HTTP layer.)
pub fn may_decide(db: &Db, user_id: &str, req: &RequestRow) -> bool {
    crate::owners::get_owner(db, &req.instance_id)
        .ok()
        .flatten()
        .map(|owner| owner == user_id)
        .unwrap_or(false)
}

/// Record a resolution. Only a pending request resolves; the guard is
/// in the UPDATE so two racing deciders can't both win.
pub fn resolve_request(
    db: &Db,
    id: &str,
    approved: bool,
    source_instance_id: Option<&str>,
    resolved_by: &str,
) -> Result<()> {
    let status = if approved { "approved" } else { "denied" };
    let n = db.with(|c| {
        c.execute(
            "UPDATE powerbox_requests
             SET status = ?2, source_instance_id = ?3, resolved_by = ?4, resolved_at = ?5
             WHERE id = ?1 AND status = 'pending'",
            params![id, status, source_instance_id, resolved_by, now_millis()],
        )
    })?;
    if n == 0 {
        return Err(anyhow!("request {id} is not pending"));
    }
    Ok(())
}

fn now_millis() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use darude_broker::Broker;

    fn fresh() -> (Db, Broker) {
        let db = Db::memory().unwrap();
        let broker = Broker::new(db.clone()).unwrap();
        db.with(|c| {
            for (id, ty) in [("alice", "user"), ("bob", "user"), ("inst", "app_instance")] {
                c.execute(
                    "INSERT INTO objects (id, type, name, created_at) VALUES (?1, ?2, ?3, 0)",
                    params![id, ty, id],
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
        crate::owners::set_owner(&broker, "inst", "alice", &["owner".into()]).unwrap();
        (db, broker)
    }

    #[test]
    fn create_is_idempotent_while_pending() {
        let (db, _b) = fresh();
        let a = create_request(&db, "inst", "llm.chat.v1", "why", "brain", "").unwrap();
        let b = create_request(&db, "inst", "llm.chat.v1", "different reason", "brain", "").unwrap();
        assert_eq!(a, b, "identical pending request dedupes");
        // Different label = a distinct ask.
        let c = create_request(&db, "inst", "llm.chat.v1", "why", "brain2", "").unwrap();
        assert_ne!(a, c);
        // After resolution the same shape files fresh.
        resolve_request(&db, &a, false, None, "alice").unwrap();
        let d = create_request(&db, "inst", "llm.chat.v1", "again", "brain", "").unwrap();
        assert_ne!(a, d);
    }

    #[test]
    fn platform_synth_interfaces_are_not_requestable() {
        let (db, _b) = fresh();
        for iface in ["spawn.v1", "shelf.v1", "factory.v1", "powerbox_request.v1"] {
            assert!(create_request(&db, "inst", iface, "", "x", "").is_err(), "{iface}");
        }
    }

    #[test]
    fn owner_scoping_and_decision_rights() {
        let (db, _b) = fresh();
        let id = create_request(&db, "inst", "llm.chat.v1", "why", "brain", "").unwrap();
        let mine = list_pending(&db, Some("alice")).unwrap();
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].id, id);
        assert!(list_pending(&db, Some("bob")).unwrap().is_empty(), "bob owns nothing");
        assert_eq!(list_pending(&db, None).unwrap().len(), 1, "admin view");

        let row = get_request(&db, &id).unwrap().unwrap();
        assert!(may_decide(&db, "alice", &row));
        assert!(!may_decide(&db, "bob", &row));
    }

    #[test]
    fn resolution_is_single_shot() {
        let (db, _b) = fresh();
        let id = create_request(&db, "inst", "llm.chat.v1", "", "t", "").unwrap();
        resolve_request(&db, &id, true, Some("src"), "alice").unwrap();
        let row = get_request(&db, &id).unwrap().unwrap();
        assert_eq!(row.status, "approved");
        assert_eq!(row.source_instance_id.as_deref(), Some("src"));
        assert!(resolve_request(&db, &id, false, None, "alice").is_err(), "already resolved");
        assert!(list_pending(&db, Some("alice")).unwrap().is_empty());
    }
}
