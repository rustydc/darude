// URL-based share links (Sandstorm-style sharing-by-URL). Direct port
// of packages/platformd/src/share-links.ts.
//
// The URL itself is the capability. The share_tokens row points at a
// capabilities row (the "parent token cap") that carries the actual
// authority. Redeeming creates a child cap whose subject is the
// redeemer; severing the parent transitively cuts every redemption.

use anyhow::{anyhow, Result};
use base64::Engine;
use darude_broker::{Broker, GrantParams};
use rand::RngCore;
use rusqlite::{params, OptionalExtension};

use crate::auth::wall_clock_millis;

pub mod policy;

#[derive(Debug, Clone)]
pub struct ShareTokenRow {
    pub token: String,
    pub capability_id: String,
    pub created_by: String,
    pub expires_at: Option<i64>,
    pub max_uses: Option<i64>,
    pub uses: i64,
    pub created_at: i64,
    pub revoked_at: Option<i64>,
    pub allow_anonymous: bool,
    pub allow_signup: bool,
}

impl ShareTokenRow {
    fn from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            token: r.get("token")?,
            capability_id: r.get("capability_id")?,
            created_by: r.get("created_by")?,
            expires_at: r.get("expires_at")?,
            max_uses: r.get("max_uses")?,
            uses: r.get("uses")?,
            created_at: r.get("created_at")?,
            revoked_at: r.get("revoked_at")?,
            allow_anonymous: r.get::<_, i64>("allow_anonymous")? != 0,
            allow_signup: r.get::<_, i64>("allow_signup")? != 0,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenStatus {
    Ok,
    Revoked,
    Expired,
    Exhausted,
    Restricted,
    Unknown,
}

impl TokenStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            TokenStatus::Ok => "ok",
            TokenStatus::Revoked => "revoked",
            TokenStatus::Expired => "expired",
            TokenStatus::Exhausted => "exhausted",
            TokenStatus::Unknown => "unknown",
            TokenStatus::Restricted => "restricted",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CreateShareLinkOpts {
    pub creator_user_id: String,
    pub instance_id: String,
    pub permissions: Vec<String>,
    pub display_tag: Option<String>,
    pub expires_in_ms: Option<i64>,
    pub max_uses: Option<i64>,
    pub allow_anonymous: bool,
    pub allow_signup: bool,
    /// The creator's own cap on the instance (owner cap or share cap).
    /// The token cap chains under it, so revoking the creator's access
    /// severs the link and every redemption transitively.
    pub parent_cap_id: Option<String>,
}

pub fn create_share_link(broker: &Broker, opts: &CreateShareLinkOpts) -> Result<(String, String)> {
    let _guard = CLAIM.lock().unwrap_or_else(|e| e.into_inner());
    if opts.allow_anonymous || opts.allow_signup {
        let (guests, signup) = policy::audience(broker, &opts.instance_id, &opts.creator_user_id)?;
        if (opts.allow_anonymous && !guests) || (opts.allow_signup && !signup) {
            return Err(policy::Restricted.into());
        }
    }
    let now = wall_clock_millis();
    let expires_at = opts
        .expires_in_ms
        .map(|m| now.checked_add(m).ok_or_else(|| anyhow!("invalid link lifetime")))
        .transpose()?;
    let mut buf = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut buf);
    let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf);
    let capability_id = broker.grant_capability(&GrantParams {
        subject_id: opts.creator_user_id.clone(),
        object_id: opts.instance_id.clone(),
        rights: opts.permissions.clone(),
        parent_id: opts.parent_cap_id.clone(),
        logical: None,
        display_tag: opts.display_tag.clone(),
        offerer_username: None,
        offer_label: None,
        offer_interface: None,
    })?;
    broker.db().with(|c| -> Result<()> {
        c.execute(
            "INSERT INTO share_tokens (
                token, capability_id, created_by, expires_at, max_uses, uses,
                created_at, revoked_at, allow_anonymous, allow_signup
            ) VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, NULL, ?7, ?8)",
            params![
                token,
                capability_id,
                opts.creator_user_id,
                expires_at,
                opts.max_uses,
                now,
                if opts.allow_anonymous { 1 } else { 0 },
                if opts.allow_signup { 1 } else { 0 },
            ],
        )?;
        Ok(())
    })?;
    Ok((token, capability_id))
}

