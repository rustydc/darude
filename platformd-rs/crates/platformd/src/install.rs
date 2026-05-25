// install + create-instance — direct port of packages/platformd/src/
// install.ts. Same SQL writes, same dir layout, same hostname slug
// derivation.
//
// Layering:
//   install_app          — register a package row from a manifest dir.
//                          Idempotent across calls but creates a new
//                          package_id each time (the platform allows
//                          multiple versions of the same app).
//   create_instance      — create one running-instance row + state dirs
//                          from an installed package. Pure side-effect;
//                          no broker grants, no supervisor start.
//   grant_bindings       — apply `requires_bindings` for an instance:
//                          for each (logical, grain_id) pair, look up
//                          the matching requires entry on the manifest,
//                          validate the binding grain provides the
//                          required interface, then mint a broker grant
//                          chaining parent_id from the binder's access.
//
// Composition: the launch path (POST /api/apps/:id/launch) runs
//   create_instance → grant_bindings → supervisor start. No platform-
//   side auto-binding — the caller decides every binding explicitly,
//   even if there's only one candidate to pick. (No layering
//   violations of the form "the platform knows interface X belongs
//   with grain Y.")

use anyhow::{anyhow, Context, Result};
use darude_broker::Db;
use rand::RngCore;
use rusqlite::params;
use std::path::{Path, PathBuf};
use uuid::Uuid;

use crate::manifest::{grain_has_http, parse as parse_manifest, GrainConfig, Manifest};

pub struct InstalledPackage {
    pub package_id: String,
    pub manifest: Manifest,
    pub app_dir: PathBuf,
    pub app_dir_rel: String,
}

pub struct InstalledInstance {
    pub instance_id: String,
    pub package_id: String,
    pub manifest: Manifest,
    pub app_dir_rel: String,
    pub app_dir_abs: PathBuf,
    pub state_dir: PathBuf,
    pub run_dir: PathBuf,
    pub route_host: Option<String>,
}

pub fn install_app(db: &Db, workspace_root: &Path, app_dir: &Path) -> Result<InstalledPackage> {
    let now = wall_clock_millis();
    let app_dir_abs = std::fs::canonicalize(app_dir)
        .with_context(|| format!("canonicalize {}", app_dir.display()))?;
    let app_dir_rel = pathdiff::diff_paths(&app_dir_abs, workspace_root)
        .ok_or_else(|| anyhow!("app dir {} not under workspace", app_dir_abs.display()))?;
    if app_dir_rel.starts_with("..") {
        return Err(anyhow!(
            "install_app: app dir {} is not inside workspace",
            app_dir_abs.display()
        ));
    }
    let manifest_path = app_dir_abs.join("darude.app.yaml");
    let raw = std::fs::read_to_string(&manifest_path)
        .with_context(|| format!("read {}", manifest_path.display()))?;
    let manifest = parse_manifest(&raw)?;
    let package_id = Uuid::new_v4().to_string();
    let manifest_json = serde_json::to_string(&serde_json::json!({
        "id": manifest.id,
        "name": manifest.name,
        "version": manifest.version,
        // Best-effort manifest passthrough; the rust struct doesn't
        // serialize cleanly because of the heterogeneous requires.
        // The TS reads back `manifest_json` for diagnostics only.
    }))?;
    let source_url = format!("file://{}", app_dir_abs.display());
    db.with(|c| -> Result<()> {
        c.execute(
            "INSERT INTO app_packages (
                id, source_url, source_ref, resolved_commit, manifest_json, created_at
            ) VALUES (?1, ?2, 'local', 'local', ?3, ?4)",
            params![package_id, source_url, manifest_json, now],
        )?;
        Ok(())
    })?;
    Ok(InstalledPackage {
        package_id,
        manifest,
        app_dir: app_dir_abs,
        app_dir_rel: app_dir_rel.to_string_lossy().into_owned(),
    })
}

