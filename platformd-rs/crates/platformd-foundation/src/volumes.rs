// Platform volumes — named, shareable trees of files (migration 0046;
// the design discussion lives in docs/fs-caps.md).
//
// A volume is a platform object, not a grain: a row here, an objects
// row (type 'volume'), an owner capability parented to the owner's
// root cap, and a plain directory under data/volumes/<id> — backup =
// tar the dir, delete = rm the dir. The platform serves fs.v1 over it
// with no grain process (the ShelfImpl pattern).
//
// Unlike a shelf, a volume conducts access to nothing but itself, so
// there is no access leg and no item table: ordinary capability rows
// plus is_severed are the whole authority story. Two share shapes:
//
//   - to a USER: an ordinary grant on the volume object, chained under
//     the granter's own cap, rights capped to the granter's;
//   - to a GRAIN (the agent leg + the mount plane): the grant's
//     subject is the instance and offer_interface = 'fs.v1', so it
//     lands in the grain's Self.held() stash (an agent's stash sync
//     lowers it into the tool list under the volume's name), and —
//     when its `logical` names a manifest requires slot that declares
//     `mount:` — the supervisor bind-mounts the volume directory into
//     the grain's sandbox at launch, read-only unless the grant
//     carries 'write'.
//
// Rights vocabulary on a volume: 'read' (the fs.v1 observe surface;
// a ro bind mount) and 'write' (mutations; a rw mount).

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};
use darude_broker::{Broker, Db, GrantParams};
use rusqlite::params;
use uuid::Uuid;

use crate::auth::wall_clock_millis;
use crate::users::UserRow;

pub const RIGHT_READ: &str = "read";
pub const RIGHT_WRITE: &str = "write";

/// The wire interface every volume share is granted at. Deliberately
/// NOT platform-synth: a volume grant is ordinary shareable authority
/// that flows into Self.held() and lowers into an agent's tool list,
/// exactly like shelves.v1.
pub const FS_IFACE: &str = "fs.v1";

#[derive(Debug, Clone)]
pub struct VolumeRow {
    pub id: String,
    pub owner_id: String,
    pub name: String,
    pub owner_cap: String,
    pub quota_bytes: i64,
    pub created_at: i64,
}

/// The caller's live grant on a volume: their best surviving cap row.
#[derive(Debug, Clone)]
pub struct VolumeGrant {
    pub cap_id: String,
    pub rights: Vec<String>,
    pub is_owner: bool,
}

impl VolumeGrant {
    pub fn can(&self, right: &str) -> bool {
        self.is_owner || self.rights.iter().any(|r| r == right)
    }
}

fn parse_rights(json: &str) -> Vec<String> {
    serde_json::from_str(json).unwrap_or_default()
}

/// The volume's backing directory: data/volumes/<id>.
pub fn volume_dir(data_dir: &Path, volume_id: &str) -> PathBuf {
    data_dir.join("volumes").join(volume_id)
}

// --- volume lifecycle ---------------------------------------------------

/// Create a volume owned by `owner`: the objects row, the owner cap
/// (parented to the owner's root cap, so account suspension severs the
/// volume and every share chained beneath it), the volumes row, and
/// the backing directory.
pub fn create_volume(
    broker: &Broker,
    db: &Db,
    owner: &UserRow,
    name: &str,
    data_dir: &Path,
) -> Result<VolumeRow> {
    let name = name.trim();
    if name.is_empty() {
        return Err(anyhow!("volume name required"));
    }
    let id = format!("vol-{}", Uuid::new_v4());
    let now = wall_clock_millis();
    db.with(|c| -> Result<()> {
        c.execute(
            "INSERT INTO objects (id, type, name, created_at) VALUES (?1, 'volume', ?2, ?3)",
            params![id, name, now],
        )?;
        Ok(())
    })?;
    let root = crate::users::ensure_user_root_cap(db, &owner.id)?;
    let owner_cap = broker.grant_capability(&GrantParams {
        subject_id: owner.id.clone(),
        object_id: id.clone(),
        rights: vec![RIGHT_READ.into(), RIGHT_WRITE.into()],
        parent_id: Some(root),
        logical: Some("owner".into()),
        display_tag: None,
        offerer_username: None,
        offer_label: None,
        offer_interface: None,
    })?;
    db.with(|c| -> Result<()> {
        c.execute(
            "INSERT INTO volumes (id, owner_id, name, owner_cap, quota_bytes, created_at)
             VALUES (?1, ?2, ?3, ?4, 0, ?5)",
            params![id, owner.id, name, owner_cap, now],
        )?;
        Ok(())
    })?;
    std::fs::create_dir_all(volume_dir(data_dir, &id))?;
    Ok(VolumeRow {
        id,
        owner_id: owner.id.clone(),
        name: name.into(),
        owner_cap,
        quota_bytes: 0,
        created_at: now,
    })
}

