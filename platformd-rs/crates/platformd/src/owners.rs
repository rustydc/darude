// Per-user chat-grain provisioning — port of users.ts:provisionUserChat.
//
// Each new user gets their own basic-chat grain wired to the
// platform-shared enforcer. Idempotent: a second call for the same
// user returns the existing instance id.

use anyhow::{anyhow, Result};
use darude_broker::{Broker, Db, GrantParams};
use rusqlite::params;
use std::path::Path;

use crate::install::{create_instance, install_app, InstalledPackage};
use crate::manifest::parse as parse_manifest;

pub fn provision_user_chat(
    db: &Db,
    broker: &Broker,
    workspace_root: &Path,
    data_dir: &Path,
    user_id: &str,
    enforcer_instance_id: &str,
) -> Result<String> {
    // Already provisioned?
    let existing: Option<String> = db.with(|c| {
        c.query_row(
            "SELECT i.id FROM app_instances i
             JOIN instance_owners o ON o.instance_id = i.id
             JOIN app_packages p ON p.id = i.package_id
             WHERE o.user_id = ?1 AND p.manifest_json LIKE '%basic-chat%'
             ORDER BY i.created_at DESC LIMIT 1",
            params![user_id],
            |r| r.get::<_, String>(0),
        )
        .ok()
    });
    if let Some(id) = existing {
        return Ok(id);
    }
    // Reuse the existing chat package if one's already installed.
    let pkg: InstalledPackage = match find_existing_chat_package(db, workspace_root)? {
        Some(p) => p,
        None => {
            let app_dir = workspace_root.join("platformd-rs/crates/apps/basic-chat");
            install_app(db, workspace_root, &app_dir)?
        }
    };
    let inst = create_instance(db, &pkg, data_dir, Some(&pkg.manifest.id))?;
    set_owner(db, &inst.instance_id, user_id)?;
    broker.grant_capability(&GrantParams {
        subject_id: inst.instance_id.clone(),
        object_id: enforcer_instance_id.into(),
        interface: "llm.chat.v1".into(),
        rights: vec!["complete".into()],
        parent_id: None,
        logical: Some("llm".into()),
        display_tag: None,
    })?;
    Ok(inst.instance_id)
}

fn find_existing_chat_package(
    db: &Db,
    workspace_root: &Path,
) -> Result<Option<InstalledPackage>> {
    let row: Option<(String, String, String)> = db.with(|c| {
        c.query_row(
            "SELECT id, source_url, manifest_json FROM app_packages
             WHERE manifest_json LIKE '%basic-chat%'
             ORDER BY created_at DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok()
    });
    let Some((id, source_url, _manifest_json)) = row else {
        return Ok(None);
    };
    let app_dir = source_url
        .strip_prefix("file://")
        .map(std::path::PathBuf::from)
        .ok_or_else(|| anyhow!("bad source_url {source_url}"))?;
    let manifest_yaml = std::fs::read_to_string(app_dir.join("darude.app.yaml"))?;
    let manifest = parse_manifest(&manifest_yaml)?;
    let rel = pathdiff::diff_paths(&app_dir, workspace_root)
        .ok_or_else(|| anyhow!("app dir {} not under workspace", app_dir.display()))?;
    Ok(Some(InstalledPackage {
        package_id: id,
        manifest,
        app_dir,
        app_dir_rel: rel.to_string_lossy().into_owned(),
    }))
}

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
        let mut stmt = c.prepare(
            "SELECT instance_id FROM instance_owners WHERE user_id = ?1
             UNION
             SELECT object_id FROM capabilities
              WHERE subject_id = ?1 AND interface = 'http.route.v1'
                AND revoked_at IS NULL",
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
/// has an unrevoked http.route.v1 cap on it.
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
    // Any unrevoked http.route.v1 cap for this user/instance pair.
    let cap: Option<(String, String, Option<String>, Option<String>)> = db.with(|c| {
        c.query_row(
            "SELECT id, rights_json, parent_id, display_tag FROM capabilities
             WHERE subject_id = ?1 AND object_id = ?2
               AND interface = 'http.route.v1' AND revoked_at IS NULL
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
