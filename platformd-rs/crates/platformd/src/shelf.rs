// The shelf — the user's "home" — as a PROJECTION of the capability
// lattice (docs/plan.md's shelf/factory milestone; schemas/shelf.capnp).
//
// A shelf is not a second source of truth. Its entries are derived:
//
//   * grain entries — every live capability the user holds over a live
//     instance (ownership and shares alike; the same query the shell's
//     instance list has always used). Sever the cap and the entry is
//     gone, transitively, with no shelf bookkeeping.
//   * factory entries — every visible package the launch policy lets
//     this user instantiate (published → any real user; restricted →
//     holders of a launch grant; admins always).
//
// The `shelf_entries` table (migration 0031) stores only presentation
// state — a label override, an explicit position, a hidden flag — keyed
// by (user, kind, ref). Deleting a row restores the derived defaults.
// No authority ever lives there, which is also why signup needs no
// shelf provisioning and existing users need no backfill: the shelf
// materializes from the lattice.
//
// Everything here is Send (Db + Broker only), callable from axum
// handlers directly; the capnp servers in rpc/shelf.rs call the same
// functions and add cap minting on top.

use anyhow::{anyhow, Result};
use darude_broker::{Broker, Db};
use rusqlite::params;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntryKind {
    Grain,
    Factory,
}

impl EntryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            EntryKind::Grain => "grain",
            EntryKind::Factory => "factory",
        }
    }
}

/// One shelf entry, fully derived + merged with any presentation row.
#[derive(Debug, Clone)]
pub struct ShelfEntryView {
    /// Stable entry id: `g:<instance_id>` / `f:<package_id>`. Derived,
    /// so listing never has to materialize rows just to name entries.
    pub entry_id: String,
    pub kind: EntryKind,
    pub ref_id: String,
    /// Label override if the user set one, else the derived name
    /// (instance name / manifest name).
    pub label: String,
    /// The package behind this entry (for grains: their package).
    pub app_id: String,
    /// The entry's callable interface: the grain's primary provided
    /// capnp interface (offer-cap rule: first non-accept_cap provide),
    /// or "factory.v1". None for HTTP-only grains.
    pub interface: Option<String>,
    pub route_host: Option<String>,
    /// Instance nesting (spawned subagents, cluster grains). Factories
    /// have none. Carried for the shell's forest rendering.
    pub parent_id: Option<String>,
    pub status: Option<String>,
    /// Grains: current owner. Lets the UI distinguish owned from shared.
    pub owner_id: Option<String>,
    pub position: i64,
    pub hidden: bool,
}

pub fn entry_id(kind: EntryKind, ref_id: &str) -> String {
    match kind {
        EntryKind::Grain => format!("g:{ref_id}"),
        EntryKind::Factory => format!("f:{ref_id}"),
    }
}

pub fn parse_entry_id(entry_id: &str) -> Result<(EntryKind, &str)> {
    if let Some(id) = entry_id.strip_prefix("g:") {
        return Ok((EntryKind::Grain, id));
    }
    if let Some(id) = entry_id.strip_prefix("f:") {
        return Ok((EntryKind::Factory, id));
    }
    Err(anyhow!("malformed shelf entry id {entry_id:?}"))
}

/// Whether `user` may instantiate `package_id` under the launch policy.
/// The single authorization rule, shared by the HTTP launch door, the
/// Factory.spawn cap, and the shelf's factory projection — published ⇒
/// any real (non-anonymous) user; restricted ⇒ holds a launch grant;
/// admins always.
pub fn may_launch_package(
    broker: &Broker,
    user: &crate::users::UserRow,
    package_id: &str,
) -> bool {
    if user.is_admin {
        return true;
    }
    let policy = broker
        .launch_policy(package_id)
        .unwrap_or_else(|_| "published".into());
    match policy.as_str() {
        "restricted" => broker.may_launch(&user.id, package_id).unwrap_or(false),
        _ => !user.is_anonymous,
    }
}

/// Presentation row, if any.
struct Meta {
    label: Option<String>,
    position: Option<i64>,
    hidden: bool,
}