pub fn find_share_token(broker: &Broker, token: &str) -> Result<Option<ShareTokenRow>> {
    broker.db().with(|c| -> Result<Option<ShareTokenRow>> {
        let res = c
            .query_row(
                "SELECT * FROM share_tokens WHERE token = ?1",
                params![token],
                ShareTokenRow::from_row,
            )
            .ok();
        Ok(res)
    })
}

pub fn status_for_token(row: Option<&ShareTokenRow>) -> TokenStatus {
    let Some(row) = row else { return TokenStatus::Unknown };
    let now = wall_clock_millis();
    if row.revoked_at.is_some() {
        return TokenStatus::Revoked;
    }
    if row.expires_at.is_some_and(|e| e < now) {
        return TokenStatus::Expired;
    }
    if row.max_uses.is_some_and(|m| row.uses >= m) {
        return TokenStatus::Exhausted;
    }
    TokenStatus::Ok
}

pub enum RedeemOutcome {
    Ok { instance_id: String, capability_id: String },
    Refused(TokenStatus),
}

/// Resolve for this visitor without creating a user, grant or session.
/// A use counts a new grant. An existing recipient can reopen a full link.
pub fn inspect_share_link(
    broker: &Broker,
    token: &str,
    user_id: Option<&str>,
) -> Result<Option<ShareLinkSummary>> {
    let Some(mut row) = find_share_token(broker, token)? else { return Ok(None) };
    let cap = broker
        .get_capability(&row.capability_id)?
        .ok_or_else(|| anyhow!("share-link grant missing"))?;
    let mut status = link_status(broker, &row);
    if status != TokenStatus::Revoked && (row.allow_anonymous || row.allow_signup) {
        let (guests, signup) = policy::audience(broker, &cap.object_id, &row.created_by)?;
        row.allow_anonymous &= guests;
        row.allow_signup &= signup;
    }
    if status == TokenStatus::Exhausted {
        if let Some(id) = user_id {
            if existing_grant(broker, &row, id)?.is_some() {
                status = TokenStatus::Ok;
            }
        }
    }
    Ok(Some(ShareLinkSummary {
        row,
        status,
        instance_id: cap.object_id,
        display_tag: cap.display_tag,
        rights_json: cap.rights_json,
    }))
}

fn link_status(broker: &Broker, row: &ShareTokenRow) -> TokenStatus {
    if broker.is_severed(&row.capability_id) {
        TokenStatus::Revoked
    } else {
        status_for_token(Some(row))
    }
}

fn existing_grant(broker: &Broker, row: &ShareTokenRow, user_id: &str) -> Result<Option<String>> {
    if row.created_by == user_id {
        return Ok(Some(row.capability_id.clone()));
    }
    let child = broker.db().with(|c| {
        c.query_row(
            "SELECT id FROM capabilities WHERE subject_id = ?1 AND parent_id = ?2
             AND revoked_at IS NULL ORDER BY created_at DESC LIMIT 1",
            params![user_id, row.capability_id],
            |r| r.get::<_, String>(0),
        )
        .optional()
    })?;
    Ok(child.filter(|id| !broker.is_severed(id)))
}

// A single platformd owns the SQLite database and its broker. Serialize the
// check, grant and increment together, including the last available use.
// No network I/O or password hashing inside this critical section.
static CLAIM: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn redeem_share_token(broker: &Broker, token: &str, user_id: &str) -> Result<RedeemOutcome> {
    claim_share_token(broker, token, Claimant::Existing(user_id), || Ok(user_id.to_owned()))
}

pub enum Claimant<'a> {
    Existing(&'a str),
    NewGuest,
    Signup,
}