/// Create an instance of a specific grain within a package. The
/// grain_id picks which template in the (possibly multi-grain)
/// manifest to instantiate; pass DEFAULT_GRAIN_ID ("main") for
/// auto-promoted flat manifests. The instance's route_host is
/// allocated only if that grain has an HTTP route.
pub fn create_instance(
    db: &Db,
    pkg: &InstalledPackage,
    data_dir: &Path,
    name: Option<&str>,
    grain_id: &str,
) -> Result<InstalledInstance> {
    let now = wall_clock_millis();
    let grain: &GrainConfig = pkg
        .manifest
        .grain(grain_id)
        .ok_or_else(|| anyhow!("package {} has no grain `{grain_id}`", pkg.package_id))?;
    let instance_id = Uuid::new_v4().to_string();
    let state_dir = data_dir.join("instances").join(&instance_id).join("state");
    let run_dir = data_dir.join("instances").join(&instance_id).join("run");
    std::fs::create_dir_all(&state_dir)?;
    std::fs::create_dir_all(&run_dir)?;

    let display_name = name.unwrap_or(&pkg.manifest.id).to_string();
    let route_path = format!("/app/{instance_id}/");
    let route_host = if grain_has_http(grain) {
        let mut suffix = [0u8; 4];
        rand::thread_rng().fill_bytes(&mut suffix);
        Some(format!(
            "{}-{}",
            slugify_app_id(&pkg.manifest.id),
            hex::encode(suffix)
        ))
    } else {
        None
    };

    db.with(|c| -> Result<()> {
        let tx = c.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO app_instances
              (id, package_id, name, state_path, route_path, status, created_at, route_host, grain_id)
             VALUES (?1, ?2, ?3, ?4, ?5, 'installed', ?6, ?7, ?8)",
            params![
                instance_id,
                pkg.package_id,
                display_name,
                state_dir.to_string_lossy().into_owned(),
                route_path,
                now,
                route_host,
                grain_id,
            ],
        )?;
        tx.execute(
            "INSERT INTO objects (id, type, name, metadata_json, created_at)
             VALUES (?1, 'app_instance', ?2, ?3, ?4)",
            params![
                instance_id,
                display_name,
                serde_json::json!({ "packageId": pkg.package_id }).to_string(),
                now,
            ],
        )?;
        tx.commit()?;
        Ok(())
    })?;

    Ok(InstalledInstance {
        instance_id,
        package_id: pkg.package_id.clone(),
        manifest: pkg.manifest.clone(),
        app_dir_rel: pkg.app_dir_rel.clone(),
        app_dir_abs: pkg.app_dir.clone(),
        state_dir,
        run_dir,
        route_host,
    })
}

/// Apply `requires_bindings` to a newly-created instance. For each
/// pair, look up the manifest's matching requires entry, verify the
/// binding grain advertises the required interface, then mint a
/// broker grant subject=instance → object=binding, parent_id chained
/// from the binder's own access.
///
/// `binder_user_id` is used to walk the binder's access (so revoking
/// the user's source share also severs anything they bound it into);
/// pass `None` when the platform itself does the binding (seed
/// singletons), which yields parent_id=None.
pub fn grant_bindings(
    db: &Db,
    broker: &darude_broker::Broker,
    instance_id: &str,
    manifest: &Manifest,
    bindings: &std::collections::BTreeMap<String, String>,
    binder_user_id: Option<&str>,
) -> Result<()> {
    use crate::manifest::Requirement;
    // Bindings apply to the instance's grain. Callers operate on
    // single-grain (flat) manifests today, so the primary grain is
    // the right requires map.
    let grain_requires = &manifest.primary_grain().requires;
    for (logical, binding_grain) in bindings {
        let req = grain_requires.get(logical).ok_or_else(|| {
            anyhow!("manifest has no requires entry `{logical}`")
        })?;
        let Requirement::Interface { interface, rights, .. } = req else {
            return Err(anyhow!(
                "requires.{logical} is not an interface entry; can't bind"
            ));
        };
        // Validate the binding grain actually advertises the
        // requested interface. We read its manifest off disk via
        // the offer module's helper — same source of truth used by
        // the powerbox path.
        let bindee_manifest = crate::rpc::offer::read_manifest_for_instance(db, binding_grain)
            .with_context(|| format!("read manifest for binding grain {binding_grain}"))?;
        if !bindee_manifest
            .primary_grain()
            .provides
            .iter()
            .any(|p| &p.interface == interface)
        {
            return Err(anyhow!(
                "grain {binding_grain} does not advertise interface {interface}"
            ));
        }
        // parent_id: chain through the binder's own access. None when
        // the binder is the platform itself (seed time), or when the
        // user owns the binding grain (their access has no cap row).
        let parent_id = binder_user_id.and_then(|uid| {
            crate::owners::check_app_access_full(broker, db, uid, binding_grain)
                .ok()
                .flatten()
                .and_then(|g| g.cap_id)
        });
        broker.grant_capability(&darude_broker::GrantParams {
            subject_id: instance_id.to_string(),
            object_id: binding_grain.clone(),
            interface: interface.clone(),
            rights: rights.clone(),
            parent_id,
            logical: Some(logical.clone()),
            display_tag: None,
        })?;
    }
    Ok(())
}

