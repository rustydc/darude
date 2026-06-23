// SpawnImpl — platform-side server for the spawn.v1 cap.
//
// A grain holding this cap can call spawn(package_id, interface,
// params) to instantiate a previously-installed package. The new
// instance is owned by the calling grain in the broker (parent_id
// chains through the spawner's grant, so revoking the spawner
// cascades to every instance spawned through it).
//
// Implementation strategy: spawn does
//   1. validate package_id + that the package advertises the
//      requested interface,
//   2. install::create_instance to register a new app_instance row,
//   3. supervisor.start_instance to spawn the bwrap subprocess,
//   4. wait for the provider to register the requested interface
//      (via the standard providers registry — same machinery the
//      handshake's eager resolve used to do),
//   5. mint a fresh broker grant subject=spawner → object=new
//      instance, parented to the spawner's authority cap,
//   6. wrap in a GenericCaretaker via mint_caretaker and return.
//
// The returned cap is identical in shape to any other handshake-
// or restore-time cap — same audit, sever, save() machinery
// applies uniformly.

use anyhow::Context;
use capnp::capability::Promise;
use capnp_rpc::pry;
use darude_broker::{Broker, Db, GrantParams};
use darude_wire::spawn_capnp::spawn;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use super::generic_caretaker::mint_caretaker;
use super::lazy_provider::{InstanceStarter, LazyProvider};
use super::session_pool::{PrincipalKey, SessionPool};

/// How long to wait for a freshly-spawned grain to register its
/// provided interface in the providers registry. Spawn waits
/// synchronously because the caller's contract is "you get a cap
/// you can use immediately"; falling back to lazy-resolve would
/// surprise callers whose first method should just work.
const SPAWN_READY_TIMEOUT: Duration = Duration::from_secs(20);

pub struct SpawnImpl {
    pub db: Db,
    pub broker: Arc<Broker>,
    pub sessions: Rc<SessionPool>,
    pub starter: Rc<dyn InstanceStarter>,
    pub data_dir: PathBuf,
    /// The grain that holds this Spawn cap. New instances are
    /// owned by this id in the broker's capabilities table.
    pub spawner_instance_id: String,
    /// Broker cap row id for the spawner's Spawn grant. Becomes
    /// parent_id on every grant minted by spawn() calls, so
    /// revoking this cap severs all descendants transitively.
    pub authority_cap_id: String,
    /// Package ids this cap is allowed to instantiate. Parsed from
    /// the grant's rights_json (`spawn:<package_id>` entries). The
    /// default-grant at install scopes this to the grain's own
    /// package (sibling-only); an empty list means "spawn nothing"
    /// — fail-safe, never fail-open.
    pub allow_packages: Vec<String>,
    pub session_id: String,
}

/// Parse the spawn allowlist out of a grant's rights_json. Rights
/// are a JSON array of opaque strings; spawn entries are
/// `spawn:<package_id>`. Anything else is ignored. A malformed
/// blob yields an empty allowlist (deny-all), never a panic.
pub fn parse_spawn_allowlist(rights_json: &str) -> Vec<String> {
    let Ok(rights) = serde_json::from_str::<Vec<String>>(rights_json) else {
        return Vec::new();
    };
    rights
        .into_iter()
        .filter_map(|r| r.strip_prefix("spawn:").map(|s| s.to_string()))
        .collect()
}

impl spawn::Server for SpawnImpl {
    fn spawn(
        &mut self,
        params: spawn::SpawnParams,
        mut results: spawn::SpawnResults,
    ) -> Promise<(), capnp::Error> {
        if self.broker.is_severed(&self.authority_cap_id) {
            return Promise::err(capnp::Error::failed(format!(
                "spawn: capability {} has been revoked",
                self.authority_cap_id
            )));
        }
        let p = pry!(params.get());
        let package_id = pry!(pry!(p.get_package_id()).to_str()).to_string();
        let interface = pry!(pry!(p.get_interface()).to_str()).to_string();
        let init_params = pry!(p.get_params()).to_vec();

        // Authorization: the requested package must be on this cap's
        // allowlist. Default-deny — an empty allowlist spawns
        // nothing. This is what keeps a Spawn cap from being a
        // spawn-anything cap.
        if !self.allow_packages.iter().any(|p| p == &package_id) {
            return Promise::err(capnp::Error::failed(format!(
                "spawn: cap not authorized to spawn package {package_id} \
                 (allowed: {:?})",
                self.allow_packages
            )));
        }

        let db = self.db.clone();
        let broker = self.broker.clone();
        let sessions = self.sessions.clone();
        let starter = self.starter.clone();
        let data_dir = self.data_dir.clone();
        let spawner_id = self.spawner_instance_id.clone();
        let authority_cap_id = self.authority_cap_id.clone();
        let session_id = self.session_id.clone();

        Promise::from_future(async move {
            do_spawn(
                db,
                broker,
                sessions,
                starter,
                data_dir,
                spawner_id,
                authority_cap_id,
                session_id,
                package_id,
                interface,
                init_params,
                &mut results,
            )
            .await
            .map_err(|e| capnp::Error::failed(format!("spawn: {e}")))
        })
    }
}