/// For a new visitor, defer creation until the final check under the lock.
/// The callback is never called for an unavailable link or a repeat visit.
pub fn claim_share_token(
    broker: &Broker,
    token: &str,
    claimant: Claimant<'_>,
    subject: impl FnOnce() -> Result<String>,
) -> Result<RedeemOutcome> {
    let _guard = CLAIM.lock().unwrap_or_else(|e| e.into_inner());
    let existing_user = match claimant {
        Claimant::Existing(id) => Some(id),
        _ => None,
    };
    let Some(link) = inspect_share_link(broker, token, existing_user)? else {
        return Ok(RedeemOutcome::Refused(TokenStatus::Unknown));
    };
    if link.status != TokenStatus::Ok {
        return Ok(RedeemOutcome::Refused(link.status));
    }
    // Recheck after signup password hashing and before creating any
    // principal. An existing anonymous cookie still requires a guest link.
    let allowed = match claimant {
        Claimant::Signup => link.row.allow_signup,
        Claimant::NewGuest => link.row.allow_anonymous,
        Claimant::Existing(id) => {
            link.row.allow_anonymous || !broker.db().with(|c| crate::owners::is_guest(c, id))?
        }
    };
    if !allowed {
        return Ok(RedeemOutcome::Refused(TokenStatus::Restricted));
    }
    if let Some(user_id) = existing_user {
        if let Some(capability_id) = existing_grant(broker, &link.row, user_id)? {
            return Ok(RedeemOutcome::Ok { instance_id: link.instance_id, capability_id });
        }
    }
    let rights = serde_json::from_str(&link.rights_json)?;
    let capability_id = broker.grant_capability(&GrantParams {
        subject_id: match existing_user {
            Some(id) => id.to_owned(),
            None => subject()?,
        },
        object_id: link.instance_id.clone(),
        rights,
        parent_id: Some(link.row.capability_id),
        logical: None,
        display_tag: None,
        offerer_username: None,
        offer_label: None,
        offer_interface: None,
    })?;
    broker.db().with(|c| {
        c.execute("UPDATE share_tokens SET uses = uses + 1 WHERE token = ?1", params![token])
    })?;
    Ok(RedeemOutcome::Ok { instance_id: link.instance_id, capability_id })
}

pub fn revoke_share_link(broker: &Broker, token: &str, by: &str) -> Result<bool> {
    let _guard = CLAIM.lock().unwrap_or_else(|e| e.into_inner());
    let Some(row) = find_share_token(broker, token)? else {
        return Ok(false);
    };
    let now = wall_clock_millis();
    broker.db().with(|c| -> Result<()> {
        c.execute("UPDATE share_tokens SET revoked_at = ?1 WHERE token = ?2", params![now, token])?;
        Ok(())
    })?;
    broker.sever(&row.capability_id, &format!("share-link revoked by {by}"))?;
    Ok(true)
}

#[derive(Debug, Clone)]
pub struct ShareLinkSummary {
    pub row: ShareTokenRow,
    pub status: TokenStatus,
    pub instance_id: String,
    pub display_tag: Option<String>,
    pub rights_json: String,
}

pub fn list_share_links_by_creator(
    broker: &Broker,
    user_id: &str,
) -> Result<Vec<ShareLinkSummary>> {
    list_links(broker, Some(user_id), None)
}

pub fn list_links_for_grain(
    broker: &Broker,
    grain: &str,
    creator: Option<&str>,
) -> Result<Vec<ShareLinkSummary>> {
    list_links(broker, creator, Some(grain))
}