/// Auto-grant Spawn caps for any `requires:` entries in the
/// manifest whose interface is "spawn.v1". Called at install time
/// (and on launch) so the grain receives a Spawn cap from its
/// next handshake. The object_id is the grain's own instance id
/// (a self-reference, since platform-vended caps have no upstream
/// grain); the logical name is whatever the manifest used so the
/// grain's `requires.<name>` lookup works.
///
/// Authorization defaults to SIBLING-ONLY: the granted cap is
/// scoped to instantiate only `own_package_id` (encoded as a
/// `spawn:<package>` entry in rights). A grain can't spawn outside
/// its own package without an explicit wider grant (admin / UI).
/// SpawnImpl is fail-safe — no spawn entries means spawn nothing.
pub fn grant_spawn_caps(
    broker: &darude_broker::Broker,
    instance_id: &str,
    grain: &GrainConfig,
    own_package_id: &str,
) -> Result<()> {
    use crate::manifest::Requirement;
    for (logical, req) in &grain.requires {
        let Requirement::Interface { interface, .. } = req else {
            continue;
        };
        if interface != "spawn.v1" {
            continue;
        }
        broker.grant_capability(&darude_broker::GrantParams {
            subject_id: instance_id.into(),
            // Self-reference: spawn caps don't point at another
            // grain. The handshake recognizes spawn.v1 and routes
            // to a SpawnImpl regardless of object_id.
            object_id: instance_id.into(),
            interface: interface.clone(),
            // Sibling-only allowlist. Wider scopes (cross-package)
            // are minted out-of-band, not from the manifest.
            rights: vec![format!("spawn:{own_package_id}")],
            parent_id: None,
            logical: Some(logical.clone()),
            display_tag: Some("platform:spawn".into()),
        })?;
    }
    Ok(())
}

pub fn set_instance_secret(db: &Db, instance_id: &str, env: &str, kind: &str, value: &[u8]) -> Result<()> {
    let now = wall_clock_millis();
    let name = format!("{instance_id}:{env}");
    db.with(|c| -> Result<()> {
        let existing: Option<String> = c
            .query_row(
                "SELECT id FROM secrets WHERE name = ?1",
                params![name],
                |r| r.get(0),
            )
            .ok();
        if let Some(id) = existing {
            c.execute(
                "UPDATE secrets SET encrypted_value = ?1, kind = ?2 WHERE id = ?3",
                params![value, kind, id],
            )?;
        } else {
            c.execute(
                "INSERT INTO secrets (id, name, kind, encrypted_value, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![Uuid::new_v4().to_string(), name, kind, value, now],
            )?;
        }
        Ok(())
    })
}

pub fn read_instance_secrets(db: &Db, instance_id: &str) -> Result<Vec<(String, String)>> {
    let prefix = format!("{instance_id}:");
    db.with(|c| -> Result<Vec<(String, String)>> {
        let pattern = format!("{prefix}%");
        let mut stmt = c.prepare(
            "SELECT name, encrypted_value FROM secrets WHERE name LIKE ?1",
        )?;
        let rows = stmt.query_map(params![pattern], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (name, blob) = row?;
            let env = name.strip_prefix(&prefix).unwrap_or(&name).to_string();
            let value = String::from_utf8(blob).unwrap_or_default();
            out.push((env, value));
        }
        Ok(out)
    })
}

fn slugify_app_id(id: &str) -> String {
    let s: String = id
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
        .collect();
    let s = s.trim_matches('-').to_string();
    if s.is_empty() {
        "app".into()
    } else {
        s
    }
}

fn wall_clock_millis() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_strips_punctuation() {
        assert_eq!(slugify_app_id("Basic.Chat!"), "basic-chat");
        assert_eq!(slugify_app_id("---"), "app");
        assert_eq!(slugify_app_id(""), "app");
    }
}