#[allow(clippy::too_many_arguments)]
async fn do_spawn(
    db: Db,
    broker: Arc<Broker>,
    sessions: Rc<SessionPool>,
    starter: Rc<dyn InstanceStarter>,
    data_dir: PathBuf,
    spawner_id: String,
    authority_cap_id: String,
    session_id: String,
    package_id: String,
    interface: String,
    init_params: Vec<u8>,
    results: &mut spawn::SpawnResults,
) -> anyhow::Result<()> {
    // 1. Look up the package + its manifest, then pick the grain
    //    template that advertises the requested interface. With
    //    multi-grain packages a single package can offer several
    //    interfaces from different grains; interface-based
    //    selection keeps the Spawn wire small (no grain_id param).
    //    Ambiguity (two grains providing the same interface) is an
    //    error — the caller would need grain-level addressing,
    //    which is a future Spawn schema bump.
    let pkg_manifest = crate::rpc::offer::read_manifest_for_package(&db, &package_id)
        .with_context(|| format!("package {package_id} not registered"))?;
    let matching: Vec<&crate::manifest::GrainConfig> = pkg_manifest
        .grains
        .iter()
        .filter(|g| g.provides.iter().any(|p| p.interface == interface))
        .collect();
    let grain = match matching.as_slice() {
        [g] => *g,
        [] => anyhow::bail!(
            "package {package_id} has no grain advertising interface {interface}"
        ),
        _ => anyhow::bail!(
            "package {package_id} has multiple grains advertising {interface}; \
             grain-level spawn addressing not yet supported"
        ),
    };
    let grain_id = grain.id.clone();

    // 2. Materialize a fresh app_instance row for that grain.
    let installed_pkg = crate::install::InstalledPackage {
        package_id: package_id.clone(),
        manifest: pkg_manifest.clone(),
        app_dir: std::path::PathBuf::new(), // create_instance only reads .manifest
        app_dir_rel: String::new(),
    };
    // The spawned subagent nests under its spawner in the app tree.
    let inst = crate::install::create_instance(
        &db,
        &installed_pkg,
        &data_dir,
        Some(&pkg_manifest.id),
        &grain_id,
        Some(&spawner_id),
    )
    .await
    .with_context(|| "create_instance")?;

    // 3. Optional grain-init payload. Written before spawn so the
    //    first child read sees it; grain reads $DARUDE_STATE_DIR/init.dat.
    if !init_params.is_empty() {
        std::fs::write(inst.state_dir.join("init.dat"), &init_params)
            .with_context(|| "write init.dat")?;
    }

    // 4. Kick the supervisor to spawn the bwrap process. Same
    //    code path the install handler uses.
    starter
        .ensure_running(&inst.instance_id)
        .await
        .with_context(|| format!("start_instance {}", inst.instance_id))?;

    // 5. Open the new grain's owner session so its `interface`
    //    provide is reachable (and warm) by the time spawn returns.
    //    Spawn's contract is "the returned cap is usable now"; we
    //    block on session bring-up rather than rely on lazy-resolve
    //    so the first method through the cap doesn't pay the
    //    handshake cost.
    let spawner_principal = PrincipalKey {
        username: spawner_id.clone(),
        display_name: String::new(),
    };
    let entry = sessions
        .get_or_open(&inst.instance_id, &spawner_principal, &[], &starter)
        .await
        .with_context(|| {
            format!(
                "spawned instance {} did not bring up its session listener",
                inst.instance_id
            )
        })?;
    if entry.get(&interface).is_none() {
        return Err(anyhow::anyhow!(
            "spawned instance {} did not provide {} on its owner session",
            inst.instance_id,
            interface
        ));
    }

    // 6. Record the ownership grant. parent_id = spawner's Spawn
    //    authority cap so transitive sever works: revoke the
    //    spawner's Spawn cap and every instance spawned through it
    //    becomes uncallable.
    let new_cap_id = broker.grant_capability(&GrantParams {
        subject_id: spawner_id.clone(),
        object_id: inst.instance_id.clone(),
        rights: vec![],
        parent_id: Some(authority_cap_id),
        logical: None,
        display_tag: Some(format!("spawn:{}", &package_id[..8.min(package_id.len())])),
        offerer_username: None,
        offer_label: None,
    })?;

    // 7. Build a caretaker pointing at the new instance's
    //    `interface` provider and return it. mint_caretaker
    //    wraps in the GenericCaretaker — same audit, sever,
    //    save() machinery as every other cap.
    let cap_row = darude_broker::CapabilityRow {
        id: new_cap_id,
        subject_id: spawner_id.clone(),
        object_id: inst.instance_id.clone(),
        rights_json: "[]".into(),
        parent_id: None,
        logical: None,
        display_tag: None,
        offerer_username: None,
        offer_label: None,
        created_at: 0,
        expires_at: None,
        revoked_at: None,
    };
    let lp = LazyProvider::direct(
        inst.instance_id.clone(),
        interface.clone(),
        starter.clone(),
        sessions.clone(),
        PrincipalKey {
            username: spawner_id.clone(),
            display_name: String::new(),
        },
        Vec::new(),
    );
    let hook = mint_caretaker(&broker, &cap_row, &interface, &spawner_id, &session_id, lp)
        .ok_or_else(|| anyhow::anyhow!("mint_caretaker returned None"))?;

    let mut r = results.get();
    r.reborrow().get_cap().set_as_capability(hook);
    r.set_instance_id(&inst.instance_id);
    Ok(())
}
