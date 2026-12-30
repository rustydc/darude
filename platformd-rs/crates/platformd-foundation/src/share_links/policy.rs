//! Per-grain ceilings for the two ways a link can admit a new visitor.
//! Tightening a ceiling removes the corresponding bit from existing links.
//! Relaxing it later never silently republishes a previously restricted URL.
use super::CLAIM;
use crate::{auth::wall_clock_millis, owners, users::UserRow};
use anyhow::Result;
use darude_broker::Broker;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Disabled,
    Owner,
    Allowed,
}

impl Mode {
    fn permits(self, manager: bool) -> bool {
        self == Self::Allowed || (self == Self::Owner && manager)
    }

    fn key(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Owner => "owner",
            Self::Allowed => "allowed",
        }
    }

    fn read(key: &str) -> Result<Self> {
        match key {
            "disabled" => Ok(Self::Disabled),
            "owner" => Ok(Self::Owner),
            "allowed" => Ok(Self::Allowed),
            _ => anyhow::bail!("invalid link policy"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rules {
    pub guests: Mode,
    pub signup: Mode,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub rules: Rules,
    pub can_manage: bool,
    pub can_invite_guests: bool,
    pub can_offer_signup: bool,
    pub guest_grant_ids: Vec<String>,
}

fn manager(broker: &Broker, c: &Connection, grain: &str, user: &UserRow) -> Result<bool> {
    // Admins manage platform-owned grains. A different grain's owner or a
    // holder of an ordinary grant with an "owner" right is not its owner.
    Ok(!user.is_anonymous
        && owners::subtree_owner_id(broker, c, grain)?.map_or(user.is_admin, |id| id == user.id))
}

fn guests(broker: &Broker, c: &Connection, grain: &str) -> Result<Vec<String>> {
    let mut stmt = c.prepare(
        "SELECT g.id FROM capabilities g JOIN users u ON g.subject_id = u.id
         WHERE g.object_id = ? AND u.is_anonymous = 1 AND g.revoked_at IS NULL
           AND g.logical IS NULL
           AND NOT EXISTS (SELECT 1 FROM share_tokens WHERE capability_id = g.id)
         ORDER BY g.id",
    )?;
    let ids = stmt.query_map([grain], |r| r.get(0))?;
    let mut ids = ids.collect::<rusqlite::Result<Vec<String>>>()?;
    ids.retain(|id| !broker.is_severed(id));
    Ok(ids)
}

fn settings_on(broker: &Broker, c: &Connection, grain: &str, user: &UserRow) -> Result<Settings> {
    let (guest, signup): (String, String) = c.query_row(
        "SELECT guest_links, signup_links FROM app_instances WHERE id = ? AND deleted_at IS NULL",
        [grain],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let rules = Rules { guests: Mode::read(&guest)?, signup: Mode::read(&signup)? };
    let can_manage = manager(broker, c, grain, user)?;
    Ok(Settings {
        rules,
        can_manage,
        can_invite_guests: !user.is_anonymous && rules.guests.permits(can_manage),
        can_offer_signup: !user.is_anonymous && rules.signup.permits(can_manage),
        guest_grant_ids: Vec::new(),
    })
}

pub fn settings(broker: &Broker, grain: &str, user: &UserRow) -> Result<Settings> {
    broker.db().with(|c| {
        let mut view = settings_on(broker, c, grain, user)?;
        if view.can_manage {
            view.guest_grant_ids = guests(broker, c, grain)?;
        }
        Ok(view)
    })
}

pub(super) fn audience(broker: &Broker, grain: &str, creator: &str) -> Result<(bool, bool)> {
    let db = broker.db();
    let Some(user) = crate::users::get_user_by_id(&db, creator)? else {
        return Ok((false, false));
    };
    db.with(|c| {
        let view = settings_on(broker, c, grain, &user)?;
        Ok((view.can_invite_guests, view.can_offer_signup))
    })
}

#[derive(Debug)]
pub struct Restricted;
impl std::fmt::Display for Restricted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This grain’s sharing settings don’t allow that link audience.")
    }
}
impl std::error::Error for Restricted {}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Change {
    pub rules: Rules,
    pub previous: Rules,
    #[serde(default)]
    pub guest_grant_ids: Vec<String>,
}

pub enum Outcome {
    Saved,
    Forbidden,
    Stale,
}

pub fn update(broker: &Broker, grain: &str, user: &UserRow, change: Change) -> Result<Outcome> {
    let _guard = CLAIM.lock().unwrap_or_else(|e| e.into_inner());
    broker.transaction_with_severs("guest access disabled by grain owner", |tx| {
        let current = settings_on(broker, tx, grain, user)?;
        if !current.can_manage {
            return Ok((Outcome::Forbidden, vec![]));
        }
        if current.rules != change.previous {
            return Ok((Outcome::Stale, vec![]));
        }
        let rules = change.rules;
        let revoke = if rules.guests == Mode::Disabled {
            let ids = guests(broker, tx, grain)?;
            // Never silently remove guests who joined after confirmation.
            if ids != change.guest_grant_ids {
                return Ok((Outcome::Stale, vec![]));
            }
            ids
        } else { vec![] };
        tx.execute(
            "UPDATE app_instances SET guest_links = ?1, signup_links = ?2 WHERE id = ?3",
            params![rules.guests.key(), rules.signup.key(), grain],
        )?;
        tx.execute(
            "UPDATE share_tokens SET
              allow_anonymous = allow_anonymous AND (?1 = 'allowed' OR (?1 = 'owner' AND created_by = ?3)),
              allow_signup = allow_signup AND (?2 = 'allowed' OR (?2 = 'owner' AND created_by = ?3))
             WHERE capability_id IN (SELECT id FROM capabilities WHERE object_id = ?4)",
            params![rules.guests.key(), rules.signup.key(), user.id, grain],
        )?;
        Ok((Outcome::Saved, revoke))
    })
}

/// Revoke by opaque capability id. An owner can manage another person's
/// link without acquiring its bearer token or general sever authority.
pub fn revoke(broker: &Broker, grain: &str, user: &UserRow, id: &str) -> Result<bool> {
    let _guard = CLAIM.lock().unwrap_or_else(|e| e.into_inner());
    broker.transaction_with_severs("withdrawn by grain owner", |tx| {
        // Shelves and volumes also have owner capabilities. This endpoint
        // must never sever grants on those resources or on a deleted grain.
        let live_grain: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM app_instances WHERE id = ? AND deleted_at IS NULL)",
            [grain],
            |r| r.get(0),
        )?;
        if !live_grain || !manager(broker, tx, grain, user)? {
            return Ok((false, vec![]));
        }
        let link = tx.execute(
            "UPDATE share_tokens SET revoked_at = ?1 WHERE capability_id = ?2 AND revoked_at IS NULL
             AND EXISTS (SELECT 1 FROM capabilities WHERE id = ?2 AND object_id = ?3)",
            params![wall_clock_millis(), id, grain],
        )?;
        if link == 0 && !guests(broker, tx, grain)?.iter().any(|g| g == id) {
            return Ok((false, vec![]));
        }
        Ok((true, vec![id.to_owned()]))
    })
}