fn meta_map(db: &Db, user_id: &str) -> Result<std::collections::HashMap<(EntryKind, String), Meta>> {
    db.with(|c| -> Result<_> {
        let mut stmt = c.prepare(
            "SELECT kind, ref_id, label, position, hidden FROM shelf_entries WHERE user_id = ?1",
        )?;
        let rows = stmt.query_map(params![user_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?;
        let mut m = std::collections::HashMap::new();
        for row in rows {
            let (kind, ref_id, label, position, hidden) = row?;
            let kind = match kind.as_str() {
                "grain" => EntryKind::Grain,
                _ => EntryKind::Factory,
            };
            m.insert((kind, ref_id), Meta { label, position, hidden: hidden != 0 });
        }
        Ok(m)
    })
}

/// The primary callable interface of an instance: the offer-cap rule
/// (first provide that isn't the accept_cap channel). None when the
/// grain provides nothing callable (HTTP-only apps).
fn primary_interface(grain: &crate::manifest::GrainConfig) -> Option<String> {
    grain
        .provides
        .iter()
        .map(|p| p.interface.clone())
        .find(|i| i != "accept_cap.v1")
}

/// Project the user's shelf out of the lattice. Returns ALL entries,
/// hidden included (callers filter; the shell needs hidden ones to
/// offer un-hide). Sorted by effective position: explicit positions
/// first (ascending), then unpinned entries in creation order —
/// grains before factories.
pub fn list_shelf(db: &Db, broker: &Broker, user: &crate::users::UserRow) -> Result<Vec<ShelfEntryView>> {
    let meta = meta_map(db, &user.id)?;
    let mut entries: Vec<ShelfEntryView> = Vec::new();

    // -- grain entries: live caps over live instances ------------------
    for instance_id in crate::owners::list_instances_for_user(broker, db, &user.id)? {
        let (name, package_id, grain_id, route_host, status, parent_id) = match db.with(|c| {
            c.query_row(
                "SELECT name, package_id, grain_id, route_host, status, parent_id
                 FROM app_instances WHERE id = ?1 AND deleted_at IS NULL",
                params![instance_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, Option<String>>(5)?,
                    ))
                },
            )
        }) {
            Ok(v) => v,
            Err(_) => continue, // raced a delete; projection just skips
        };
        let interface = crate::rpc::offer::read_manifest_for_instance(db, &instance_id)
            .ok()
            .and_then(|m| m.grain(&grain_id).map(|g| primary_interface(g)))
            .flatten();
        let m = meta.get(&(EntryKind::Grain, instance_id.clone()));
        entries.push(ShelfEntryView {
            entry_id: entry_id(EntryKind::Grain, &instance_id),
            kind: EntryKind::Grain,
            ref_id: instance_id.clone(),
            label: m
                .and_then(|m| m.label.clone())
                .unwrap_or(name),
            app_id: package_id,
            interface,
            route_host,
            parent_id,
            status: Some(status),
            owner_id: crate::owners::get_owner(db, &instance_id)?,
            position: m.and_then(|m| m.position).unwrap_or(i64::MAX),
            hidden: m.map(|m| m.hidden).unwrap_or(false),
        });
    }

    // -- factory entries: launchable, visible packages ------------------
    let packages: Vec<String> = db.with(|c| -> Result<_> {
        let mut stmt = c.prepare("SELECT id FROM app_packages ORDER BY created_at ASC")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    for package_id in packages {
        let Ok(manifest) = crate::rpc::offer::read_manifest_for_package(db, &package_id) else {
            continue;
        };
        if manifest.hidden || !may_launch_package(broker, user, &package_id) {
            continue;
        }
        let m = meta.get(&(EntryKind::Factory, package_id.clone()));
        entries.push(ShelfEntryView {
            entry_id: entry_id(EntryKind::Factory, &package_id),
            kind: EntryKind::Factory,
            ref_id: package_id.clone(),
            label: m.and_then(|m| m.label.clone()).unwrap_or(manifest.name),
            app_id: package_id,
            interface: Some("factory.v1".into()),
            route_host: None,
            parent_id: None,
            status: None,
            owner_id: None,
            position: m.and_then(|m| m.position).unwrap_or(i64::MAX),
            hidden: m.map(|m| m.hidden).unwrap_or(false),
        });
    }

    // Stable sort: pinned positions first, then original (grains-then-
    // factories, each in creation order) for the unpinned tail.
    entries.sort_by_key(|e| e.position);
    Ok(entries)
}

/// Upsert presentation state for one entry. `label: Some(None)` clears
/// the override; `None` leaves it untouched (same for `hidden`).
pub fn set_entry(
    db: &Db,
    user_id: &str,
    kind: EntryKind,
    ref_id: &str,
    label: Option<Option<String>>,
    hidden: Option<bool>,
) -> Result<()> {
    let now = now_millis();
    db.with(|c| -> Result<()> {
        c.execute(
            "INSERT INTO shelf_entries (user_id, kind, ref_id, label, position, hidden, updated_at)
             VALUES (?1, ?2, ?3, NULL, NULL, 0, ?4)
             ON CONFLICT(user_id, kind, ref_id) DO NOTHING",
            params![user_id, kind.as_str(), ref_id, now],
        )?;
        if let Some(label) = &label {
            c.execute(
                "UPDATE shelf_entries SET label = ?4, updated_at = ?5
                 WHERE user_id = ?1 AND kind = ?2 AND ref_id = ?3",
                params![user_id, kind.as_str(), ref_id, label, now],
            )?;
        }
        if let Some(hidden) = hidden {
            c.execute(
                "UPDATE shelf_entries SET hidden = ?4, updated_at = ?5
                 WHERE user_id = ?1 AND kind = ?2 AND ref_id = ?3",
                params![user_id, kind.as_str(), ref_id, hidden as i64, now],
            )?;
        }
        Ok(())
    })
}

/// Persist an explicit order. Entry ids not in `order` keep their
/// derived tail position (i64::MAX ⇒ after everything pinned).
pub fn reorder(db: &Db, user_id: &str, order: &[String]) -> Result<()> {
    let now = now_millis();
    db.with(|c| -> Result<()> {
        for (pos, eid) in order.iter().enumerate() {
            let (kind, ref_id) = parse_entry_id(eid)?;
            c.execute(
                "INSERT INTO shelf_entries (user_id, kind, ref_id, label, position, hidden, updated_at)
                 VALUES (?1, ?2, ?3, NULL, ?4, 0, ?5)
                 ON CONFLICT(user_id, kind, ref_id)
                 DO UPDATE SET position = ?4, updated_at = ?5",
                params![user_id, kind.as_str(), ref_id, pos as i64, now],
            )?;
        }
        Ok(())
    })
}

// -- Factory.spawn core -------------------------------------------------
//
// The one launch pipeline. `POST /api/apps/:id/launch` and the capnp
// `factory.v1` spawn() both come through here, so the launch policy,
// the ownership grant, the sibling wiring, and the auto-offers cannot
// drift between the shell door and the capability door.

/// A spawn refusal with an HTTP-ish status. The axum handler maps
/// `status` straight onto a response code; the capnp server folds
/// everything into a call error string.
#[derive(Debug)]
pub struct SpawnError {
    pub status: u16,
    pub msg: String,
}

impl SpawnError {
    fn bad(msg: impl Into<String>) -> Self {
        Self { status: 400, msg: msg.into() }
    }
}

impl std::fmt::Display for SpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.msg)
    }
}

