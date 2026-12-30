//! A pending share records the exact authority the sender chose. Recheck it
//! at acceptance, including shelf access, before minting an ordinary share.
use crate::{owners, users::UserRow};
use anyhow::Result;
use darude_broker::{Broker, Db, GrantParams};
use rusqlite::{params, Connection};
use uuid::Uuid;

pub struct NewShare<'a> {
    pub handle: &'a str,
    pub invite_id: Option<&'a str>,
    pub instance_id: &'a str,
    pub parent_id: Option<&'a str>,
    pub offerer: &'a str,
    pub permissions: &'a [String],
    pub tag: Option<&'a str>,
}

/// The HTTP share handler checks delegation exactly as for registered users.
/// Bind to a live reservation, never to the handle alone. Editing a pending
/// share replaces its id so a stale cancellation can't remove the new one.
pub fn queue(db: &Db, sender: &UserRow, share: NewShare<'_>) -> Result<Option<String>> {
    if sender.is_anonymous {
        return Ok(None);
    }
    let id = Uuid::new_v4().to_string();
    let rights = serde_json::to_string(share.permissions)?;
    let inserted = db.with(|c| c.execute(
        "INSERT INTO pending_grain_shares
            (id, invite_id, instance_id, shared_by, parent_id, offerer_username, rights_json, display_tag)
         SELECT ?1, i.id, g.id, ?2, ?3, ?4, ?5, ?6
         FROM account_invites i JOIN app_instances g ON g.id = ?7
         WHERE i.handle = ?8 AND (?9 IS NULL OR i.id = ?9) AND g.deleted_at IS NULL
         ON CONFLICT(invite_id, instance_id, shared_by, offerer_username) DO UPDATE SET
            id = excluded.id, parent_id = excluded.parent_id,
            rights_json = excluded.rights_json, display_tag = excluded.display_tag",
        params![id, sender.id, share.parent_id, share.offerer, rights, share.tag,
                share.instance_id, share.handle.trim().to_lowercase(), share.invite_id],
    ))?;
    Ok((inserted == 1).then_some(id))
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingShare {
    pub id: String,
    pub handle: String,
    pub permissions: Vec<String>,
    pub tag: Option<String>,
    pub offerer: String,
    #[serde(skip)]
    instance_id: String,
    #[serde(skip)]
    parent_id: Option<String>,
}

impl PendingShare {
    pub(super) fn grant(self, subject_id: &str) -> GrantParams {
        GrantParams {
            subject_id: subject_id.to_owned(),
            object_id: self.instance_id,
            rights: self.permissions,
            parent_id: self.parent_id,
            logical: None,
            display_tag: self.tag,
            offerer_username: Some(self.offerer),
            offer_label: None,
            offer_interface: None,
        }
    }
}

pub fn list(broker: &Broker, instance: &str, sender: Option<&str>) -> Result<Vec<PendingShare>> {
    broker.db().with(|c| live_shares(broker, c, Scope::Grain { instance, sender }))
}

pub fn cancel(db: &Db, instance: &str, sender: Option<&str>, id: &str) -> Result<bool> {
    db.with(|c| {
        Ok(c.execute(
            "DELETE FROM pending_grain_shares
             WHERE id = ?1 AND instance_id = ?2 AND (?3 IS NULL OR shared_by = ?3)",
            params![id, instance, sender],
        )? == 1)
    })
}

pub(super) enum Scope<'a> {
    Invite(&'a str),
    Grain { instance: &'a str, sender: Option<&'a str> },
}

pub(super) fn live_shares(
    broker: &Broker,
    c: &Connection,
    scope: Scope<'_>,
) -> Result<Vec<PendingShare>> {
    let (column, id, sender) = match scope {
        Scope::Invite(id) => ("invite_id", id, None),
        Scope::Grain { instance, sender } => ("instance_id", instance, sender),
    };
    let mut stmt = c.prepare(&format!(
        "SELECT s.id, i.handle, s.rights_json, s.display_tag, s.offerer_username,
                s.instance_id, s.parent_id, u.is_admin, root.id, u.id, actor.id
         FROM pending_grain_shares s
         JOIN account_invites i ON i.id = s.invite_id
         JOIN app_instances g ON g.id = s.instance_id AND g.deleted_at IS NULL
         JOIN users u ON u.id = s.shared_by
         JOIN capabilities root ON root.subject_id = u.id AND root.logical = 'user-root'
                                   AND root.revoked_at IS NULL
         JOIN users actor ON actor.handle = s.offerer_username
         WHERE s.{column} = ?1 AND (?2 IS NULL OR s.shared_by = ?2)
         ORDER BY i.handle, s.offerer_username",
    ))?;
    let mut rows = stmt.query(params![id, sender])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        if broker.is_severed(&row.get::<_, String>(8)?) {
            continue;
        }
        let share = PendingShare {
            id: row.get(0)?,
            handle: row.get(1)?,
            permissions: serde_json::from_str(&row.get::<_, String>(2)?)?,
            tag: row.get(3)?,
            offerer: row.get(4)?,
            instance_id: row.get(5)?,
            parent_id: row.get(6)?,
        };
        let admin: bool = row.get(7)?;
        let actor: String = row.get(10)?;
        let via_agent = actor != row.get::<_, String>(9)?;
        if let Some(parent) = share.parent_id.as_deref() {
            let Some(access) =
                owners::check_app_access_on(broker, c, &actor, &share.instance_id, Some(parent))?
            else {
                continue;
            };
            if (!admin || via_agent) && !access.can_delegate(&share.permissions, via_agent) {
                continue;
            }
        } else if !admin || via_agent {
            // Only administrators may issue an unparented grant.
            continue;
        }
        out.push(share);
    }
    Ok(out)
}
