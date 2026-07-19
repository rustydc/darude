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
use rusqlite::params;

use crate::auth::wall_clock_millis;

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

pub fn create_share_link(
    broker: &Broker,
    opts: &CreateShareLinkOpts,
) -> Result<(String, String)> {
    let now = wall_clock_millis();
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
                opts.expires_in_ms.map(|m| now + m),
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
    if row.expires_at.map_or(false, |e| e < now) {
        return TokenStatus::Expired;
    }
    if row.max_uses.map_or(false, |m| row.uses >= m) {
        return TokenStatus::Exhausted;
    }
    TokenStatus::Ok
}

pub enum RedeemOutcome {
    Ok {
        instance_id: String,
        capability_id: String,
    },
    Refused(TokenStatus),
}

pub fn redeem_share_token(broker: &Broker, token: &str, user_id: &str) -> Result<RedeemOutcome> {
    let token_row = find_share_token(broker, token)?;
    let status = status_for_token(token_row.as_ref());
    let Some(token_row) = token_row else {
        return Ok(RedeemOutcome::Refused(status));
    };
    if status != TokenStatus::Ok {
        return Ok(RedeemOutcome::Refused(status));
    }
    let parent_cap = broker
        .get_capability(&token_row.capability_id)?
        .ok_or_else(|| anyhow!("share-token's parent cap missing"))?;
    if parent_cap.revoked_at.is_some() {
        return Ok(RedeemOutcome::Refused(TokenStatus::Revoked));
    }
    // Self-redemption: creator clicking own link. Already has access.
    if user_id == parent_cap.subject_id {
        return Ok(RedeemOutcome::Ok {
            instance_id: parent_cap.object_id,
            capability_id: parent_cap.id,
        });
    }
    // Idempotent: reuse an alive child cap if the user already redeemed.
    let existing: Option<String> = broker.db().with(|c| -> Result<Option<String>> {
        let res = c
            .query_row(
                "SELECT id FROM capabilities
                 WHERE subject_id = ?1 AND object_id = ?2 AND parent_id = ?3
                   AND revoked_at IS NULL
                 ORDER BY created_at DESC LIMIT 1",
                params![user_id, parent_cap.object_id, parent_cap.id],
                |r| r.get::<_, String>(0),
            )
            .ok();
        Ok(res)
    })?;
    let capability_id = if let Some(id) = existing {
        id
    } else {
        let rights: Vec<String> = serde_json::from_str(&parent_cap.rights_json).unwrap_or_default();
        let id = broker.grant_capability(&GrantParams {
            subject_id: user_id.into(),
            object_id: parent_cap.object_id.clone(),
            rights,
            parent_id: Some(parent_cap.id.clone()),
            logical: None,
            display_tag: None,
            offerer_username: None,
            offer_label: None,
            offer_interface: None,
        })?;
        broker.db().with(|c| -> Result<()> {
            c.execute(
                "UPDATE share_tokens SET uses = uses + 1 WHERE token = ?1",
                params![token],
            )?;
            Ok(())
        })?;
        id
    };
    Ok(RedeemOutcome::Ok {
        instance_id: parent_cap.object_id,
        capability_id,
    })
}

pub fn revoke_share_link(broker: &Broker, token: &str, by: &str) -> Result<bool> {
    let Some(row) = find_share_token(broker, token)? else {
        return Ok(false);
    };
    let now = wall_clock_millis();
    broker.db().with(|c| -> Result<()> {
        c.execute(
            "UPDATE share_tokens SET revoked_at = ?1 WHERE token = ?2",
            params![now, token],
        )?;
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

pub fn list_share_links_by_creator(broker: &Broker, user_id: &str) -> Result<Vec<ShareLinkSummary>> {
    let rows = broker.db().with(|c| -> Result<Vec<(ShareTokenRow, String, Option<String>, String)>> {
        let mut stmt = c.prepare(
            "SELECT t.*, c.object_id, c.display_tag, c.rights_json
             FROM share_tokens t JOIN capabilities c ON c.id = t.capability_id
             WHERE t.created_by = ?1 ORDER BY t.created_at DESC",
        )?;
        let rows = stmt.query_map(params![user_id], |r| {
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
            let status = status_for_token(Some(&row));
            ShareLinkSummary {
                row,
                status,
                instance_id,
                display_tag,
                rights_json,
            }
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