/// Instantiate `package_id` for `user`: policy check, instance
/// creation + ownership (owner = the user, parented to their root
/// cap), `from:` cluster wiring, ad-hoc requires bindings, process
/// start, and launch-time auto-offers. Returns the launched grains.
#[allow(clippy::too_many_arguments)]
pub async fn spawn_from_package(
    db: &Db,
    broker: &std::sync::Arc<Broker>,
    data_dir: &std::path::Path,
    supervisor_tx: Option<&tokio::sync::mpsc::UnboundedSender<crate::state::SupervisorCmd>>,
    user: &crate::users::UserRow,
    package_id: &str,
    display_name: Option<&str>,
    bindings: &std::collections::BTreeMap<String, String>,
    // init_config: first-run config (Factory.spawn's initialConfig),
    // written as JSON to the default grain's `init.dat` before it
    // boots — the same convention as spawn.v1's params payload. May
    // carry secrets: it goes to the grain's private state and nowhere
    // else (never the control plane, never audit).
    init_config: Option<serde_json::Value>,
) -> Result<Vec<crate::install::LaunchedGrain>, SpawnError> {
    use crate::manifest::Requirement;

    if !may_launch_package(broker, user, package_id) {
        return Err(SpawnError { status: 403, msg: "not authorized to launch this app".into() });
    }
    let manifest = crate::rpc::offer::read_manifest_for_package(db, package_id)
        .map_err(|e| SpawnError { status: 404, msg: e.to_string() })?;
    // app_dir resolves the package's on-disk artifacts (a grain's sealed
    // `template/` directory) that create_instance clones from.
    let app_dir = crate::install::app_dir_for_package(db, package_id).unwrap_or_default();
    let pkg = crate::install::InstalledPackage {
        package_id: package_id.to_string(),
        manifest: manifest.clone(),
        app_dir,
        app_dir_rel: String::new(),
    };

    // Launch all auto_start grains + from: wiring + sibling-scoped
    // spawn caps. Owner = caller.
    let launched =
        crate::install::launch_auto_start_grains(db, broker, &pkg, data_dir, &user.id)
            .await
            // `{e:#}` keeps the anyhow context chain — the root cause,
            // not just the outermost wrapper.
            .map_err(|e| SpawnError { status: 500, msg: format!("{e:#}") })?;
    if launched.is_empty() {
        return Err(SpawnError::bad(
            "package has no auto_start grains to launch (library package)",
        ));
    }

    if launched.len() == 1 {
        // Single-grain legacy path: ad-hoc requires bindings for the
        // grain's unbound (no-from:) interface requires.
        let only = &launched[0];
        // Honor the caller-supplied display name. Multi-grain packages
        // skip this — a single name across a cluster would be
        // ambiguous. The DB write lands before the StartInstance below,
        // so the supervisor reads the chosen name for the snapshot.
        if let Some(name) = display_name.map(str::trim).filter(|s| !s.is_empty()) {
            if let Err(e) = crate::install::rename_instance(db, &only.instance.instance_id, name) {
                tracing::warn!("rename launched instance {}: {e}", only.instance.instance_id);
            }
        }
        let grain = manifest.grain(&only.grain_id).expect("launched grain is in manifest");
        for (logical, req) in &grain.requires {
            // `many:` slots are legitimately empty at launch (bound
            // later via powerbox); only singular requires must arrive
            // bound. Platform-synthesized interfaces are granted by the
            // platform itself at launch, never bound by the caller.
            if let Requirement::Interface { interface, from, many: false, .. } = req {
                if !crate::rpc::is_platform_synth(interface)
                    && from.is_empty()
                    && !bindings.contains_key(logical)
                {
                    return Err(SpawnError::bad(format!(
                        "requires.{logical} unbound; pass it in requiresBindings"
                    )));
                }
            }
        }
        // Auth on bindings: caller must have access to every grain
        // they bind into (owner OR share-grantee).
        if !user.is_admin {
            for (logical, grain_id) in bindings {
                let has = crate::owners::check_app_access(broker, db, &user.id, grain_id)
                    .ok()
                    .flatten()
                    .is_some();
                if !has {
                    return Err(SpawnError {
                        status: 403,
                        msg: format!("no access to grain bound at requires.{logical}"),
                    });
                }
            }
        }
        crate::install::grant_bindings(
            db,
            broker,
            &only.instance.instance_id,
            &manifest,
            bindings,
            Some(&user.id),
        )
        .map_err(|e| SpawnError::bad(e.to_string()))?;
    } else if !bindings.is_empty() {
        // Multi-grain packages wire their grains via `from:`; ad-hoc
        // bindings would be ambiguous (which grain?).
        return Err(SpawnError::bad(
            "this package auto-wires its grains; requiresBindings not accepted",
        ));
    }

    // First-run config lands in the user-facing grain's private state
    // BEFORE its process exists, so the first boot reads it (grain
    // convention: $DARUDE_STATE_DIR/init.dat).
    if let Some(cfg) = &init_config {
        let target = launched
            .iter()
            .find(|l| l.grain_id == manifest.default_grain_id())
            .unwrap_or(&launched[0]);
        std::fs::write(
            target.instance.state_dir.join("init.dat"),
            serde_json::to_vec(cfg).unwrap_or_default(),
        )
        .map_err(|e| SpawnError { status: 500, msg: format!("write init.dat: {e}") })?;
    }

    // Start everything (topological order via the from: grants).
    if let Some(tx) = supervisor_tx {
        for lg in &launched {
            let _ = tx.send(crate::state::SupervisorCmd::StartInstance(
                lg.instance.instance_id.clone(),
            ));
        }
    }

    // Launch-time auto-offers: any grain with `offer_to:` has its
    // primary interface introduced into the named sibling's
    // accept_cap.v1 (or typed many: slot), so a bundled agent comes up
    // with its tool caps already stashed. Same machinery as the
    // user-driven powerbox; OfferCap waits for target readiness.
    if let Some(tx) = supervisor_tx {
        let inst_of = |gid: &str| {
            launched.iter().find(|l| l.grain_id == gid).map(|l| l.instance.instance_id.clone())
        };
        for lg in &launched {
            let Some(grain) = manifest.grain(&lg.grain_id) else { continue };
            let Some(offer_to) = grain.offer_to.as_ref() else { continue };
            let target_grain = offer_to.grain();
            let Some(target_instance) = inst_of(target_grain) else {
                tracing::warn!(
                    grain = %lg.grain_id, target = %target_grain,
                    "offer_to names a grain that wasn't launched; skipping auto-offer"
                );
                continue;
            };
            let _ = tx.send(crate::state::SupervisorCmd::OfferCap {
                target: target_instance,
                source: lg.instance.instance_id.clone(),
                // None → offer_cap picks the source grain's first
                // non-acceptCap interface (the tool's interface).
                interface: None,
                // Object-form `offer_to: { grain, slot }` binds into
                // the sibling's `many:` requires slot; the bare form
                // pins the accept_cap.v1 channel (Some("") = explicit
                // tools route).
                slot: Some(offer_to.slot().unwrap_or("").to_string()),
                // Label with the grain id — the provider lowers the
                // label to the tool-name prefix.
                label: Some(lg.grain_id.clone()),
                // Platform-wired, like the from: cluster grants.
                parent_id: None,
                offerer_username: None,
                // None → the interface's full declared rights.
                rights: None,
                respond: {
                    let (tx_r, _rx_r) = tokio::sync::oneshot::channel();
                    tx_r
                },
            });
        }
    }

    Ok(launched)
}

