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

/// v1 package content digest: sha256 of the raw manifest. Kept as the
/// manifest-entry hash inside the v2 digest; no longer a package
/// identity on its own (it never covered the bits that run).
pub fn manifest_content_digest(raw_manifest: &str) -> String {
    let mut h = Sha256::new();
    h.update(raw_manifest.as_bytes());
    format!("sha256:{:x}", h.finalize())
}

/// v2 package content digest: sha256 over the manifest bytes AND the
/// resolved artifacts the manifest executes — the identity a
/// privileged-isolation grant keys on (docs/isolation-tiers.md). v1
/// hashed only the manifest text, so a binary swapped at the same path
/// kept its digest (and any host-kernel grant). v2 closes that: the
/// grant binds to the bits, and the supervisor re-verifies the bits
/// against the recorded digest before honoring a grant at spawn.
///
/// What's covered, per grain:
///   - the raw manifest bytes (requires/provides/egress/permissions);
///   - every `command` argv element that resolves to a regular file
///     under the workspace: `{{workspace}}`-substituted paths, and
///     relative paths resolved against the app dir (`./start.sh`);
///   - a `compose` grain's compose file.
///
/// Deliberately NOT covered:
///   - absolute host paths (`/bin/bash`, `binds:` like /etc/ssl/certs):
///     platform trust, not package content — hashing them would make
///     digests machine-specific. Their *declaration* is still covered
///     via the manifest bytes.
///   - compose image contents (pin images by digest in the compose
///     file to fold them into this identity) and whatever a start
///     script execs from a host-fetched upstream tree — documented
///     residuals, the bridge/compose trust boundary.
///
/// A `{{workspace}}` artifact that doesn't exist yet (bridges install
/// before their fetch.sh has run) digests as an explicit `missing`
/// entry: install succeeds, and when the artifact appears the digest
/// changes — re-stamped at the next startup sweep, re-reviewed for any
/// grant. Identical bytes → identical digest, on any machine.
pub fn package_content_digest(workspace_root: &Path, app_dir: &Path) -> Result<String> {
    let workspace_root =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let app_dir = std::fs::canonicalize(app_dir).unwrap_or_else(|_| app_dir.to_path_buf());
    let manifest_path = app_dir.join("darude.app.yaml");
    let raw = std::fs::read_to_string(&manifest_path)
        .with_context(|| format!("read {}", manifest_path.display()))?;
    let manifest = parse_manifest(&raw)?;

    // Sorted, deduped artifact lines (grains often share a binary).
    let mut artifacts = std::collections::BTreeSet::new();
    for grain in &manifest.grains {
        match &grain.runtime {
            crate::manifest::RuntimeSpec::Command { command, .. } => {
                for el in command {
                    if let Some(line) = artifact_line(&workspace_root, &app_dir, el)? {
                        artifacts.insert(line);
                    }
                }
            }
            crate::manifest::RuntimeSpec::Compose { file, .. } => {
                // The compose file is a declared artifact: missing is
                // recorded, not skipped.
                if let Some(line) = file_line(&workspace_root, &app_dir.join(file), file)? {
                    artifacts.insert(line);
                } else {
                    artifacts.insert(format!("artifact {file} missing"));
                }
            }
        }
    }

    let mut h = Sha256::new();
    h.update(format!("manifest {}\n", manifest_content_digest(&raw)));
    for line in &artifacts {
        h.update(line);
        h.update(b"\n");
    }
    Ok(format!("dckv2:{:x}", h.finalize()))
}

/// One argv element's digest line, or None if it isn't package content.
/// `{{workspace}}` elements are *declared* workspace artifacts — absent
/// resolves to an explicit `missing` line. Bare relative elements are
/// only hashed if they resolve to a real file under the workspace via
/// the app dir (a flag like `-cp` simply doesn't); bare absolute paths
/// are host/platform trust and never hashed.
fn artifact_line(workspace_root: &Path, app_dir: &Path, element: &str) -> Result<Option<String>> {
    let declared = element.contains("{{workspace}}");
    let candidate = if declared {
        PathBuf::from(element.replace("{{workspace}}", &workspace_root.to_string_lossy()))
    } else if !element.starts_with('/') {
        app_dir.join(element)
    } else {
        return Ok(None);
    };
    match file_line(workspace_root, &candidate, element)? {
        Some(line) => Ok(Some(line)),
        None if declared => Ok(Some(format!("artifact {element} missing"))),
        None => Ok(None),
    }
}

