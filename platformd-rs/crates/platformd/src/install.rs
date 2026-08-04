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
use sha2::{Digest, Sha256};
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

/// v1 package content digest: sha256 of the raw manifest. Stable and
/// forgery-resistant for the privileged-isolation grant (an author can't
/// claim a whitelisted digest without producing the same manifest bytes).
pub fn manifest_content_digest(raw_manifest: &str) -> String {
    let mut h = Sha256::new();
    h.update(raw_manifest.as_bytes());
    format!("sha256:{:x}", h.finalize())
}

pub fn install_app(db: &Db, workspace_root: &Path, app_dir: &Path) -> Result<InstalledPackage> {
    install_app_inner(db, workspace_root, app_dir, false)
}

/// The on-disk app dir for an already-installed package, from its `source_url`
/// (`file://<abs>`). Used by the launch path to resolve package-relative
/// artifacts (e.g. a grain's sealed `template/` directory) at create_instance.
pub fn app_dir_for_package(db: &Db, package_id: &str) -> Result<PathBuf> {
    let source_url: String = db.with(|c| {
        c.query_row(
            "SELECT source_url FROM app_packages WHERE id = ?1",
            params![package_id],
            |r| r.get(0),
        )
    })?;
    source_url
        .strip_prefix("file://")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("package {package_id}: unrecognized source_url {source_url}"))
}

/// Install an app dir that lives **outside** the workspace — the path an
/// uploaded package takes (it's extracted into the platform's data dir, which
/// the control plane owns and can write, unlike the possibly read-only
/// workspace). Every package is location-independent now that `runtime: image`
/// is the only packaging: the image carries its own rootfs, and its archive
/// (like everything else) resolves relative to this app dir, with the digest
/// pin still verified at launch — so installing from outside the workspace
/// loses no integrity.
pub fn install_app_external(
    db: &Db,
    workspace_root: &Path,
    app_dir: &Path,
) -> Result<InstalledPackage> {
    install_app_inner(db, workspace_root, app_dir, true)
}