fn now_millis() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use darude_broker::GrantParams;

    /// A db with one real installed package (visible), one hidden
    /// package, and helpers to add users/instances.
    struct Fx {
        db: Db,
        broker: Broker,
        pkg_id: String,
        _tmp: std::path::PathBuf,
    }

    fn fixture() -> Fx {
        let tmp = std::env::temp_dir().join(format!("darude-shelf-{}", uuid::Uuid::new_v4()));
        let app = tmp.join("basic-app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(
            app.join("darude.app.yaml"),
            r#"
id: shelf-test-app
name: Shelf Test App
version: 0.0.0
grains:
  - id: main
    auto_start: true
    runtime: { type: command, command: ["/bin/true"] }
    routes: [{ path: /, type: http }]
    provides:
      - interface: accept_cap.v1
      - interface: subagent.v1
"#,
        )
        .unwrap();
        let db = Db::memory().unwrap();
        let broker = Broker::new(db.clone()).unwrap();
        let pkg = crate::install::install_app(&db, &tmp, &app).unwrap();
        Fx { db, broker, pkg_id: pkg.package_id, _tmp: tmp }
    }

    fn user(fx: &Fx, handle: &str, admin: bool) -> crate::users::UserRow {
        crate::users::create_user(&fx.db, handle, handle, "hunter2hunter2", admin).unwrap()
    }

    fn launch(fx: &Fx, owner: &str) -> String {
        let pkg = crate::install::InstalledPackage {
            package_id: fx.pkg_id.clone(),
            manifest: crate::rpc::offer::read_manifest_for_package(&fx.db, &fx.pkg_id).unwrap(),
            app_dir: std::path::PathBuf::new(),
            app_dir_rel: String::new(),
        };
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let data = std::env::temp_dir().join(format!("darude-shelf-data-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&data).unwrap();
        let launched = rt
            .block_on(crate::install::launch_auto_start_grains(&fx.db, &fx.broker, &pkg, &data, owner))
            .unwrap();
        launched[0].instance.instance_id.clone()
    }

    #[test]
    fn shelf_projects_factories_and_grains() {
        let fx = fixture();
        let alice = user(&fx, "alice", false);
        // Before launching anything: one factory entry, no grains.
        let entries = list_shelf(&fx.db, &fx.broker, &alice).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind, EntryKind::Factory);
        assert_eq!(entries[0].entry_id, format!("f:{}", fx.pkg_id));
        assert_eq!(entries[0].label, "Shelf Test App");
        assert_eq!(entries[0].interface.as_deref(), Some("factory.v1"));

        // Launch: a grain entry appears, derived from the owner cap.
        let inst = launch(&fx, &alice.id);
        let entries = list_shelf(&fx.db, &fx.broker, &alice).unwrap();
        assert_eq!(entries.len(), 2);
        let g = entries.iter().find(|e| e.kind == EntryKind::Grain).unwrap();
        assert_eq!(g.ref_id, inst);
        assert_eq!(g.app_id, fx.pkg_id);
        assert_eq!(g.owner_id.as_deref(), Some(alice.id.as_str()));
        assert_eq!(g.interface.as_deref(), Some("subagent.v1"), "offer-cap rule: first non-accept_cap");
    }

    #[test]
    fn severing_the_access_cap_removes_the_entry() {
        let fx = fixture();
        let alice = user(&fx, "alice", false);
        let bob = user(&fx, "bob", false);
        let inst = launch(&fx, &alice.id);
        // Share to bob: his shelf gains the grain; severing loses it.
        let cap = fx
            .broker
            .grant_capability(&GrantParams {
                subject_id: bob.id.clone(),
                object_id: inst.clone(),
                rights: vec!["edit".into()],
                parent_id: None,
                logical: None,
                display_tag: None,
                offerer_username: None,
                offer_label: None,
            })
            .unwrap();
        let grains = |u: &crate::users::UserRow| {
            list_shelf(&fx.db, &fx.broker, u)
                .unwrap()
                .into_iter()
                .filter(|e| e.kind == EntryKind::Grain)
                .count()
        };
        assert_eq!(grains(&bob), 1);
        fx.broker.sever(&cap, "test").unwrap();
        assert_eq!(grains(&bob), 0, "no shelf bookkeeping: the lattice IS the shelf");
        assert_eq!(grains(&alice), 1, "owner unaffected");
    }

    #[test]
    fn launch_policy_gates_factory_entries() {
        let fx = fixture();
        let alice = user(&fx, "alice", false);
        let admin = user(&fx, "root", true);
        fx.broker.set_launch_policy(&fx.pkg_id, "restricted").unwrap();
        let factories = |u: &crate::users::UserRow| {
            list_shelf(&fx.db, &fx.broker, u)
                .unwrap()
                .into_iter()
                .filter(|e| e.kind == EntryKind::Factory)
                .count()
        };
        assert_eq!(factories(&alice), 0, "restricted package hides its factory");
        assert_eq!(factories(&admin), 1, "admins always see it");
        let root = crate::users::ensure_user_root_cap(&fx.db, &alice.id).unwrap();
        fx.broker.grant_launch(&alice.id, &fx.pkg_id, &root).unwrap();
        assert_eq!(factories(&alice), 1, "launch grant reveals the factory");
        assert!(may_launch_package(&fx.broker, &alice, &fx.pkg_id));
    }

    #[test]
    fn presentation_state_label_hide_reorder() {
        let fx = fixture();
        let alice = user(&fx, "alice", false);
        let inst = launch(&fx, &alice.id);
        let gid = entry_id(EntryKind::Grain, &inst);
        let fid = entry_id(EntryKind::Factory, &fx.pkg_id);

        set_entry(&fx.db, &alice.id, EntryKind::Grain, &inst, Some(Some("My Chat".into())), None)
            .unwrap();
        set_entry(&fx.db, &alice.id, EntryKind::Factory, &fx.pkg_id, None, Some(true)).unwrap();
        reorder(&fx.db, &alice.id, &[fid.clone(), gid.clone()]).unwrap();

        let entries = list_shelf(&fx.db, &fx.broker, &alice).unwrap();
        assert_eq!(entries[0].entry_id, fid);
        assert!(entries[0].hidden, "hidden rides the entry; callers filter");
        assert_eq!(entries[1].entry_id, gid);
        assert_eq!(entries[1].label, "My Chat");

        // Clearing the label restores the derived name.
        set_entry(&fx.db, &alice.id, EntryKind::Grain, &inst, Some(None), None).unwrap();
        let entries = list_shelf(&fx.db, &fx.broker, &alice).unwrap();
        assert_eq!(entries[1].label, "shelf-test-app", "instance display name");
    }

    #[test]
    fn anonymous_users_get_no_factories() {
        let fx = fixture();
        let anon = crate::users::create_anonymous_user(&fx.db).unwrap();
        let entries = list_shelf(&fx.db, &fx.broker, &anon).unwrap();
        assert!(
            entries.iter().all(|e| e.kind != EntryKind::Factory),
            "published ⇒ real users only; share-link redeemers see only shared grains"
        );
    }

    #[test]
    fn entry_id_roundtrip() {
        let (k, r) = parse_entry_id("g:abc").unwrap();
        assert_eq!((k, r), (EntryKind::Grain, "abc"));
        let (k, r) = parse_entry_id("f:pkg").unwrap();
        assert_eq!((k, r), (EntryKind::Factory, "pkg"));
        assert!(parse_entry_id("x:huh").is_err());
    }
}
