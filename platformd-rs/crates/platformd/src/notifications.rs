//! Per-user consent for grain messages. Platform access requests and device
//! test pushes are separate. The browser endpoints stay in the push service.
use anyhow::Result;
use darude_broker::Broker;
use darude_runtime::now_millis;
use rusqlite::{params, OptionalExtension};
use serde::Serialize;

use crate::{owners, users::UserRow};

#[derive(Serialize)]
pub struct Preference {
    pub id: String,
    pub name: String,
    pub enabled: bool,
}

// UserNotify is a platform-issued self-cap. Its slot name is app-defined.
pub(crate) fn senders(broker: &Broker, instance: Option<&str>) -> Result<Vec<(String, String)>> {
    let db = broker.db();
    let rows = db.with(|c| {
        let mut stmt = c.prepare(
            "SELECT a.id, a.name, c.id FROM app_instances a
             JOIN capabilities c ON c.subject_id = a.id AND c.object_id = a.id
             WHERE a.deleted_at IS NULL AND c.revoked_at IS NULL
               AND c.display_tag = 'platform:notify' AND c.logical IS NOT NULL
               AND (?1 IS NULL OR a.id = ?1)
             ORDER BY a.name COLLATE NOCASE, a.id",
        )?;
        let result = stmt.query_map([instance], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
        })?;
        result.collect::<rusqlite::Result<Vec<_>>>()
    })?;
    let mut active = Vec::new();
    for (id, name, cap) in rows {
        if !broker.is_severed(&cap) && active.last().is_none_or(|(last, _)| last != &id) {
            active.push((id, name));
        }
    }
    Ok(active)
}

pub(crate) fn access(broker: &Broker, user: &str, instance: &str) -> Result<Option<String>> {
    Ok(owners::check_app_access_full(broker, &broker.db(), user, instance)?.and_then(|a| a.cap_id))
}

// Never call find_session here. A background notification must not extend
// a guest's sliding login window.
fn opted_in(broker: &Broker, user: &str, instance: &str) -> Result<bool> {
    let grant = broker.db().with(|c| {
        c.query_row(
            "SELECT n.grant_id FROM grain_notifications n
             JOIN users u ON u.id = n.user_id
             JOIN app_instances a ON a.id = n.instance_id AND a.deleted_at IS NULL
             LEFT JOIN sessions s ON s.id = n.guest_session_id AND s.user_id = n.user_id
             WHERE n.user_id = ?1 AND n.instance_id = ?2
               AND (u.is_anonymous = 0 OR s.expires_at > ?3)",
            params![user, instance, now_millis()],
            |row| row.get::<_, String>(0),
        )
        .optional()
    })?;
    Ok(grant.is_some_and(|id| !broker.is_severed(&id)))
}

pub fn preferences(broker: &Broker, user: &str) -> Result<Vec<Preference>> {
    let mut result = Vec::new();
    for (id, name) in senders(broker, None)? {
        if access(broker, user, &id)?.is_some() {
            let enabled = opted_in(broker, user, &id)?;
            result.push(Preference { id, name, enabled });
        }
    }
    Ok(result)
}

/// Returns false for an inaccessible or non-notifying grain. Unsubscribing
/// is always allowed, even if access was withdrawn since opening the panel.
pub fn set_enabled(
    broker: &Broker,
    user: &UserRow,
    session: &str,
    instance: &str,
    enabled: bool,
) -> Result<bool> {
    let db = broker.db();
    if !enabled {
        db.with(|c| {
            c.execute(
                "DELETE FROM grain_notifications WHERE instance_id = ?1 AND user_id = ?2",
                params![instance, user.id],
            )
        })?;
        return Ok(true);
    }
    let Some(grant) = access(broker, &user.id, instance)? else { return Ok(false) };
    if senders(broker, Some(instance))?.is_empty() {
        return Ok(false);
    }
    let guest_session = user.is_anonymous.then_some(session);
    let changed = db.with(|c| {
        c.execute(
            "INSERT INTO grain_notifications (instance_id, user_id, grant_id, guest_session_id)
             SELECT ?1, ?2, ?3, ?4 WHERE ?4 IS NULL OR EXISTS (
                 SELECT 1 FROM sessions WHERE id = ?4 AND user_id = ?2 AND expires_at > ?5)
             ON CONFLICT(instance_id, user_id) DO UPDATE SET
                 grant_id = excluded.grant_id, guest_session_id = excluded.guest_session_id",
            params![instance, user.id, grant, guest_session, now_millis()],
        )
    })?;
    Ok(changed > 0)
}

/// Empty means owner for existing callers. Only an explicit "*" broadcasts.
/// The grain never receives the subscriber list or device addresses.
pub(crate) fn candidates(broker: &Broker, instance: &str, recipient: &str) -> Result<Vec<String>> {
    let db = broker.db();
    match recipient {
        "" => Ok(owners::get_owner(&db, instance)?.into_iter().collect()),
        "*" => Ok(db.with(|c| {
            let mut stmt =
                c.prepare("SELECT user_id FROM grain_notifications WHERE instance_id = ?1")?;
            let rows = stmt.query_map([instance], |row| row.get(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })?),
        id => Ok(vec![id.to_owned()]),
    }
}

/// Recheck live access immediately before delivery, including indirect
/// grants (shelves, spawned grains), ancestor revocation and suspension.
pub(crate) fn eligible(broker: &Broker, user: &str, instance: &str) -> Result<bool> {
    Ok(opted_in(broker, user, instance)? && access(broker, user, instance)?.is_some())
}