fn install_app_inner(
    db: &Db,
    workspace_root: &Path,
    app_dir: &Path,
    allow_external: bool,
) -> Result<InstalledPackage> {
    let now = wall_clock_millis();
    let app_dir_abs = std::fs::canonicalize(app_dir)
        .with_context(|| format!("canonicalize {}", app_dir.display()))?;
    let app_dir_rel = pathdiff::diff_paths(&app_dir_abs, workspace_root)
        .ok_or_else(|| anyhow!("app dir {} not relative to workspace", app_dir_abs.display()))?;
    if !allow_external && app_dir_rel.starts_with("..") {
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
    // Content digest: the forgery-resistant identity an admin
    // privileged-isolation grant keys on (docs/isolation-tiers.md). v1 is
    // the sha256 of the raw manifest, so re-installing a changed manifest
    // produces a new digest that falls off any existing grant (re-review on
    // change). Hashing the built grain artifacts is a stronger follow-up.
    let content_digest = manifest_content_digest(&raw);
    db.with(|c| -> Result<()> {
        c.execute(
            "INSERT INTO app_packages (
                id, source_url, source_ref, resolved_commit, manifest_json, created_at,
                content_digest
            ) VALUES (?1, ?2, 'local', 'local', ?3, ?4, ?5)",
            params![package_id, source_url, manifest_json, now, content_digest],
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
pub async fn create_instance(
    db: &Db,
    pkg: &InstalledPackage,
    data_dir: &Path,
    name: Option<&str>,
    grain_id: &str,
    parent_id: Option<&str>,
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

    // State template: a grain that ships a pre-sealed template directory
    // (built at package time by `platformd build-state-template`) is cloned
    // from it instead of cold-booting (docs/grain-templates.md). Presence of
    // the directory is the only signal — there is no runtime build and no
    // cold-boot fallback for a grain that declares one: a missing/empty
    // template dir fails instance creation loudly (the package wasn't built).
    if let Some(tmpl_rel) = &grain.template {
        let tmpl_dir = pkg.app_dir.join(tmpl_rel);
        let cloned = tmpl_dir.is_dir()
            && std::fs::read_dir(&tmpl_dir).map(|mut d| d.next().is_some()).unwrap_or(false);
        if !cloned {
            let _ = std::fs::remove_dir_all(data_dir.join("instances").join(&instance_id));
            return Err(anyhow!(
                "grain `{grain_id}` declares template `{tmpl_rel}` but {} is missing or empty \
                 — build the package (apps/<x>/fetch.sh runs `platformd build-state-template`)",
                tmpl_dir.display()
            ));
        }
        // state_dir was just created empty; clone_dir repopulates it (reflink
        // where the fs supports it, byte-copy otherwise). Offload to the
        // blocking pool — the byte-copy fallback can be a sizeable tree and
        // this runs on the single-threaded runtime's request path.
        let clone_res = {
            let tmpl_dir = tmpl_dir.clone();
            let state_dir = state_dir.clone();
            tokio::task::spawn_blocking(move || {
                crate::state_templates::clone_dir(&tmpl_dir, &state_dir)
            })
            .await
        };
        let failed = match clone_res {
            Ok(inner) => inner.err().map(|e| e.context(format!(
                "clone state template {}",
                tmpl_dir.display()
            ))),
            Err(join) => Some(anyhow!("clone state template task: {join}")),
        };
        if let Some(e) = failed {
            let _ = std::fs::remove_dir_all(data_dir.join("instances").join(&instance_id));
            return Err(e);
        }
    }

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
              (id, package_id, name, state_path, route_path, status, created_at, route_host, grain_id, parent_id)
             VALUES (?1, ?2, ?3, ?4, ?5, 'installed', ?6, ?7, ?8, ?9)",
            params![
                instance_id,
                pkg.package_id,
                display_name,
                state_dir.to_string_lossy().into_owned(),
                route_path,
                now,
                route_host,
                grain_id,
                parent_id,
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

/// Rename an instance's display name. Updates both the
/// `app_instances` row (source of truth the supervisor reloads on
/// start) and its `objects` row (the membrane UI resolves object
/// names from here), kept in sync.
pub fn rename_instance(db: &Db, instance_id: &str, name: &str) -> Result<()> {
    db.with(|c| -> Result<()> {
        let tx = c.unchecked_transaction()?;
        tx.execute(
            "UPDATE app_instances SET name = ?1 WHERE id = ?2",
            params![name, instance_id],
        )?;
        tx.execute(
            "UPDATE objects SET name = ?1 WHERE id = ?2",
            params![name, instance_id],
        )?;
        tx.commit()?;
        Ok(())
    })
}

/// One auto-started grain from a package install.
pub struct LaunchedGrain {
    pub grain_id: String,
    pub instance: InstalledInstance,
}

/// Launch a freshly-installed package's grain: create its instance,
/// set the owner, and grant its platform caps (spawn/shelf/powerbox/
/// user-notify/delegate/self). Returns the launched instance; the
/// caller starts it. There is no install-time wiring — a package IS
/// one grain since multi-grain packages were retired, and every
/// cross-grain edge is made at runtime (launch requiresBindings,
/// powerbox offers).
pub async fn launch_auto_start_grains(
    db: &Db,
    broker: &darude_broker::Broker,
    pkg: &InstalledPackage,
    data_dir: &Path,
    owner_id: &str,
) -> Result<Vec<LaunchedGrain>> {
    let mut launched: Vec<LaunchedGrain> = Vec::new();
    for grain in pkg.manifest.auto_start_grains() {
        let display = crate::manifest::grain_display_name(&pkg.manifest, grain);
        let inst = create_instance(db, pkg, data_dir, Some(&display), &grain.id, None).await?;
        let owner_roles = crate::manifest::grain_owner_roles(grain);
        let _ = crate::owners::set_owner(broker, &inst.instance_id, owner_id, &owner_roles);
        launched.push(LaunchedGrain {
            grain_id: grain.id.clone(),
            instance: inst,
        });
    }

    // Platform caps for the launched grain.
    for lg in &launched {
        let grain = pkg
            .manifest
            .grain(&lg.grain_id)
            .ok_or_else(|| anyhow!("no grain `{}` in manifest", lg.grain_id))?;
        let my_instance = &lg.instance.instance_id;
        // Spawn caps (manifest-declared scope; own-package default).
        grant_spawn_caps(broker, my_instance, grain, &pkg.package_id, None, None)?;
        // Shelf caps (the owner's home, chained under their root).
        grant_shelf_caps(db, broker, my_instance, grain, owner_id)?;
        // Powerbox-request caps (the consent flow's grain-side door).
        grant_powerbox_caps(broker, my_instance, grain)?;
        // User-notify caps (the attention channel: ping the owner).
        grant_user_notify_caps(broker, my_instance, grain)?;
        // Delegate caps (share a held sub-cap with another grain).
        grant_delegate_caps(broker, my_instance, grain)?;
        // Self cap (the reflective self-discovery handle).
        grant_self_caps(broker, my_instance, grain)?;
    }

    Ok(launched)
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
            .exports()
            .iter()
            .any(|e| crate::rpc::same_interface(e, interface))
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
            rights: rights.clone(),
            parent_id,
            logical: Some(logical.clone()),
            display_tag: None,
                    offerer_username: None,
                    offer_label: None,
                    offer_interface: None,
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
/// Scope (docs/spawn-policy.md): the require's declared `rights`
/// choose it, in the same `spawn:` vocabulary the grant carries —
/// `spawn:*` opts into the DERIVED universe (whatever the grain's
/// owning user may currently launch, evaluated live per spawn),
/// `spawn:<pkg>` names an explicit package. No spawn entries =
/// SIBLING-ONLY, the historical default: the grain's own package and
/// nothing else. Declaring scope in the manifest keeps the authority
/// visible at install/launch time like every other declared require.
///
/// `bound` clamps the declared scope (set intersection, star =
/// everything): a SPAWNED grain's spawn caps are bounded by its
/// parent's own scope ∩ the parent's spawnMask, so delegation only
/// narrows at any depth. None (launch path) applies no clamp.
/// SpawnImpl is fail-safe — an empty resulting scope spawns nothing,
/// but the cap is still minted so the grain gets a clean refusal
/// instead of a missing require.
pub fn grant_spawn_caps(
    broker: &darude_broker::Broker,
    instance_id: &str,
    grain: &GrainConfig,
    own_package_id: &str,
    parent_cap_id: Option<&str>,
    bound: Option<&crate::rpc::spawner::SpawnScope>,
) -> Result<()> {
    use crate::manifest::Requirement;
    use crate::rpc::spawner::SpawnScope;
    for (logical, req) in &grain.requires {
        let Requirement::Interface { interface, rights, .. } = req else {
            continue;
        };
        if interface != "spawn.v1" {
            continue;
        }
        let mut declared = SpawnScope::from_rights(rights.iter().map(|s| s.as_str()));
        if declared.is_empty() {
            // Sibling-only default.
            declared.packages.push(own_package_id.to_string());
        }
        let effective = match bound {
            Some(b) => declared.intersect(b),
            None => declared,
        };
        broker.grant_capability(&darude_broker::GrantParams {
            subject_id: instance_id.into(),
            // Self-reference: spawn caps don't point at another
            // grain. The handshake recognizes spawn.v1 and routes
            // to a SpawnImpl regardless of object_id.
            object_id: instance_id.into(),
            rights: effective.to_rights(),
            // Launch-time grants are roots; a SPAWNED grain's spawn
            // cap chains under its ownership row, so severing the
            // spawner's hold on the child also revokes everything
            // the child went on to spawn (recursion stays inside
            // the parent's severable subtree).
            parent_id: parent_cap_id.map(|s| s.to_string()),
            logical: Some(logical.clone()),
            display_tag: Some("platform:spawn".into()),
            offerer_username: None,
            offer_label: None,
            offer_interface: None,
        })?;
    }
    Ok(())
}

/// Auto-grant Shelf caps for `requires:` entries whose interface is
/// "shelf.v1". The object_id is the OWNER's user id — the shelf a
/// grain sees is its owner's home (that's the point: an agent grain
/// walking "my user's grains"). The grant chains under the owner's
/// root cap, so suspending the user (or severing this row from the
/// capabilities tab) kills the grain's shelf access transitively.
///
/// Launch-time only: a spawned (subagent) child's owner is a grain,
/// not a user, and there is no user shelf to point at — do_spawn
/// deliberately does not call this.
pub fn grant_shelf_caps(
    db: &Db,
    broker: &darude_broker::Broker,
    instance_id: &str,
    grain: &GrainConfig,
    owner_user_id: &str,
) -> Result<()> {
    use crate::manifest::Requirement;
    for (logical, req) in &grain.requires {
        let Requirement::Interface { interface, .. } = req else {
            continue;
        };
        if interface != "shelf.v1" {
            continue;
        }
        // Only real users have shelves. A non-user owner (platform
        // seed, grain-spawned child) leaves the slot ungranted; the
        // resolver simply won't deliver it.
        if crate::users::get_user_by_id(db, owner_user_id)?.is_none() {
            continue;
        }
        let root = crate::users::ensure_user_root_cap(db, owner_user_id)?;
        broker.grant_capability(&darude_broker::GrantParams {
            subject_id: instance_id.into(),
            object_id: owner_user_id.into(),
            rights: vec!["shelf".into()],
            parent_id: Some(root),
            logical: Some(logical.clone()),
            display_tag: Some("platform:shelf".into()),
            offerer_username: None,
            offer_label: None,
            offer_interface: None,
        })?;
    }
    Ok(())
}

/// Auto-grant PowerboxRequest caps for `requires:` entries whose
/// interface is "powerbox_request.v1". Self-referenced like spawn caps
/// (platform-vended, no upstream grain); parentless at launch, so the
/// grain's ability to ASK is severable on its own without touching
/// anything else. Requests are decided by whoever owns the instance at
/// decision time — ownership is resolved then, not captured here.
pub fn grant_powerbox_caps(
    broker: &darude_broker::Broker,
    instance_id: &str,
    grain: &GrainConfig,
) -> Result<()> {
    use crate::manifest::Requirement;
    for (logical, req) in &grain.requires {
        let Requirement::Interface { interface, .. } = req else {
            continue;
        };
        if interface != "powerbox_request.v1" {
            continue;
        }
        broker.grant_capability(&darude_broker::GrantParams {
            subject_id: instance_id.into(),
            object_id: instance_id.into(),
            rights: vec!["request".into()],
            parent_id: None,
            logical: Some(logical.clone()),
            display_tag: Some("platform:powerbox".into()),
            offerer_username: None,
            offer_label: None,
            offer_interface: None,
        })?;
    }
    Ok(())
}

/// Auto-grant UserNotify caps for `requires:` entries whose interface
/// is "user-notify.v1". Same shape as grant_powerbox_caps: platform-
/// vended, self-referenced, parentless — so a grain's ability to ping
/// its owner is severable on its own (mute = sever) without touching
/// anything else. The owner is resolved at CALL time, not captured
/// here, so ownership transfer moves the pings with it.
pub fn grant_user_notify_caps(
    broker: &darude_broker::Broker,
    instance_id: &str,
    grain: &GrainConfig,
) -> Result<()> {
    use crate::manifest::Requirement;
    for (logical, req) in &grain.requires {
        let Requirement::Interface { interface, .. } = req else {
            continue;
        };
        if interface != "user-notify.v1" {
            continue;
        }
        broker.grant_capability(&darude_broker::GrantParams {
            subject_id: instance_id.into(),
            object_id: instance_id.into(),
            rights: vec!["notify".into()],
            parent_id: None,
            logical: Some(logical.clone()),
            display_tag: Some("platform:notify".into()),
            offerer_username: None,
            offer_label: None,
            offer_interface: None,
        })?;
    }
    Ok(())
}

/// Auto-grant Delegate caps for `requires:` entries whose interface is
/// "delegate.v1". Same shape as grant_powerbox_caps: platform-vended,
/// self-referenced, parentless — so a grain's ability to hand out its
/// held sub-caps is severable on its own (revoke = it can delegate no
/// more) without touching the delegations it already made (those chain
/// under the holder's hold on each source cap, not under this grant).
/// Canonically declared by an agent grain that shares saved tool
/// sub-caps with the subagents it spawns.
pub fn grant_delegate_caps(
    broker: &darude_broker::Broker,
    instance_id: &str,
    grain: &GrainConfig,
) -> Result<()> {
    use crate::manifest::Requirement;
    for (logical, req) in &grain.requires {
        let Requirement::Interface { interface, .. } = req else {
            continue;
        };
        if interface != "delegate.v1" {
            continue;
        }
        broker.grant_capability(&darude_broker::GrantParams {
            subject_id: instance_id.into(),
            object_id: instance_id.into(),
            rights: vec!["delegate".into()],
            parent_id: None,
            logical: Some(logical.clone()),
            display_tag: Some("platform:delegate".into()),
            offerer_username: None,
            offer_label: None,
            offer_interface: None,
        })?;
    }
    Ok(())
}

/// Auto-grant a Self cap for `requires:` entries whose interface is
/// "self.v1" (docs/self-discovery.md, migration step 2). Self-referenced
/// and parentless like the other platform-served caps: the object is the
/// grain itself (its authority is its own subtree), and severing this grant
/// only removes the grain's reflective handle — it revokes none of the caps
/// the handle would have enumerated. Provisional wiring: the destination is
/// a single bootstrap-issued Self (migration step 4), not a manifest opt-in.
pub fn grant_self_caps(
    broker: &darude_broker::Broker,
    instance_id: &str,
    grain: &GrainConfig,
) -> Result<()> {
    use crate::manifest::Requirement;
    for (logical, req) in &grain.requires {
        let Requirement::Interface { interface, rights, .. } = req else {
            continue;
        };
        if interface != "self.v1" {
            continue;
        }
        // The manifest-declared rights ARE the Self vocabulary — `read`
        // for discovery, plus any of `sever`/`observe`/… for the ops half.
        // Attenuation stays visible at install/launch like every require.
        let rights = if rights.is_empty() { vec!["read".into()] } else { rights.clone() };
        broker.grant_capability(&darude_broker::GrantParams {
            subject_id: instance_id.into(),
            object_id: instance_id.into(),
            rights,
            parent_id: None,
            logical: Some(logical.clone()),
            display_tag: Some("platform:self".into()),
            offerer_username: None,
            offer_label: None,
            offer_interface: None,
        })?;
    }
    Ok(())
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
    fn content_digest_is_stable_and_changes_with_manifest() {
        let a = manifest_content_digest("id: foo\nversion: 1\n");
        // Stable for identical bytes.
        assert_eq!(a, manifest_content_digest("id: foo\nversion: 1\n"));
        assert!(a.starts_with("sha256:"));
        // Any change yields a different digest → falls off existing grants.
        assert_ne!(a, manifest_content_digest("id: foo\nversion: 2\n"));
    }

    #[test]
    fn slugify_strips_punctuation() {
        assert_eq!(slugify_app_id("Basic.Chat!"), "basic-chat");
        assert_eq!(slugify_app_id("---"), "app");
        assert_eq!(slugify_app_id(""), "app");
    }

    /// Launch two single-grain packages and wire them the way a
    /// requiresBindings launch does (grant_bindings — the only wiring
    /// path left now that install-time `from:` is gone). The consumer's
    /// `llm` require becomes a broker grant subject=consumer →
    /// object=provider under the declared logical name.
    #[test]
    fn launch_and_bind_wires_the_chain() {
        let tmp = std::env::temp_dir().join(format!("darude-cluster-{}", Uuid::new_v4()));
        let db = Db::memory().unwrap();
        let broker = darude_broker::Broker::new(db.clone()).unwrap();
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mk = |id: &str, yaml: &str| {
            let dir = tmp.join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("darude.app.yaml"), yaml).unwrap();
            let pkg = install_app(&db, &tmp, &dir).unwrap();
            let launched = rt
                .block_on(launch_auto_start_grains(&db, &broker, &pkg, &data_dir, "owner-user"))
                .unwrap();
            assert_eq!(launched.len(), 1, "a package launches its one grain");
            (pkg, launched[0].instance.instance_id.clone())
        };
        let (_ppkg, provider_inst) = mk(
            "provider",
            "id: provider\nname: P\nversion: '0'\n\
             runtime: { type: image, image: darude.local/t, command: [/bin/true] }\n\
             api: llm.chat.v1\n",
        );
        let (cpkg, consumer_inst) = mk(
            "consumer",
            "id: consumer\nname: C\nversion: '0'\n\
             runtime: { type: image, image: darude.local/t, command: [/bin/true] }\n\
             requires:\n  llm: { interface: llm.chat.v1, rights: [complete] }\n",
        );

        let bindings: std::collections::BTreeMap<String, String> =
            [("llm".to_string(), provider_inst.clone())].into();
        grant_bindings(&db, &broker, &consumer_inst, &cpkg.manifest, &bindings, None).unwrap();

        // consumer→provider grant exists with logical "llm".
        let wired: i64 = db.with(|c| {
            c.query_row(
                "SELECT COUNT(*) FROM capabilities
                 WHERE subject_id = ?1 AND object_id = ?2 AND logical = 'llm'",
                rusqlite::params![consumer_inst, provider_inst],
                |r| r.get(0),
            )
            .unwrap()
        });
        assert_eq!(wired, 1, "consumer wired to provider");

        // Binding a grain that doesn't advertise the interface refuses.
        let bad: std::collections::BTreeMap<String, String> =
            [("llm".to_string(), consumer_inst.clone())].into();
        let err = grant_bindings(&db, &broker, &provider_inst, &cpkg.manifest, &bad, None)
            .unwrap_err();
        assert!(err.to_string().contains("does not advertise"), "got: {err}");
    }

    #[test]
    fn external_install_accepts_out_of_workspace_image() {
        // A package installed from outside the workspace (the upload path) is
        // location-independent: the image carries its own rootfs and the
        // archive resolves relative to the app dir, so nothing needs the
        // workspace. install_app (non-external) still refuses it.
        let ws = std::env::temp_dir().join(format!("darude-ws-{}", Uuid::new_v4()));
        let pkgdir = std::env::temp_dir().join(format!("darude-ext-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&pkgdir).unwrap();
        let db = Db::memory().unwrap();

        std::fs::write(
            pkgdir.join("darude.app.yaml"),
            r#"
id: ext-img
name: ext
version: 0.0.0
runtime:
  type: image
  image: "x@sha256:abc"
  command: ["/bin/true"]
"#,
        )
        .unwrap();
        let pkg = install_app_external(&db, &ws, &pkgdir).expect("external image install");
        assert_eq!(pkg.manifest.id, "ext-img");
        // The in-workspace entry point still enforces containment.
        let err = match install_app(&db, &ws, &pkgdir) {
            Ok(_) => panic!("install_app should refuse a dir outside the workspace"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("not inside workspace"), "got: {err}");

        let _ = std::fs::remove_dir_all(&ws);
        let _ = std::fs::remove_dir_all(&pkgdir);
    }
}