pub fn get_volume(db: &Db, volume_id: &str) -> Result<Option<VolumeRow>> {
    db.with(|c| -> Result<Option<VolumeRow>> {
        Ok(c.query_row(
            "SELECT id, owner_id, name, owner_cap, quota_bytes, created_at
             FROM volumes WHERE id = ?1",
            params![volume_id],
            |r| {
                Ok(VolumeRow {
                    id: r.get(0)?,
                    owner_id: r.get(1)?,
                    name: r.get(2)?,
                    owner_cap: r.get(3)?,
                    quota_bytes: r.get(4)?,
                    created_at: r.get(5)?,
                })
            },
        )
        .ok())
    })
}

pub fn rename_volume(db: &Db, volume_id: &str, name: &str) -> Result<()> {
    let name = name.trim();
    if name.is_empty() {
        return Err(anyhow!("volume name required"));
    }
    db.with(|c| -> Result<()> {
        c.execute("UPDATE volumes SET name = ?2 WHERE id = ?1", params![volume_id, name])?;
        c.execute("UPDATE objects SET name = ?2 WHERE id = ?1", params![volume_id, name])?;
        Ok(())
    })
}

/// Set the storage ceiling (0 = no quota). Advisory in v1 — fs.v1
/// quota() reports it; enforcement is the deferred quota ladder
/// (docs/fs-caps.md).
pub fn set_quota(db: &Db, volume_id: &str, quota_bytes: i64) -> Result<()> {
    if quota_bytes < 0 {
        return Err(anyhow!("quota must be >= 0"));
    }
    db.with(|c| -> Result<()> {
        c.execute(
            "UPDATE volumes SET quota_bytes = ?2 WHERE id = ?1",
            params![volume_id, quota_bytes],
        )?;
        Ok(())
    })
}

/// Delete a volume: sever the owner cap (every share chains beneath
/// it, so all holders lose access transitively), drop the rows, and
/// remove the backing directory — delete = rm the dir, the documented
/// contract. Capability rows stay, revoked, for audit legibility.
/// Consumers that had it bind-mounted keep the kernel mount until
/// their next restart (docs/fs-caps.md, "Honest edges").
pub fn delete_volume(broker: &Broker, db: &Db, volume: &VolumeRow, data_dir: &Path) -> Result<()> {
    broker.sever(&volume.owner_cap, "volume deleted")?;
    db.with(|c| -> Result<()> {
        c.execute("DELETE FROM volumes WHERE id = ?1", params![volume.id])?;
        c.execute("DELETE FROM objects WHERE id = ?1", params![volume.id])?;
        Ok(())
    })?;
    let dir = volume_dir(data_dir, &volume.id);
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    Ok(())
}