/// Hash one resolved candidate path if it's a regular file under the
/// workspace (post-canonicalize, so a symlink can't smuggle bits in
/// from outside). `label` keeps the line stable across machines: the
/// manifest's own spelling, not the absolute host path.
fn file_line(workspace_root: &Path, candidate: &Path, label: &str) -> Result<Option<String>> {
    let Ok(real) = std::fs::canonicalize(candidate) else {
        return Ok(None);
    };
    if !real.is_file() || !real.starts_with(workspace_root) {
        return Ok(None);
    }
    let mut f = std::fs::File::open(&real)
        .with_context(|| format!("open artifact {}", real.display()))?;
    let mut h = Sha256::new();
    std::io::copy(&mut f, &mut h)
        .with_context(|| format!("hash artifact {}", real.display()))?;
    Ok(Some(format!("artifact {label} sha256:{:x}", h.finalize())))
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
    // Content digest: the forgery-resistant identity an admin
    // privileged-isolation grant keys on (docs/isolation-tiers.md).
    // v2 covers manifest + resolved artifacts, so a changed manifest OR
    // a changed binary produces a new digest that falls off any
    // existing grant (re-review on change).
    let content_digest = package_content_digest(workspace_root, &app_dir_abs)?;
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
/// The grain that should *parent* `grain_id` in the app tree: the
/// sibling that consumes it (requires it via `from:`, or is the target
/// of its `offer_to`), else the package's default/face grain. Returns
/// None for the default grain itself — it's the root.
fn parent_grain_of(
    manifest: &crate::manifest::Manifest,
    grain_id: &str,
    default_grain: &str,
) -> Option<String> {
    use crate::manifest::Requirement;
    if grain_id == default_grain {
        return None;
    }
    // A sibling whose `requires.<x>.from` points at this grain consumes it.
    for h in &manifest.grains {
        for req in h.requires.values() {
            if let Requirement::Interface { from: Some(f), .. } = req {
                if f == grain_id {
                    return Some(h.id.clone());
                }
            }
        }
    }
    // Or this grain auto-offers into a sibling (`offer_to`).
    if let Some(g) = manifest.grain(grain_id) {
        if let Some(target) = &g.offer_to {
            return Some(target.clone());
        }
    }
    // Otherwise nest directly under the face grain.
    Some(default_grain.to_string())
}

pub fn create_instance(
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

    // State template: a grain that opted in REQUIRES a sealed template
    // — instance creation clones it or fails loudly; there is no
    // cold-boot fallback (docs/grain-templates.md). The launch path
    // runs EnsureStateTemplates before getting here; this hard check
    // also covers the Spawn path, where a state_template grain spawned
    // before any launch fails with a clear error.
    if grain.state_template {
        if let Err(e) = crate::state_templates::clone_into_new_instance(
            db,
            &pkg.package_id,
            grain_id,
            &state_dir,
        ) {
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

/// One auto-started grain from a multi-grain package install.
pub struct LaunchedGrain {
    pub grain_id: String,
    pub instance: InstalledInstance,
}

/// Orchestrate the auto_start grains of a freshly-installed package:
///   1. create an instance for every `auto_start: true` grain,
///   2. enact `from:` sibling wiring (mint broker grants between the
///      just-created instances),
///   3. grant sibling-scoped Spawn caps to grains that require
///      spawn.v1.
///
/// Returns the launched instances; the caller starts them (the
/// supervisor's topological_order uses the grants from step 2 to
/// bring providers up before consumers). Template grains
/// (auto_start: false) are NOT touched — they come alive only via
/// the Spawn cap.
///
/// Single-grain (auto-promoted) packages flow through here too:
/// one auto_start grain, no siblings, no wiring — same result as
/// the old create_instance + start.
pub fn launch_auto_start_grains(
    db: &Db,
    broker: &darude_broker::Broker,
    pkg: &InstalledPackage,
    data_dir: &Path,
    owner_id: &str,
) -> Result<Vec<LaunchedGrain>> {
    use crate::manifest::Requirement;
    use std::collections::BTreeMap;

    // 1. Instance per auto_start grain. Record grain_id → instance_id
    //    so step 2 can resolve `from:` references.
    let mut launched: Vec<LaunchedGrain> = Vec::new();
    let mut instance_of: BTreeMap<String, String> = BTreeMap::new();
    for grain in pkg.manifest.auto_start_grains() {
        let display = crate::manifest::grain_display_name(&pkg.manifest, grain);
        let inst = create_instance(db, pkg, data_dir, Some(&display), &grain.id, None)?;
        let _ = crate::owners::set_owner(db, &inst.instance_id, owner_id);
        instance_of.insert(grain.id.clone(), inst.instance_id.clone());
        launched.push(LaunchedGrain {
            grain_id: grain.id.clone(),
            instance: inst,
        });
    }

    // 1b. Parent links: each grain's parent is the sibling that
    //     consumes it (via `from:` / `offer_to`), falling back to the
    //     package's default grain. The default grain stays a ROOT
    //     (parent NULL), so this launch is one tree the shell can show.
    let default_grain = pkg.manifest.default_grain_id().to_string();
    for grain in pkg.manifest.auto_start_grains() {
        let Some(parent_grain) = parent_grain_of(&pkg.manifest, &grain.id, &default_grain) else {
            continue; // the default grain — leave it a root
        };
        let (Some(child), Some(parent)) =
            (instance_of.get(&grain.id), instance_of.get(&parent_grain))
        else {
            continue; // parent grain not instantiated (e.g. a template)
        };
        let child = child.clone();
        let parent = parent.clone();
        db.with(|c| -> Result<()> {
            c.execute(
                "UPDATE app_instances SET parent_id = ?1 WHERE id = ?2",
                params![parent, child],
            )?;
            Ok(())
        })?;
    }

    // 2. Sibling wiring + spawn caps.
    for grain in pkg.manifest.auto_start_grains() {
        let my_instance = &instance_of[&grain.id];
        for (logical, req) in &grain.requires {
            let Requirement::Interface {
                interface,
                rights,
                from: Some(sibling),
            } = req
            else {
                continue;
            };
            let sib_instance = instance_of.get(sibling).ok_or_else(|| {
                anyhow!(
                    "grain `{}` requires.{logical} from `{sibling}`, which is not an \
                     auto_start grain in this package (templates can't satisfy \
                     install-time wiring)",
                    grain.id
                )
            })?;
            // Validate the sibling actually provides the interface.
            let sib_grain = pkg
                .manifest
                .grain(sibling)
                .ok_or_else(|| anyhow!("no grain `{sibling}` in manifest"))?;
            if !sib_grain.provides.iter().any(|p| &p.interface == interface) {
                return Err(anyhow!(
                    "grain `{sibling}` does not provide `{interface}` for `{}`.{logical}",
                    grain.id
                ));
            }
            broker.grant_capability(&darude_broker::GrantParams {
                subject_id: my_instance.clone(),
                object_id: sib_instance.clone(),
                rights: rights.clone(),
                // Platform-wired siblings, not a user delegation —
                // no parent in the sever chain. Revoking is per-edge.
                parent_id: None,
                logical: Some(logical.clone()),
                display_tag: Some("cluster-wire".into()),
                    offerer_username: None,
                    offer_label: None,
            })?;
        }
        // Spawn caps (sibling-scoped to this package).
        grant_spawn_caps(broker, my_instance, grain, &pkg.package_id)?;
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
            rights: rights.clone(),
            parent_id,
            logical: Some(logical.clone()),
            display_tag: None,
                    offerer_username: None,
                    offer_label: None,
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
            // Sibling-only allowlist. Wider scopes (cross-package)
            // are minted out-of-band, not from the manifest.
            rights: vec![format!("spawn:{own_package_id}")],
            parent_id: None,
            logical: Some(logical.clone()),
            display_tag: Some("platform:spawn".into()),
                    offerer_username: None,
                    offer_label: None,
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

    /// Build a throwaway workspace: ws/app/darude.app.yaml with the
    /// given runtime block, plus any extra files. Returns the
    /// workspace root (app dir is `<root>/app`).
    fn digest_fixture(runtime_yaml: &str, files: &[(&str, &str)]) -> PathBuf {
        let ws = std::env::temp_dir().join(format!("darude-digest-{}", Uuid::new_v4()));
        let app = ws.join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(
            app.join("darude.app.yaml"),
            format!("id: dig\nname: Dig\nversion: 0.0.0\n{runtime_yaml}"),
        )
        .unwrap();
        for (rel, content) in files {
            let p = ws.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, content).unwrap();
        }
        ws
    }

    /// The v2 digest covers the resolved binary: same manifest, swapped
    /// bits → different digest (the v1 hole this closes).
    #[test]
    fn package_digest_covers_workspace_binary() {
        let runtime = "runtime: { type: command, command: [\"{{workspace}}/bin/app\"] }\n";
        let ws = digest_fixture(runtime, &[("bin/app", "binary v1")]);
        let app = ws.join("app");
        let a = package_content_digest(&ws, &app).unwrap();
        assert!(a.starts_with("dckv2:"));
        // Identical bytes → identical digest.
        assert_eq!(a, package_content_digest(&ws, &app).unwrap());
        // Swap the binary, manifest unchanged → digest moves.
        std::fs::write(ws.join("bin/app"), "binary v2 (evil)").unwrap();
        assert_ne!(a, package_content_digest(&ws, &app).unwrap());
    }

    /// App-dir-relative argv elements (`./start.sh`, the bridge shape)
    /// are covered; absolute host paths (`/bin/bash`) are not hashed,
    /// so the digest is machine-independent.
    #[test]
    fn package_digest_covers_relative_entry_script() {
        let runtime = "runtime: { type: command, command: [/bin/bash, ./start.sh] }\n";
        let ws = digest_fixture(runtime, &[("app/start.sh", "echo v1")]);
        let app = ws.join("app");
        let a = package_content_digest(&ws, &app).unwrap();
        std::fs::write(app.join("start.sh"), "echo v2").unwrap();
        assert_ne!(a, package_content_digest(&ws, &app).unwrap());
    }

    /// A declared `{{workspace}}` artifact that doesn't exist yet
    /// (bridges install before fetch.sh runs) digests as `missing`
    /// rather than failing install — and the digest changes when the
    /// artifact appears, so a grant can't predate the bits.
    #[test]
    fn package_digest_records_missing_declared_artifact() {
        let runtime = "runtime: { type: command, command: [\"{{workspace}}/bin/notyet\"] }\n";
        let ws = digest_fixture(runtime, &[]);
        let app = ws.join("app");
        let a = package_content_digest(&ws, &app).unwrap();
        std::fs::create_dir_all(ws.join("bin")).unwrap();
        std::fs::write(ws.join("bin/notyet"), "fetched").unwrap();
        assert_ne!(a, package_content_digest(&ws, &app).unwrap());
    }

    /// Compose grains: the compose file is the covered artifact.
    #[test]
    fn package_digest_covers_compose_file() {
        let runtime = "runtime:\n  type: compose\n  file: ./docker-compose.yml\n  ingress: { service: web, port: 80 }\n";
        let ws = digest_fixture(runtime, &[("app/docker-compose.yml", "services: {}")]);
        let app = ws.join("app");
        let a = package_content_digest(&ws, &app).unwrap();
        std::fs::write(app.join("docker-compose.yml"), "services: { web: {} }").unwrap();
        assert_ne!(a, package_content_digest(&ws, &app).unwrap());
    }

    #[test]
    fn slugify_strips_punctuation() {
        assert_eq!(slugify_app_id("Basic.Chat!"), "basic-chat");
        assert_eq!(slugify_app_id("---"), "app");
        assert_eq!(slugify_app_id(""), "app");
    }

    /// Installing a multi-grain package creates one instance per
    /// auto_start grain and enacts `from:` sibling wiring as broker
    /// grants. Verifies the chat-stack shape: provider/enforcer/chat
    /// all instantiated, enforcer→provider and chat→enforcer grants
    /// minted with the right subject/object/interface.
    #[test]
    fn launch_auto_start_wires_siblings() {
        let tmp = std::env::temp_dir().join(format!("darude-cluster-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(
            tmp.join("darude.app.yaml"),
            r#"
id: chat-stack
name: Chat Stack
version: 0.0.0
default_grain: chat
grains:
  - id: provider
    auto_start: true
    runtime: { type: command, command: ["/bin/true"] }
    provides:
      - interface: llm.chat.v1
  - id: enforcer
    auto_start: true
    runtime: { type: command, command: ["/bin/true"] }
    provides:
      - interface: llm.chat.v1
    requires:
      llm: { interface: llm.chat.v1, from: provider }
  - id: chat
    auto_start: true
    runtime: { type: command, command: ["/bin/true"] }
    routes: [{ path: /, type: http }]
    requires:
      llm: { interface: llm.chat.v1, from: enforcer }
"#,
        )
        .unwrap();

        let db = Db::memory().unwrap();
        // owners::set_owner needs the users table to be sane; an
        // unknown owner id is fine — set_owner just records a row.
        let broker = darude_broker::Broker::new(db.clone()).unwrap();
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        // workspace_root = tmp so install_app's under-workspace
        // check passes (app dir IS the workspace root here).
        let pkg = install_app(&db, &tmp, &tmp).unwrap();
        assert_eq!(pkg.manifest.grains.len(), 3);

        let launched =
            launch_auto_start_grains(&db, &broker, &pkg, &data_dir, "owner-user").unwrap();
        assert_eq!(launched.len(), 3, "all three auto_start grains launched");

        // Map grain_id → instance_id for assertions.
        let inst_of = |gid: &str| -> String {
            launched
                .iter()
                .find(|l| l.grain_id == gid)
                .unwrap()
                .instance
                .instance_id
                .clone()
        };
        let provider_inst = inst_of("provider");
        let enforcer_inst = inst_of("enforcer");
        let chat_inst = inst_of("chat");

        // enforcer→provider grant exists with logical "llm".
        let enf_to_prov: i64 = db.with(|c| {
            c.query_row(
                "SELECT COUNT(*) FROM capabilities
                 WHERE subject_id = ?1 AND object_id = ?2
                   AND logical = 'llm'
                   AND display_tag = 'cluster-wire'",
                rusqlite::params![enforcer_inst, provider_inst],
                |r| r.get(0),
            )
            .unwrap()
        });
        assert_eq!(enf_to_prov, 1, "enforcer wired to provider");

        // chat→enforcer grant exists.
        let chat_to_enf: i64 = db.with(|c| {
            c.query_row(
                "SELECT COUNT(*) FROM capabilities
                 WHERE subject_id = ?1 AND object_id = ?2
                   AND logical = 'llm'",
                rusqlite::params![chat_inst, enforcer_inst],
                |r| r.get(0),
            )
            .unwrap()
        });
        assert_eq!(chat_to_enf, 1, "chat wired to enforcer");

        // No stray grant chat→provider (wiring is one hop each).
        let chat_to_prov: i64 = db.with(|c| {
            c.query_row(
                "SELECT COUNT(*) FROM capabilities
                 WHERE subject_id = ?1 AND object_id = ?2",
                rusqlite::params![chat_inst, provider_inst],
                |r| r.get(0),
            )
            .unwrap()
        });
        assert_eq!(chat_to_prov, 0, "no direct chat→provider edge");
    }

    /// A `from:` reference to a non-auto_start (template) grain is
    /// rejected — templates have no instance at install time, so
    /// they can't satisfy install-time wiring.
    #[test]
    fn launch_rejects_from_template_sibling() {
        let tmp = std::env::temp_dir().join(format!("darude-cluster-bad-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(
            tmp.join("darude.app.yaml"),
            r#"
id: bad
name: Bad
version: 0.0.0
default_grain: consumer
grains:
  - id: consumer
    auto_start: true
    runtime: { type: command, command: ["/bin/true"] }
    requires:
      llm: { interface: llm.chat.v1, from: template-provider }
  - id: template-provider
    runtime: { type: command, command: ["/bin/true"] }
    provides:
      - interface: llm.chat.v1
"#,
        )
        .unwrap();
        let db = Db::memory().unwrap();
        let broker = darude_broker::Broker::new(db.clone()).unwrap();
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let pkg = install_app(&db, &tmp, &tmp).unwrap();
        let err = match launch_auto_start_grains(&db, &broker, &pkg, &data_dir, "owner") {
            Ok(_) => panic!("from: template sibling should be rejected"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("not an auto_start grain"),
            "expected template-wiring rejection, got: {err}"
        );
    }
}