fn list_links(
    broker: &Broker,
    creator: Option<&str>,
    grain: Option<&str>,
) -> Result<Vec<ShareLinkSummary>> {
    let rows =
        broker.db().with(|c| -> Result<Vec<(ShareTokenRow, String, Option<String>, String)>> {
            let mut stmt = c.prepare(
                "SELECT t.*, c.object_id, c.display_tag, c.rights_json
             FROM share_tokens t JOIN capabilities c ON c.id = t.capability_id
             WHERE (?1 IS NULL OR t.created_by = ?1) AND (?2 IS NULL OR c.object_id = ?2)
             ORDER BY t.created_at DESC",
            )?;
            let rows = stmt.query_map(params![creator, grain], |r| {
                Ok((
                    ShareTokenRow::from_row(r)?,
                    r.get::<_, String>("object_id")?,
                    r.get::<_, Option<String>>("display_tag")?,
                    r.get::<_, String>("rights_json")?,
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })?;
    Ok(rows
        .into_iter()
        .map(|(row, instance_id, display_tag, rights_json)| {
            let status = link_status(broker, &row);
            ShareLinkSummary { row, status, instance_id, display_tag, rights_json }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use darude_broker::Db;

    fn fresh() -> Broker {
        Broker::new(Db::memory().unwrap()).unwrap()
    }

    fn seed_user_and_instance(b: &Broker) {
        b.db().with(|c| {
            for (id, ty) in [("creator", "user"), ("bob", "user"), ("inst", "app_instance")] {
                c.execute(
                    "INSERT INTO objects (id, type, name, created_at) VALUES (?1, ?2, ?3, 0)",
                    rusqlite::params![id, ty, id],
                )
                .unwrap();
            }
            c.execute(
                "INSERT INTO users (id, handle, display_name, is_admin, created_at)
                 VALUES ('creator','c','C',0,0), ('bob','b','B',0,0)",
                [],
            )
            .unwrap();
        });
    }

    #[test]
    fn create_and_redeem_roundtrip() {
        let b = fresh();
        seed_user_and_instance(&b);
        let (token, parent_id) = create_share_link(
            &b,
            &CreateShareLinkOpts {
                creator_user_id: "creator".into(),
                instance_id: "inst".into(),
                permissions: vec!["edit".into()],
                display_tag: Some("review".into()),
                allow_anonymous: false,
                allow_signup: false,
                ..Default::default()
            },
        )
        .unwrap();

        // Bob redeems.
        let result = redeem_share_token(&b, &token, "bob").unwrap();
        match result {
            RedeemOutcome::Ok { instance_id, capability_id } => {
                assert_eq!(instance_id, "inst");
                let child = b.get_capability(&capability_id).unwrap().unwrap();
                assert_eq!(child.subject_id, "bob");
                assert_eq!(child.parent_id, Some(parent_id.clone()));
            }
            _ => panic!("expected ok"),
        };

        // Idempotent.
        let r2 = redeem_share_token(&b, &token, "bob").unwrap();
        match r2 {
            RedeemOutcome::Ok { capability_id, .. } => {
                let prior = redeem_share_token(&b, &token, "bob").unwrap();
                match prior {
                    RedeemOutcome::Ok { capability_id: prior_id, .. } => {
                        assert_eq!(capability_id, prior_id);
                    }
                    _ => panic!(),
                }
            }
            _ => panic!(),
        }
    }

    #[test]
    fn revoke_severs_token_and_all_redemptions() {
        let b = fresh();
        seed_user_and_instance(&b);
        let (token, parent_id) = create_share_link(
            &b,
            &CreateShareLinkOpts {
                creator_user_id: "creator".into(),
                instance_id: "inst".into(),
                permissions: vec!["edit".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let bob_cap = match redeem_share_token(&b, &token, "bob").unwrap() {
            RedeemOutcome::Ok { capability_id, .. } => capability_id,
            _ => panic!(),
        };
        assert!(revoke_share_link(&b, &token, "creator").unwrap());
        // The parent cap and bob's child are both transitively severed.
        assert!(b.is_severed(&parent_id));
        assert!(b.is_severed(&bob_cap));
        // Re-redeeming after revoke is refused.
        let r = redeem_share_token(&b, &token, "bob").unwrap();
        assert!(matches!(r, RedeemOutcome::Refused(TokenStatus::Revoked)));
    }

    #[test]
    fn last_use_is_reserved_once_and_can_be_reopened() {
        let b = fresh();
        seed_user_and_instance(&b);
        b.db()
            .with(|c| {
                c.execute(
            "INSERT INTO objects (id, type, name, created_at) VALUES ('sam','user','Sam',0)", [],
        )
            })
            .unwrap();
        let (token, _) = create_share_link(
            &b,
            &CreateShareLinkOpts {
                creator_user_id: "creator".into(),
                instance_id: "inst".into(),
                max_uses: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        let barrier = std::sync::Barrier::new(2);
        let accept = |id: &str| {
            barrier.wait();
            redeem_share_token(&b, &token, id).unwrap()
        };
        let (bob, sam) = std::thread::scope(|scope| {
            let other = scope.spawn(|| accept("bob"));
            let sam = accept("sam");
            (other.join().unwrap(), sam)
        });
        use RedeemOutcome::{Ok as Granted, Refused};
        let winner = match (bob, sam) {
            (Granted { .. }, Refused(TokenStatus::Exhausted)) => "bob",
            (Refused(TokenStatus::Exhausted), Granted { .. }) => "sam",
            _ => panic!("exactly one visitor should have joined"),
        };
        assert!(matches!(redeem_share_token(&b, &token, winner).unwrap(), Granted { .. }));
        let links = list_share_links_by_creator(&b, "creator").unwrap();
        assert_eq!(links[0].status, TokenStatus::Exhausted);
        assert_eq!(links[0].row.uses, 1);
        assert!(revoke_share_link(&b, &token, "creator").unwrap());
        assert!(matches!(
            redeem_share_token(&b, &token, winner).unwrap(),
            Refused(TokenStatus::Revoked)
        ));
    }

    #[test]
    fn final_claim_checks_audience_before_creating_any_user() {
        let b = fresh();
        seed_user_and_instance(&b);
        let (token, _) = create_share_link(
            &b,
            &CreateShareLinkOpts {
                creator_user_id: "creator".into(),
                instance_id: "inst".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let guest = crate::users::create_anonymous_user(&b.db()).unwrap();
        for claimant in [Claimant::NewGuest, Claimant::Signup, Claimant::Existing(&guest.id)] {
            let outcome =
                claim_share_token(&b, &token, claimant, || panic!("created a visitor")).unwrap();
            assert!(matches!(outcome, RedeemOutcome::Refused(TokenStatus::Restricted)));
        }
        assert_eq!(find_share_token(&b, &token).unwrap().unwrap().uses, 0);
    }

    #[test]
    fn withdrawn_access_invalidates_links_before_visitor_creation() {
        let b = fresh();
        seed_user_and_instance(&b);
        let opts = CreateShareLinkOpts {
            creator_user_id: "creator".into(),
            instance_id: "inst".into(),
            ..Default::default()
        };
        let (_, parent) = create_share_link(&b, &opts).unwrap();
        let (token, _) = create_share_link(
            &b,
            &CreateShareLinkOpts { parent_cap_id: Some(parent.clone()), ..opts },
        )
        .unwrap();
        b.sever(&parent, "access withdrawn").unwrap();
        let result =
            claim_share_token(&b, &token, Claimant::NewGuest, || panic!("must not create a user"))
                .unwrap();
        assert!(matches!(result, RedeemOutcome::Refused(TokenStatus::Revoked)));
        let links = list_share_links_by_creator(&b, "creator").unwrap();
        assert!(links.iter().all(|l| l.status == TokenStatus::Revoked));
    }

    #[test]
    fn expired_and_exhausted_status() {
        let b = fresh();
        seed_user_and_instance(&b);
        let (token, _) = create_share_link(
            &b,
            &CreateShareLinkOpts {
                creator_user_id: "creator".into(),
                instance_id: "inst".into(),
                permissions: vec!["edit".into()],
                expires_in_ms: Some(-1), // already expired
                ..Default::default()
            },
        )
        .unwrap();
        let row = find_share_token(&b, &token).unwrap().unwrap();
        assert_eq!(status_for_token(Some(&row)), TokenStatus::Expired);

        let (token2, _) = create_share_link(
            &b,
            &CreateShareLinkOpts {
                creator_user_id: "creator".into(),
                instance_id: "inst".into(),
                permissions: vec![],
                max_uses: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        redeem_share_token(&b, &token2, "bob").unwrap();
        let row = find_share_token(&b, &token2).unwrap().unwrap();
        assert_eq!(status_for_token(Some(&row)), TokenStatus::Exhausted);
    }
}