/// Volumes the user can see: owned, or reachable through a live grant.
pub fn list_volumes_for_user(broker: &Broker, db: &Db, user_id: &str) -> Result<Vec<VolumeRow>> {
    let rows: Vec<VolumeRow> = db.with(|c| -> Result<Vec<VolumeRow>> {
        let mut stmt = c.prepare(
            "SELECT DISTINCT v.id, v.owner_id, v.name, v.owner_cap, v.quota_bytes, v.created_at
               FROM volumes v
               JOIN capabilities cap ON cap.object_id = v.id
              WHERE cap.subject_id = ?1 AND cap.revoked_at IS NULL
              ORDER BY v.created_at ASC",
        )?;
        let rows = stmt.query_map(params![user_id], |r| {
            Ok(VolumeRow {
                id: r.get(0)?,
                owner_id: r.get(1)?,
                name: r.get(2)?,
                owner_cap: r.get(3)?,
                quota_bytes: r.get(4)?,
                created_at: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    // Re-check liveness through the sever chain per row.
    Ok(rows
        .into_iter()
        .filter(|v| {
            volume_grant(broker, db, user_id, &v.id)
                .ok()
                .flatten()
                .is_some()
        })
        .collect())
}

// --- grants on the volume -----------------------------------------------

/// The subject's best live cap on `volume_id` (owner cap first, same
/// rule as owners::direct_grant). The subject may be a user OR a grain
/// instance — grants are grants. None ⇒ no access at all.
pub fn volume_grant(
    broker: &Broker,
    db: &Db,
    subject_id: &str,
    volume_id: &str,
) -> Result<Option<VolumeGrant>> {
    let caps: Vec<(String, String, Option<String>)> =
        db.with(|c| -> Result<Vec<(String, String, Option<String>)>> {
            let mut stmt = c.prepare(
                "SELECT id, rights_json, logical FROM capabilities
                 WHERE subject_id = ?1 AND object_id = ?2 AND revoked_at IS NULL
                 ORDER BY (logical = 'owner') DESC, created_at DESC",
            )?;
            let rows = stmt.query_map(params![subject_id, volume_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
    Ok(caps
        .into_iter()
        .find(|(id, _, _)| !broker.is_severed(id))
        .map(|(cap_id, rights_json, logical)| VolumeGrant {
            cap_id,
            rights: parse_rights(&rights_json),
            is_owner: logical.as_deref() == Some("owner"),
        }))
}

fn effective_rights(requested: &[String], cap: Option<&VolumeGrant>) -> Vec<String> {
    requested
        .iter()
        .filter(|r| {
            (r.as_str() == RIGHT_READ || r.as_str() == RIGHT_WRITE)
                && cap.map(|g| g.can(r)).unwrap_or(true)
        })
        .cloned()
        .collect()
}

/// Share the volume with a user. Anyone with a live grant can pass it
/// on; the new grant chains under the granter's own cap and its rights
/// are capped to the granter's. Admins with no grant share unparented,
/// mirroring grain shares.
pub fn share_volume(
    broker: &Broker,
    db: &Db,
    granter: &UserRow,
    volume_id: &str,
    target: &UserRow,
    rights: &[String],
) -> Result<String> {
    let grant = volume_grant(broker, db, &granter.id, volume_id)?;
    let (parent_id, cap) = match grant {
        Some(g) => (Some(g.cap_id.clone()), Some(g)),
        None if granter.is_admin => (None, None),
        None => return Err(anyhow!("no access to volume")),
    };
    let effective = effective_rights(rights, cap.as_ref());
    if effective.is_empty() {
        return Err(anyhow!("no shareable rights (pick read and/or write)"));
    }
    broker.grant_capability(&GrantParams {
        subject_id: target.id.clone(),
        object_id: volume_id.into(),
        rights: effective,
        parent_id,
        logical: None,
        display_tag: None,
        offerer_username: Some(granter.handle.clone()),
        offer_label: None,
        offer_interface: None,
    })
}

/// Share the volume with a GRAIN (docs/fs-caps.md): the grant's
/// subject is the instance and its interface is fs.v1, so it lands in
/// that grain's Self.held() stash and the platform vends an fs.v1 cap
/// for it. Same discipline as the user share — chains under the
/// granter's own cap, rights capped — plus the shelves-share gate: the
/// granter must hold the TARGET grain (you provision your own agent;
/// you don't push volumes into someone else's grain).
///
/// `slot`, when given, names the consumer manifest's requires slot
/// this share binds: the grant's `logical` records it, and the
/// supervisor turns a slot that declares `mount:` into a bind mount at
/// the grain's next start. `offer_label` carries the volume name
/// (frozen at share time — the edge-name doctrine), which becomes the
/// agent-side tool name.
pub fn share_volume_with_grain(
    broker: &Broker,
    db: &Db,
    granter: &UserRow,
    volume: &VolumeRow,
    instance_id: &str,
    rights: &[String],
    slot: Option<&str>,
) -> Result<String> {
    let grant = volume_grant(broker, db, &granter.id, &volume.id)?;
    let (parent_id, cap) = match grant {
        Some(g) => (Some(g.cap_id.clone()), Some(g)),
        None if granter.is_admin => (None, None),
        None => return Err(anyhow!("no access to volume")),
    };
    if crate::owners::check_app_access_full(broker, db, &granter.id, instance_id)?.is_none()
        && !granter.is_admin
    {
        return Err(anyhow!("no access to that grain"));
    }
    let effective = effective_rights(rights, cap.as_ref());
    if effective.is_empty() {
        return Err(anyhow!("no shareable rights (pick read and/or write)"));
    }
    broker.grant_capability(&GrantParams {
        subject_id: instance_id.into(),
        object_id: volume.id.clone(),
        rights: effective,
        parent_id,
        logical: slot.map(str::to_string),
        display_tag: Some("volume-share".into()),
        offerer_username: Some(granter.handle.clone()),
        offer_label: Some(volume.name.clone()),
        offer_interface: Some(FS_IFACE.into()),
    })
}

/// Live non-owner caps on the volume, for the owner's share list.
/// Returns (cap_id, subject id, rights, granter handle, slot).
pub fn list_shares(
    broker: &Broker,
    db: &Db,
    volume_id: &str,
) -> Result<Vec<(String, String, Vec<String>, Option<String>, Option<String>)>> {
    let rows: Vec<(String, String, String, Option<String>, Option<String>)> =
        db.with(|c| -> Result<_> {
            let mut stmt = c.prepare(
                "SELECT id, subject_id, rights_json, logical, offerer_username
                 FROM capabilities
                 WHERE object_id = ?1 AND revoked_at IS NULL
                 ORDER BY created_at ASC",
            )?;
            let rows = stmt.query_map(params![volume_id], |r| {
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
        .filter(|(id, _, _, logical, _)| logical.as_deref() != Some("owner") && !broker.is_severed(id))
        .map(|(id, subject, rights_json, logical, offerer)| {
            (id, subject, parse_rights(&rights_json), offerer, logical)
        })
        .collect())
}

// --- the mount plane ----------------------------------------------------

/// A live volume grant held by an instance, as the supervisor's launch
/// path consumes it: which volume, into which manifest slot (the
/// grant's `logical`), with which rights.
#[derive(Debug, Clone)]
pub struct InstanceVolumeGrant {
    pub cap_id: String,
    pub volume_id: String,
    pub slot: Option<String>,
    pub rights: Vec<String>,
}

/// Every live volume grant whose subject is `instance_id`. The launch
/// path matches these against manifest requires slots that declare
/// `mount:`; the fs.v1 stash surface enumerates them independently via
/// discovery (offer_interface), so this stays mount-plane-only.
pub fn live_volume_grants_for_instance(
    broker: &Broker,
    db: &Db,
    instance_id: &str,
) -> Result<Vec<InstanceVolumeGrant>> {
    let rows: Vec<(String, String, Option<String>, String)> = db.with(|c| -> Result<_> {
        let mut stmt = c.prepare(
            "SELECT cap.id, cap.object_id, cap.logical, cap.rights_json
               FROM capabilities cap
               JOIN volumes v ON v.id = cap.object_id
              WHERE cap.subject_id = ?1 AND cap.revoked_at IS NULL
              ORDER BY cap.created_at ASC",
        )?;
        let rows = stmt.query_map(params![instance_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    Ok(rows
        .into_iter()
        .filter(|(id, _, _, _)| !broker.is_severed(id))
        .map(|(cap_id, volume_id, slot, rights_json)| InstanceVolumeGrant {
            cap_id,
            volume_id,
            slot,
            rights: parse_rights(&rights_json),
        })
        .collect())
}

/// A live fs.v1 grant held by an instance whose provider is another
/// GRAIN (not a platform volume) — the grain-served leg of the mount
/// plane (docs/fs-caps.md). The supervisor resolves the provider's
/// fs.v1 face and mounts a host-side FUSE bridge for it, exactly where
/// `live_volume_grants_for_instance` yields a directory to bind.
#[derive(Debug, Clone)]
pub struct InstanceFsGrant {
    pub cap_id: String,
    /// The provider grain instance whose fs.v1 face backs this mount.
    pub provider_id: String,
    pub slot: Option<String>,
    pub rights: Vec<String>,
    /// Who shared it — the principal the supervisor dials the provider
    /// as (mirrors self_cap::vend_grant's offerer rule).
    pub offerer: Option<String>,
}

/// Every live fs.v1 grant whose subject is `instance_id` and whose
/// object is NOT a volume — i.e. served by a provider grain. The
/// complement of `live_volume_grants_for_instance`: that one INNER
/// JOINs volumes (directory-backed, platform-served); this one is the
/// grains the volumes join excludes (FUSE-bridge-backed). Splitting the
/// two keeps each launch leg's resolution trivial — a directory to bind
/// vs. a capnp face to bridge — off the one `offer_interface = 'fs.v1'`
/// grant shape.
pub fn live_grain_fs_grants_for_instance(
    broker: &Broker,
    db: &Db,
    instance_id: &str,
) -> Result<Vec<InstanceFsGrant>> {
    let rows: Vec<(String, String, Option<String>, String, Option<String>)> =
        db.with(|c| -> Result<_> {
            let mut stmt = c.prepare(
                "SELECT cap.id, cap.object_id, cap.logical, cap.rights_json, cap.offerer_username
                   FROM capabilities cap
                  WHERE cap.subject_id = ?1
                    AND cap.offer_interface = ?2
                    AND cap.revoked_at IS NULL
                    AND cap.object_id NOT IN (SELECT id FROM volumes)
                  ORDER BY cap.created_at ASC",
            )?;
            let rows = stmt.query_map(params![instance_id, FS_IFACE], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
    Ok(rows
        .into_iter()
        .filter(|(id, _, _, _, _)| !broker.is_severed(id))
        .map(|(cap_id, provider_id, slot, rights_json, offerer)| InstanceFsGrant {
            cap_id,
            provider_id,
            slot,
            rights: parse_rights(&rights_json),
            offerer,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use darude_broker::{Broker, Db};

    fn fresh() -> (Broker, Db) {
        let db = Db::memory().unwrap();
        let broker = Broker::new(db.clone()).unwrap();
        (broker, db)
    }

    fn seed_user(db: &Db, id: &str) {
        db.with(|c| {
            c.execute(
                "INSERT INTO objects (id, type, name, created_at) VALUES (?1, 'user', ?1, 0)",
                params![id],
            )
            .unwrap();
            c.execute(
                "INSERT INTO users (id, handle, display_name, is_admin, created_at)
                 VALUES (?1, ?1, ?1, 0, 0)",
                params![id],
            )
            .unwrap();
        });
    }

    fn user_row(db: &Db, id: &str) -> UserRow {
        crate::users::get_user_by_id(db, id).unwrap().unwrap()
    }

    /// Unique per-test data dir, removed on drop (no tempfile dep in
    /// the workspace).
    struct TmpDir(PathBuf);
    impl TmpDir {
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn tmp() -> TmpDir {
        let dir = std::env::temp_dir().join(format!("darude-volumes-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        TmpDir(dir)
    }

    #[test]
    fn create_share_and_sever() {
        let (broker, db) = fresh();
        let dir = tmp();
        seed_user(&db, "alice");
        seed_user(&db, "bob");
        let alice = user_row(&db, "alice");
        let bob = user_row(&db, "bob");

        let vol = create_volume(&broker, &db, &alice, "media", dir.path()).unwrap();
        assert!(volume_dir(dir.path(), &vol.id).is_dir());

        // Owner grant: implicit everything.
        let g = volume_grant(&broker, &db, "alice", &vol.id).unwrap().unwrap();
        assert!(g.is_owner && g.can(RIGHT_WRITE));

        // Share read-only to bob; write is filtered by the vocabulary cap.
        let cap = share_volume(&broker, &db, &alice, &vol.id, &bob, &["read".into()]).unwrap();
        let bg = volume_grant(&broker, &db, "bob", &vol.id).unwrap().unwrap();
        assert!(bg.can(RIGHT_READ) && !bg.can(RIGHT_WRITE) && !bg.is_owner);
        assert_eq!(bg.cap_id, cap);
        assert_eq!(list_volumes_for_user(&broker, &db, "bob").unwrap().len(), 1);

        // Bob can pass on read but cannot mint write.
        seed_user(&db, "carol");
        let carol = user_row(&db, "carol");
        let err = share_volume(&broker, &db, &bob, &vol.id, &carol, &["write".into()]);
        assert!(err.is_err());

        // Severing bob's cap revokes on next check.
        broker.sever(&cap, "test").unwrap();
        assert!(volume_grant(&broker, &db, "bob", &vol.id).unwrap().is_none());
        assert!(list_volumes_for_user(&broker, &db, "bob").unwrap().is_empty());
    }

    #[test]
    fn delete_severs_and_removes_dir() {
        let (broker, db) = fresh();
        let dir = tmp();
        seed_user(&db, "alice");
        let alice = user_row(&db, "alice");
        let vol = create_volume(&broker, &db, &alice, "scratch", dir.path()).unwrap();
        let backing = volume_dir(dir.path(), &vol.id);
        std::fs::write(backing.join("a.txt"), b"hi").unwrap();

        delete_volume(&broker, &db, &vol, dir.path()).unwrap();
        assert!(!backing.exists());
        assert!(get_volume(&db, &vol.id).unwrap().is_none());
        assert!(volume_grant(&broker, &db, "alice", &vol.id).unwrap().is_none());
    }

    // The mount plane's two legs split cleanly off the one
    // `offer_interface = 'fs.v1'` grant shape: a grant on a VOLUME goes
    // to live_volume_grants_for_instance (a directory to bind), a grant
    // on a provider GRAIN goes to live_grain_fs_grants_for_instance (a
    // face to FUSE-bridge), and neither helper sees the other's rows.
    #[test]
    fn fs_grants_split_volume_from_grain() {
        let (broker, db) = fresh();
        let dir = tmp();
        seed_user(&db, "alice");
        let alice = user_row(&db, "alice");
        let vol = create_volume(&broker, &db, &alice, "media", dir.path()).unwrap();

        // A volume-backed fs.v1 grant to the consumer grain (slot `vol`).
        broker
            .grant_capability(&GrantParams {
                subject_id: "consumer-grain".into(),
                object_id: vol.id.clone(),
                rights: vec![RIGHT_READ.into()],
                parent_id: Some(vol.owner_cap.clone()),
                logical: Some("vol".into()),
                display_tag: Some("volume-share".into()),
                offerer_username: Some("alice".into()),
                offer_label: Some("media".into()),
                offer_interface: Some(FS_IFACE.into()),
            })
            .unwrap();

        // A GRAIN-served fs.v1 grant to the same consumer (slot `remote`):
        // the object is a provider grain instance, NOT a volume.
        db.with(|c| {
            c.execute(
                "INSERT INTO objects (id, type, name, created_at) VALUES ('provider-grain','app_instance','P',0)",
                [],
            )
            .unwrap();
        });
        let grain_cap = broker
            .grant_capability(&GrantParams {
                subject_id: "consumer-grain".into(),
                object_id: "provider-grain".into(),
                rights: vec![RIGHT_READ.into()],
                parent_id: None,
                logical: Some("remote".into()),
                display_tag: None,
                offerer_username: Some("alice".into()),
                offer_label: Some("shared fs".into()),
                offer_interface: Some(FS_IFACE.into()),
            })
            .unwrap();

        // The volume leg sees only the volume grant.
        let vgrants = live_volume_grants_for_instance(&broker, &db, "consumer-grain").unwrap();
        assert_eq!(vgrants.len(), 1);
        assert_eq!(vgrants[0].volume_id, vol.id);
        assert_eq!(vgrants[0].slot.as_deref(), Some("vol"));

        // The grain leg sees only the grain grant — provider, slot,
        // rights, and offerer all carried through for the FUSE bridge.
        let ggrants = live_grain_fs_grants_for_instance(&broker, &db, "consumer-grain").unwrap();
        assert_eq!(ggrants.len(), 1);
        assert_eq!(ggrants[0].provider_id, "provider-grain");
        assert_eq!(ggrants[0].slot.as_deref(), Some("remote"));
        assert_eq!(ggrants[0].offerer.as_deref(), Some("alice"));
        assert!(ggrants[0].rights.iter().any(|r| r == RIGHT_READ));

        // Severing the grain grant drops it from the grain leg (fail-closed).
        broker.sever(&grain_cap, "test").unwrap();
        assert!(live_grain_fs_grants_for_instance(&broker, &db, "consumer-grain")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn owner_suspension_cascades() {
        let (broker, db) = fresh();
        let dir = tmp();
        seed_user(&db, "alice");
        seed_user(&db, "bob");
        let alice = user_row(&db, "alice");
        let bob = user_row(&db, "bob");
        let vol = create_volume(&broker, &db, &alice, "media", dir.path()).unwrap();
        share_volume(&broker, &db, &alice, &vol.id, &bob, &["read".into()]).unwrap();

        // Severing the owner's root cap takes the volume and the share
        // with it, transitively — the parenting contract.
        let root = crate::users::ensure_user_root_cap(&db, "alice").unwrap();
        broker.sever(&root, "suspended").unwrap();
        assert!(volume_grant(&broker, &db, "alice", &vol.id).unwrap().is_none());
        assert!(volume_grant(&broker, &db, "bob", &vol.id).unwrap().is_none());
    }
}
