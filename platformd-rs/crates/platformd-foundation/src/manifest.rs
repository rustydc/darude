// darude.app.yaml schema — direct port of packages/runtime/src/manifest.ts,
// extended for multi-grain packages.
//
// A package declares a list of `grains`, each its own sandboxed
// process with its own runtime/api/hooks/requires/routes/hibernate.
// `auto_start: true` grains are instantiated at install; the rest are
// templates, only brought to life via the Spawn cap. Intra-package
// wiring uses `requires: { x: { interface: ..., from: <sibling-id> } }`.
//
// Backward compat: a "flat" manifest (top-level runtime/api/etc,
// no `grains:` list) is auto-promoted to a single grain with id
// "main" and auto_start: true. (The pre-`api:` `provides:` shape is
// NOT accepted — it fails with a pointer at the new fields; all
// manifests are in-repo, swept in one commit.)

use anyhow::{anyhow, Result};
use serde::Deserialize;
use serde_yaml::Value as Yaml;
use std::collections::BTreeMap;

/// The synthesized grain id for auto-promoted flat manifests. Also
/// the default grain_id on legacy app_instances rows (migration
/// 0010 backfills 'main').
pub const DEFAULT_GRAIN_ID: &str = "main";

/// Linux capabilities a package may declare in `caps:` without an admin grant.
/// Restricted to the privilege-drop essentials a grain needs to run a bundled
/// daemon as a non-root uid (e.g. miniflux's PostgreSQL) — all contained within
/// the gVisor sandbox boundary. CAP_KILL is in the same class: kill(2) cannot
/// reach outside the grain's own pid namespace on either tier, and a launcher
/// that supervises a uid-dropping child (mealie's gosu to uid 911) needs it
/// for its liveness probe / TERM forwarding — an all-caps docker root has it
/// implicitly, a minimal-caps grain must declare it. Broader caps
/// (CAP_SYS_ADMIN, CAP_NET_ADMIN, CAP_DAC_OVERRIDE, …) would widen the
/// sentry's attack surface and become real host power on the host-kernel
/// tier, so they are NOT self-service.
pub const SELF_SERVICE_CAPS: &[&str] =
    &["CAP_SETUID", "CAP_SETGID", "CAP_CHOWN", "CAP_SETPCAP", "CAP_KILL"];

#[derive(Debug, Clone)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub version: String,
    /// Hidden packages are building blocks (the provider/enforcer/
    /// chat/tool grains bundled into a larger package) — installed and
    /// launchable via the API for tests, but filtered out of the
    /// shell's Apps tab so users only see top-level launchable apps.
    pub hidden: bool,
    /// App icon: a path RELATIVE TO THE APP DIR (png/svg/jpeg/webp/ico,
    /// e.g. `icon.svg` or `dist/x/static/icon.png` for fetched assets).
    /// Served by the shell at /api/apps/:pkg/icon and
    /// /api/instances/:id/icon, and used as the grain's /favicon.ico
    /// fallback when the grain itself doesn't serve one. Optional — an
    /// absent or missing file falls back to a generated letter tile, so
    /// every app has SOMETHING in the catalog.
    pub icon: Option<String>,
    pub grains: Vec<GrainConfig>,
    /// The user-facing "default" grain — the one the shell opens when an
    /// app row is clicked. Required for multi-grain packages (validated
    /// at parse); for a flat/single-grain package it's the only grain.
    /// NOT the same as `primary_grain()` (which is the first auto_start
    /// grain — typically a provider, not the user-facing surface).
    pub default_grain: String,
    /// First-run configuration fields the launcher is prompted for
    /// (`Factory.describe().configSchema`, docs/user-keys.md). Each
    /// entry becomes a form field; the launcher's answers ride
    /// `Factory.spawn().initialConfig` → the default grain's private
    /// `init.dat` (JSON) before boot. `secret: true` fields are
    /// redacted from audit and rendered as password inputs — this is
    /// the "paste your OpenAI key" hook. Empty for apps with no
    /// first-run config.
    pub config: Vec<ConfigField>,
}

/// One first-run config field (manifest `config:` entry).
#[derive(Debug, Clone, Deserialize)]
pub struct ConfigField {
    pub key: String,
    /// Human label for the form field; falls back to `key`.
    #[serde(default)]
    pub label: Option<String>,
    /// Password-style input; redacted from audit. Default false.
    #[serde(default)]
    pub secret: bool,
}

/// One sandboxed process template within a package.
#[derive(Debug, Clone)]
pub struct GrainConfig {
    pub id: String,
    /// Human-facing label for this grain's instance, shown in the
    /// shell's instances list (e.g. "Agent (search)"). None falls
    /// back to the package id. Lets a multi-grain package give each
    /// grain a distinct name instead of all sharing the package id.
    pub name: Option<String>,
    /// Instantiated + started at install time. Templates
    /// (auto_start: false) are only created via the Spawn cap.
    pub auto_start: bool,
    pub runtime: RuntimeSpec,
    pub routes: Vec<HttpRoute>,
    /// THE interface an offer of this grain delivers — the grain's one
    /// peer-facing API (`api:` in the manifest). Scalar by design: one
    /// offerable interface per grain is doctrine (a grain wanting two
    /// splits into two grains — independent grant, sever, and audit
    /// per surface). None = not offerable (plumbing- or UI-only).
    pub api: Option<String>,
    /// Platform mechanisms this grain exports (see `Hooks`).
    pub hooks: Hooks,
    pub requires: BTreeMap<String, Requirement>,
    /// The grain's authority vocabulary — the ONE list of rights the
    /// share dialog offers, that flows to `ctx.rights` at the handshake
    /// and to `X-Darude-Permissions` for HTTP grains, and that the
    /// offer/slot path attenuates against. Rights are a property of the
    /// grain (the unit of ownership and sharing), not of an individual
    /// provided interface. Excludes `owner` — that's the ownership
    /// relation, conferred by ownership, not a declared or shared right
    /// (see `grain_declared_roles` / `grain_owner_roles`). Parsed from
    /// the manifest key `rights:`.
    pub rights: Vec<String>,
    pub hibernate: Option<HibernatePolicy>,
    /// Absolute path of this grain's PWA service-worker script
    /// (manifest `service_worker:`), or None. Browsers issue SW script
    /// fetches with NO cookies, so the grain-host proxy's cookie gate
    /// would 302 them and registration dies ("script resource is behind
    /// a redirect"). Declaring the path opts that ONE exact GET into
    /// anonymous proxying: the script is static app code, byte-identical
    /// across instances, so nothing instance-private is exposed — every
    /// data fetch the page or SW makes still rides the grain cookie.
    pub service_worker: Option<String>,
    /// Launch-time auto-offer: the sibling grain into whose
    /// `accept_cap.v1` (or, with `slot:`, typed `many:` requires slot)
    /// this grain's primary interface is offered when the package
    /// launches. Same effect as the user picking this grain as a
    /// powerbox source and the sibling as target — but wired
    /// automatically so a bundled agent comes up with its tools
    /// already in hand. None = not auto-offered.
    pub offer_to: Option<OfferTo>,
    /// A pre-sealed state-template directory (path relative to the app dir),
    /// or None. When set, instance creation clones this directory into the new
    /// grain's state dir instead of cold-booting (docs/grain-templates.md): the
    /// expensive first-boot init (initdb, migration chains, doc/repo creation)
    /// is run ONCE at package-build time (`platformd build-state-template`) and
    /// the sealed result ships with the package. The runtime never builds a
    /// template — presence of this directory is the only signal.
    pub template: Option<String>,
    /// Extra Linux capabilities to grant the grain's process (OCI
    /// `bounding`/`effective`/`permitted`), on top of the default empty set.
    /// A grain that bundles a server which refuses to run as root (e.g.
    /// miniflux's PostgreSQL) declares `caps: [CAP_SETUID, CAP_SETGID]` so its
    /// start.sh can `setpriv` down to a non-root uid. Under gVisor the sandbox
    /// is the security boundary, so a capability here only lets the grain act
    /// within its own sandbox — it never widens the host blast radius. Empty by
    /// default (least privilege).
    pub caps: Vec<String>,
    /// Readiness budget in seconds (manifest `ready_secs:`; default 30). For
    /// grains whose FIRST boot legitimately outlives the default before their
    /// sockets appear — a migration chain, an initdb — and that don't (yet)
    /// ship a pre-sealed state template. Prefer a `template:` where possible
    /// (docs/grain-templates.md): it makes every boot fast instead of merely
    /// tolerated-slow. Template builds always get 180s regardless.
    pub ready_secs: Option<u64>,
}

impl Manifest {
    /// Resolve a grain by id.
    pub fn grain(&self, grain_id: &str) -> Option<&GrainConfig> {
        self.grains.iter().find(|g| g.id == grain_id)
    }

    /// The "primary" grain: the first auto_start grain, falling back
    /// to the first grain. Used by call sites that predate multi-
    /// grain and operate on "the app's grain" (e.g. powerbox offer
    /// reading the app's provided interfaces).
    pub fn primary_grain(&self) -> &GrainConfig {
        self.grains
            .iter()
            .find(|g| g.auto_start)
            .or_else(|| self.grains.first())
            .expect("manifest always has at least one grain")
    }

    pub fn auto_start_grains(&self) -> impl Iterator<Item = &GrainConfig> {
        self.grains.iter().filter(|g| g.auto_start)
    }

    /// The user-facing default grain id (see the field). Always a valid
    /// grain id — parse() validates it.
    pub fn default_grain_id(&self) -> &str {
        &self.default_grain
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct HibernatePolicy {
    /// Idle threshold in seconds. The supervisor checks every
    /// ~10s; actual hibernation lags by at most that interval.
    ///
    /// Hibernation is the platform default: a grain that declares no
    /// `hibernate:` block gets the platform-wide threshold
    /// (DARUDE_HIBERNATE_IDLE_SECS, 1 hour). Declare this only to
    /// override the default — shorter for something heavy, or an
    /// explicit `idle_secs: 0` for the rare grain that must stay
    /// resident.
    pub idle_secs: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum RuntimeSpec {
    Command {
        command: Vec<String>,
        #[serde(default)]
        binds: Vec<String>,
    },
    /// A docker-compose / podman-compose project run as a single
    /// grain. The platform's `compose-runner` binary is the actual
    /// process: it brings the project up (rootless), proxies
    /// http.sock to the `ingress` service, and tears the project
    /// down on SIGTERM. From darude's side it's one grain — one
    /// lifecycle, one HTTP face, one egress policy, one state dir
    /// (the compose volumes bind under it). Intra-project
    /// networking is compose's job, not the broker's.
    Compose {
        /// Compose file path, relative to the app dir.
        file: String,
        /// Which compose service + container port to expose as the
        /// grain's HTTP ingress.
        ingress: ComposeIngress,
        #[serde(default)]
        binds: Vec<String>,
    },
    /// A single OCI image run directly as one grain (never compose). The
    /// image *is* the rootfs — it carries its own `/usr` + toolchain — so
    /// nothing of the host filesystem is bound in (unlike a `Command`
    /// grain, which binds host `/usr`). This is the packaging shape for a
    /// heavy, self-contained app that needs its own environment (e.g. a
    /// coding agent with git + compilers + language servers baked in).
    /// Resolves to the direct-bundle runtime (`Runsc` under gVisor, the
    /// fail-safe default), never the compose path — see
    /// `docs/isolation-tiers.md`. A foreign app that serves HTTP on a TCP
    /// port (rather than binding `$DARUDE_HTTP_SOCKET` itself) declares that
    /// port in `port`; the platform runs the grain under a bridge that binds
    /// `$DARUDE_HTTP_SOCKET` and forwards to it (the ingress contract every
    /// grain meets, supplied for the image).
    Image {
        /// OCI image reference, **digest-pinned** (`repo@sha256:…`). The
        /// digest is the cache key, the integrity target (the staged image's
        /// manifest digest is verified against it, fail-closed), and the
        /// trust-class grant key — so it must be stable and forgery-resistant.
        image: String,
        /// Where the image bytes come from. A path **relative to the app dir**
        /// to a local OCI archive (`.tar` from
        /// `skopeo copy docker://… oci-archive:img.tar`) or an OCI layout dir.
        /// This is the preferred, egress-free source: the bytes ship with the
        /// app, the control plane makes no outbound connection. When omitted,
        /// the platform falls back to a registry pull of `image`, which is
        /// off by default (the control plane gaining ambient egress) and
        /// enabled with `DARUDE_ALLOW_REGISTRY_PULL=1`.
        #[serde(default)]
        archive: Option<String>,
        /// Entry argv to run inside the image. Required: the platform does
        /// not yet read the image config's CMD/Entrypoint, so the manifest
        /// states it explicitly.
        command: Vec<String>,
        #[serde(default)]
        binds: Vec<String>,
        /// TCP port the app serves HTTP on inside the image. When the grain
        /// declares http routes, the platform bridges `$DARUDE_HTTP_SOCKET`
        /// to `127.0.0.1:<port>`. Required iff the grain has http routes.
        #[serde(default)]
        port: Option<u16>,
    },
}

#[derive(Debug, Clone, Deserialize)]
pub struct ComposeIngress {
    pub service: String,
    pub port: u16,
}

impl RuntimeSpec {
    pub fn binds(&self) -> &[String] {
        match self {
            RuntimeSpec::Command { binds, .. } => binds,
            RuntimeSpec::Compose { binds, .. } => binds,
            RuntimeSpec::Image { binds, .. } => binds,
        }
    }

    /// The app's internal HTTP port for an `Image` grain, else `None`.
    pub fn image_port(&self) -> Option<u16> {
        match self {
            RuntimeSpec::Image { port, .. } => *port,
            _ => None,
        }
    }

    /// The OCI image reference for an `Image` grain, else `None`.
    pub fn image(&self) -> Option<&str> {
        match self {
            RuntimeSpec::Image { image, .. } => Some(image),
            _ => None,
        }
    }

    /// The local image-archive source (path relative to the app dir) for an
    /// `Image` grain, else `None`.
    pub fn image_archive(&self) -> Option<&str> {
        match self {
            RuntimeSpec::Image { archive, .. } => archive.as_deref(),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct HttpRoute {
    pub path: String,
    #[serde(rename = "type")]
    pub kind: String,
    /// Rights gate for the HTTP data plane (manifest `require:`; empty =
    /// any grant with route access, today's behavior). When set, the
    /// reverse proxy forwards a request only if the caller's grant carries
    /// one of these rights (or the `owner` marker). For an app whose web
    /// UI cannot enforce a read-only grant (unpatched wave/photoprism:
    /// the upstream ignores X-Darude-Permissions), this is the honest
    /// alternative to a silently-writable "read" share: a read grant
    /// keeps the app's cap surface — where the bridge DOES enforce the
    /// split — and is refused the UI it can't be held to.
    #[serde(default)]
    pub require: Vec<String>,
}

/// Wire interface behind `hooks.accept_caps` — the powerbox delivery
/// inlet. The platform owns this mapping; manifests never name it.
pub const ACCEPT_CAP_IFACE: &str = "accept_cap.v1";
/// Wire interface behind `hooks.restore` — the durable-cap
/// wake-rebuild hook (docs/durable-held-caps.md).
pub const RESTORABLE_IFACE: &str = "restorable.v1";

/// Platform mechanisms a grain exports for the PLATFORM to call —
/// never offered to peers, never in the powerbox. Declared as
/// semantic opt-ins ("what the app does"); the platform owns the
/// mapping to wire interfaces, so a future v2 of an inlet is a
/// platform change, not a 25-manifest sweep. Unknown keys are a hard
/// parse error (deny_unknown_fields): a typo'd hook must fail at
/// install, not silently not-export.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hooks {
    /// Exports `accept_cap.v1`: caps offered to this grain (powerbox,
    /// spawn-time stash grants, replay-on-ready) land in its stash.
    /// Makes the grain a valid offer target.
    #[serde(default)]
    pub accept_caps: bool,
    /// Exports `restorable.v1`: the platform can rebuild this grain's
    /// durable sub-objects on wake.
    #[serde(default)]
    pub restore: bool,
}

/// `offer_to:` destination. The bare-string form (`offer_to: chat`)
/// delivers into the sibling's `accept_cap.v1` as an OpaqueCap (a
/// tool, from an agent's point of view). The object form
/// (`offer_to: { grain: chat, slot: providers }`) binds into the
/// sibling's named `many:` requires slot instead — typed, not opaque.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum OfferTo {
    Grain(String),
    Slotted {
        grain: String,
        #[serde(default)]
        slot: Option<String>,
    },
}

impl OfferTo {
    pub fn grain(&self) -> &str {
        match self {
            OfferTo::Grain(g) => g,
            OfferTo::Slotted { grain, .. } => grain,
        }
    }
    pub fn slot(&self) -> Option<&str> {
        match self {
            OfferTo::Grain(_) => None,
            OfferTo::Slotted { slot, .. } => slot.as_deref(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Requirement {
    Interface {
        interface: String,
        rights: Vec<String>,
        /// Intra-package wiring: sibling grain ids whose matching
        /// `provides` satisfy this requirement. Resolved at install
        /// (auto_start grains) or spawn (templates) time by minting
        /// one broker grant per sibling. Empty = unbound; the user
        /// wires it via powerbox / admin. More than one entry needs
        /// `many: true`.
        from: Vec<String>,
        /// Multi-binding slot: 0..N caps of `interface` may be bound
        /// under this logical name (install-time `from:` list, ad-hoc
        /// bindings, or powerbox offers routed into the slot). The
        /// session handshake delivers every binding; the grain reads
        /// them with `SessionRequires::take_all`. Singular requires
        /// (`many: false`, the default) keep exactly-one semantics.
        many: bool,
    },
    Egress {
        enabled: bool,
        /// Host allowlist for outbound connections. Empty means "any
        /// host" (the legacy `egress: true` shape) — still funneled
        /// through the platform forward proxy, still audited, still
        /// SSRF-filtered, just not restricted to named hosts. A
        /// non-empty list restricts the grain to exactly these hosts
        /// (exact match, or a leading-dot / `*.` wildcard for
        /// subdomains). This is the manifest's `egress: [hosts]` form.
        allow: Vec<String>,
    },
}

// Serde shapes for the typed pass. `requires` is decoded separately
// (manually) because it's heterogeneous, so it's absent here.
#[derive(Deserialize)]
struct RawManifest {
    id: String,
    name: String,
    version: String,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    icon: Option<String>,
    runtime: Option<RuntimeSpec>,
    #[serde(default)]
    routes: Vec<HttpRoute>,
    #[serde(default)]
    api: Option<String>,
    #[serde(default)]
    hooks: Option<Hooks>,
    /// Legacy shape, kept only to reject it with a pointer at the new
    /// fields instead of a silent ignore.
    #[serde(default)]
    provides: Option<serde_yaml::Value>,
    #[serde(default)]
    rights: Vec<String>,
    hibernate: Option<HibernatePolicy>,
    #[serde(default)]
    service_worker: Option<String>,
    #[serde(default)]
    template: Option<String>,
    #[serde(default)]
    caps: Vec<String>,
    #[serde(default)]
    ready_secs: Option<u64>,
    grains: Option<Vec<RawGrain>>,
    #[serde(default)]
    default_grain: Option<String>,
    #[serde(default)]
    config: Vec<ConfigField>,
}

#[derive(Deserialize)]
struct RawGrain {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    auto_start: bool,
    runtime: RuntimeSpec,
    #[serde(default)]
    routes: Vec<HttpRoute>,
    #[serde(default)]
    api: Option<String>,
    #[serde(default)]
    hooks: Option<Hooks>,
    #[serde(default)]
    provides: Option<serde_yaml::Value>,
    #[serde(default)]
    rights: Vec<String>,
    hibernate: Option<HibernatePolicy>,
    #[serde(default)]
    service_worker: Option<String>,
    #[serde(default)]
    offer_to: Option<OfferTo>,
    #[serde(default)]
    template: Option<String>,
    #[serde(default)]
    caps: Vec<String>,
    #[serde(default)]
    ready_secs: Option<u64>,
}

/// Validate a grain's `api:` declaration (and reject the retired
/// `provides:` shape with a pointer at the replacement). The api is
/// the grain's ONE peer-facing interface; platform mechanisms are
/// `hooks:`, and naming their wire interfaces here is an error — the
/// platform owns that mapping.
/// `service_worker:` must be an absolute path — the proxy compares it
/// against the request path verbatim, so anything else could never
/// match (or, worse, a scheme-full URL would read as intent we don't
/// support).
fn validate_service_worker(grain_id: &str, sw: Option<String>) -> Result<Option<String>> {
    match sw {
        None => Ok(None),
        Some(p) if p.starts_with('/') && !p.contains("..") => Ok(Some(p)),
        Some(p) => Err(anyhow!(
            "manifest: grain `{grain_id}`: service_worker must be an absolute path (got `{p}`)"
        )),
    }
}

fn validate_api(
    grain_id: &str,
    legacy_provides: Option<&serde_yaml::Value>,
    api: Option<String>,
) -> Result<Option<String>> {
    if legacy_provides.is_some() {
        return Err(anyhow!(
            "manifest: grain `{grain_id}` uses `provides:` — that shape is gone. \
             Declare the grain's single offerable interface as `api: <interface>` \
             and platform mechanisms under `hooks:` (accept_caps: true / \
             restore: true)"
        ));
    }
    if let Some(a) = &api {
        if a.trim().is_empty() {
            return Err(anyhow!("manifest: grain `{grain_id}` has an empty `api:`"));
        }
        if a == ACCEPT_CAP_IFACE || a == RESTORABLE_IFACE {
            return Err(anyhow!(
                "manifest: grain `{grain_id}` declares `api: {a}` — that's a \
                 platform mechanism; opt in under `hooks:` instead"
            ));
        }
    }
    Ok(api)
}

pub fn parse(raw: &str) -> Result<Manifest> {
    let yaml: Yaml = serde_yaml::from_str(raw)?;
    let raw_m: RawManifest =
        serde_yaml::from_value(yaml.clone()).map_err(|e| anyhow!("manifest parse: {e}"))?;

    let grains = match &raw_m.grains {
        // Multi-grain: decode each grain's requires from the YAML
        // by id, attach to the typed grain config.
        Some(raw_grains) => {
            let grains_yaml = yaml
                .get("grains")
                .and_then(|g| g.as_sequence())
                .ok_or_else(|| anyhow!("manifest: grains not a sequence"))?;
            let mut out = Vec::with_capacity(raw_grains.len());
            for (i, rg) in raw_grains.iter().enumerate() {
                let grain_yaml = grains_yaml
                    .get(i)
                    .ok_or_else(|| anyhow!("manifest: grain index {i} missing"))?;
                let requires = decode_requires(grain_yaml.get("requires"))?;
                let api = validate_api(&rg.id, rg.provides.as_ref(), rg.api.clone())?;
                out.push(GrainConfig {
                    id: rg.id.clone(),
                    name: rg.name.clone(),
                    auto_start: rg.auto_start,
                    runtime: rg.runtime.clone(),
                    routes: rg.routes.clone(),
                    api,
                    hooks: rg.hooks.clone().unwrap_or_default(),
                    requires,
                    rights: rg.rights.clone(),
                    hibernate: rg.hibernate.clone(),
                    service_worker: validate_service_worker(&rg.id, rg.service_worker.clone())?,
                    offer_to: rg.offer_to.clone(),
                    template: rg.template.clone(),
                    caps: rg.caps.clone(),
                    ready_secs: rg.ready_secs,
                });
            }
            if out.is_empty() {
                return Err(anyhow!("manifest: grains list is empty"));
            }
            // Enforce unique grain ids — the Spawn allowlist and
            // wiring key off them.
            for (i, g) in out.iter().enumerate() {
                if out[..i].iter().any(|h| h.id == g.id) {
                    return Err(anyhow!("manifest: duplicate grain id `{}`", g.id));
                }
            }
            out
        }
        // Flat: auto-promote to a single auto_start grain.
        None => {
            let runtime = raw_m
                .runtime
                .clone()
                .ok_or_else(|| anyhow!("manifest: flat manifest needs a `runtime`"))?;
            let requires = decode_requires(yaml.get("requires"))?;
            let api = validate_api(&raw_m.id, raw_m.provides.as_ref(), raw_m.api.clone())?;
            vec![GrainConfig {
                id: DEFAULT_GRAIN_ID.to_string(),
                name: None,
                auto_start: true,
                runtime,
                routes: raw_m.routes.clone(),
                api,
                hooks: raw_m.hooks.clone().unwrap_or_default(),
                requires,
                rights: raw_m.rights.clone(),
                hibernate: raw_m.hibernate.clone(),
                service_worker: validate_service_worker(DEFAULT_GRAIN_ID, raw_m.service_worker.clone())?,
                offer_to: None,
                template: raw_m.template.clone(),
                caps: raw_m.caps.clone(),
                ready_secs: raw_m.ready_secs,
            }]
        }
    };

    // Reject any self-declared capability outside the safe, self-service set.
    // A manifest may take the privilege-drop essentials (to run a bundled
    // daemon as a non-root uid — all contained within the gVisor sandbox), but
    // NOT broader caps like CAP_SYS_ADMIN/NET_ADMIN/DAC_OVERRIDE: those widen
    // the sentry's attack surface and become real host power on the host-kernel
    // tier, so they must not be grantable by the package author alone. (A
    // future digest-pinned admin grant can extend this, mirroring the isolation
    // tier — see docs/isolation-tiers.md.)
    for g in &grains {
        for cap in &g.caps {
            if !SELF_SERVICE_CAPS.contains(&cap.as_str()) {
                return Err(anyhow!(
                    "manifest: grain `{}` requests capability `{}`, which is not \
                     self-service. Allowed without an admin grant: {}.",
                    g.id,
                    cap,
                    SELF_SERVICE_CAPS.join(", ")
                ));
            }
        }
    }

    // Resolve the user-facing default grain. Multi-grain packages MUST
    // declare `default_grain:` (the first auto_start grain is usually a
    // provider, the wrong thing to open); single-grain packages default
    // to their one grain.
    let default_grain = match (&raw_m.default_grain, grains.len()) {
        (Some(id), _) => {
            if !grains.iter().any(|g| &g.id == id) {
                return Err(anyhow!("manifest: default_grain `{id}` is not a declared grain"));
            }
            id.clone()
        }
        (None, 1) => grains[0].id.clone(),
        (None, _) => {
            return Err(anyhow!(
                "manifest: multi-grain package `{}` must declare `default_grain:` \
                 (the grain the shell opens when the app is clicked)",
                raw_m.id
            ));
        }
    };

    Ok(Manifest {
        id: raw_m.id,
        name: raw_m.name,
        version: raw_m.version,
        hidden: raw_m.hidden,
        icon: raw_m.icon,
        grains,
        default_grain,
        config: raw_m.config,
    })
}

/// Decode the heterogeneous `requires` mapping. Same logic as the
/// pre-multigrain manual pass, now reusable per-grain.
fn decode_requires(requires_yaml: Option<&Yaml>) -> Result<BTreeMap<String, Requirement>> {
    let mut out = BTreeMap::new();
    let Some(Yaml::Mapping(map)) = requires_yaml else {
        return Ok(out);
    };
    for (k, v) in map {
        let logical = k
            .as_str()
            .ok_or_else(|| anyhow!("manifest: requires key not a string"))?
            .to_string();
        let entry = v
            .as_mapping()
            .ok_or_else(|| anyhow!("manifest: requires.{logical} not a map"))?;
        if logical == "net" || entry.iter().any(|(k, _)| k.as_str() == Some("egress")) {
            // `egress` accepts two shapes:
            //   egress: true            → any host (still proxied/audited)
            //   egress: [a.com, b.com]  → restricted to these hosts
            // A bool false (or absence) means no egress.
            let egress_val = entry.get(Yaml::String("egress".into()));
            let (enabled, allow) = match egress_val {
                Some(Yaml::Sequence(seq)) => {
                    let hosts: Vec<String> = seq
                        .iter()
                        .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty())
                        .collect();
                    // An explicit empty list is "egress declared but no
                    // hosts" — treat as disabled rather than any-host, so
                    // `egress: []` can't silently mean "everywhere".
                    (!hosts.is_empty(), hosts)
                }
                Some(v) => (v.as_bool().unwrap_or(false), Vec::new()),
                None => (false, Vec::new()),
            };
            out.insert(logical, Requirement::Egress { enabled, allow });
        } else if let Some(Yaml::String(iface)) = entry.get(Yaml::String("interface".into())) {
            let rights = entry
                .get(Yaml::String("rights".into()))
                .and_then(|v| v.as_sequence())
                .map(|s| {
                    s.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            // `from` accepts a bare string (the original singular
            // shape) or a list of sibling grain ids (needs `many`).
            let from: Vec<String> = match entry.get(Yaml::String("from".into())) {
                Some(Yaml::String(s)) => vec![s.clone()],
                Some(Yaml::Sequence(seq)) => seq
                    .iter()
                    .map(|x| {
                        x.as_str().map(|s| s.to_string()).ok_or_else(|| {
                            anyhow!("manifest: requires.{logical}.from entries must be strings")
                        })
                    })
                    .collect::<Result<_>>()?,
                Some(_) => {
                    return Err(anyhow!(
                        "manifest: requires.{logical}.from must be a grain id or a list of them"
                    ))
                }
                None => Vec::new(),
            };
            let many = entry
                .get(Yaml::String("many".into()))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if from.len() > 1 && !many {
                return Err(anyhow!(
                    "manifest: requires.{logical} has {} `from` entries but is a \
                     single-binding require; add `many: true`",
                    from.len()
                ));
            }
            // The platform-synthesized interfaces are singletons by
            // construction — a multi-binding slot of them is meaningless.
            if many
                && matches!(
                    iface.as_str(),
                    "spawn.v1" | "schedule.v1" | "saver.v1" | "deliver.v1"
                )
            {
                return Err(anyhow!(
                    "manifest: requires.{logical}: `many: true` is not supported for \
                     platform interface {iface}"
                ));
            }
            out.insert(
                logical,
                Requirement::Interface {
                    interface: iface.clone(),
                    rights,
                    from,
                    many,
                },
            );
        } else {
            return Err(anyhow!("manifest: requires.{logical} unrecognized"));
        }
    }
    Ok(out)
}

// ── Per-grain helpers ────────────────────────────────────────────
// These used to take &Manifest (one grain implicit). Now they take
// &GrainConfig; callers resolve the grain first (by instance grain_id
// in the supervisor, or via manifest.primary_grain() elsewhere).

pub fn grain_egress(g: &GrainConfig) -> bool {
    match g.requires.get("net") {
        Some(Requirement::Egress { enabled, .. }) => *enabled,
        _ => false,
    }
}

/// The grain's outbound host allowlist. Empty means "any host" (the
/// legacy `egress: true` shape); a non-empty list restricts the grain
/// to exactly those hosts at the platform forward proxy. Only
/// meaningful when `grain_egress` is true.
pub fn grain_egress_allow(g: &GrainConfig) -> Vec<String> {
    match g.requires.get("net") {
        Some(Requirement::Egress { allow, .. }) => allow.clone(),
        _ => Vec::new(),
    }
}

/// True iff the grain needs a capnp handshake (exports an api or a
/// hook, or requires an interface). Pure-HTTP grains get readiness
/// from http.sock.
pub fn grain_needs_rpc(g: &GrainConfig) -> bool {
    if g.api.is_some() || g.hooks.accept_caps || g.hooks.restore {
        return true;
    }
    g.requires
        .values()
        .any(|r| matches!(r, Requirement::Interface { .. }))
}

pub fn grain_has_http(g: &GrainConfig) -> bool {
    g.routes.iter().any(|r| r.kind == "http")
}

pub fn grain_command(g: &GrainConfig) -> Vec<String> {
    match &g.runtime {
        RuntimeSpec::Command { command, .. } => command.clone(),
        // Compose grains run the platform's compose-runner, which
        // orchestrates the project and bridges http.sock. The
        // {{workspace}} placeholder is substituted by the supervisor
        // (same as the Rust apps' command paths).
        RuntimeSpec::Compose { file, ingress, .. } => vec![
            "{{workspace}}/platformd-rs/target/release/compose-runner".to_string(),
            "--file".to_string(),
            file.clone(),
            "--ingress-service".to_string(),
            ingress.service.clone(),
            "--ingress-port".to_string(),
            ingress.port.to_string(),
        ],
        // Image grains run their declared argv *inside the image* — no
        // host-path resolution, no {{workspace}} (the binary lives in the
        // image, not the workspace).
        RuntimeSpec::Image { command, .. } => command.clone(),
    }
}

pub fn grain_first_provided_interface(g: &GrainConfig) -> Option<String> {
    g.api.clone()
}

impl GrainConfig {
    /// The wire interfaces this grain exports on its session: the api
    /// plus the hook interfaces. What the handshake is expected to
    /// return; the platform owns the hook-name mapping.
    pub fn exports(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(a) = &self.api {
            out.push(a.clone());
        }
        if self.hooks.accept_caps {
            out.push(ACCEPT_CAP_IFACE.to_string());
        }
        if self.hooks.restore {
            out.push(RESTORABLE_IFACE.to_string());
        }
        out
    }
}

/// The grain's declared, shareable rights — the ONE vocabulary the share
/// dialog offers and that flows to `ctx.rights` and `X-Darude-Permissions`.
///
/// Read from the grain-level `rights:` list. Whether authority over the
/// grain arrives as a capnp cap, a `many:` slot binding, or an HTTP
/// request, it's expressed in this one vocabulary — so an HTTP-only grain
/// (basic-chat) and a cap grain (forgejo) declare rights the same way.
/// Rights are a property of the grain (the unit of ownership and
/// sharing), not of an individual provided interface.
///
/// `owner` is deliberately excluded: it's the ownership relation, not a
/// right an app enforces or a user shares. It's conferred by ownership
/// (see `grain_owner_roles`) and filtered out of the share dialog. A
/// manifest that still lists it is tolerated but it isn't offered.
pub fn grain_declared_roles(g: &GrainConfig) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    g.rights
        .iter()
        .filter(|r| *r != "owner")
        .filter(|r| seen.insert((*r).clone()))
        .cloned()
        .collect()
}

/// The rights an OWNER session carries: the grain's declared roles plus
/// the `owner` marker. Owner is a superset of every shareable right (an
/// owner can do anything a share can) and additionally carries `owner`
/// itself, so an app that keys an admin tier off the literal `owner`
/// (e.g. the memos trust-header patch maps `owner` → memos ADMIN) still
/// sees it. This is what the owner session handshake and the owner's
/// `X-Darude-Permissions` header advertise — concrete, enforceable
/// rights, not a bare `owner` token every grain has to expand itself.
///
/// This is the platform INVARIANT rights consumers may rely on: check
/// the concrete right (`write`, `mutate`, …); `owner` exists only as
/// the unshareable ownership *marker* for apps that special-case the
/// owner (admin tiers, delete). The `|| r == "owner"` clauses in the
/// catalog bridges are defense-in-depth against legacy bare-`owner`
/// grant rows, not the contract — new consumers don't need them.
pub fn grain_owner_roles(g: &GrainConfig) -> Vec<String> {
    let mut roles = grain_declared_roles(g);
    if !roles.iter().any(|r| r == "owner") {
        roles.push("owner".to_string());
    }
    roles
}

/// The human-facing instance name for a grain: the grain's explicit
/// `name:` if set (e.g. "Agent (search)"), else the package id — which
/// preserves the pre-multigrain behaviour where every instance was
/// named after its package.
pub fn grain_display_name(manifest: &Manifest, g: &GrainConfig) -> String {
    g.name.clone().unwrap_or_else(|| manifest.id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_basic_chat_manifest() {
        let yaml = r#"
id: basic-chat
name: Basic Chat
version: 0.1.0
runtime:
  type: command
  command: ["{{workspace}}/apps/basic-chat/dist/server"]
routes:
  - path: /
    type: http
api: llm.chat.v1
requires:
  llm:
    interface: llm.chat.v1
    rights: []
"#;
        let m = parse(yaml).unwrap();
        assert_eq!(m.id, "basic-chat");
        // Auto-promoted to a single grain.
        assert_eq!(m.grains.len(), 1);
        let g = m.primary_grain();
        assert_eq!(g.id, DEFAULT_GRAIN_ID);
        assert!(g.auto_start);
        match &g.runtime {
            RuntimeSpec::Command { command, .. } => {
                assert_eq!(command, &["{{workspace}}/apps/basic-chat/dist/server"]);
            }
            _ => panic!("expected command"),
        }
        assert!(grain_has_http(g));
        assert!(grain_needs_rpc(g));
        assert!(!grain_egress(g));
        match g.requires.get("llm").unwrap() {
            Requirement::Interface { interface, from, many, .. } => {
                assert_eq!(interface, "llm.chat.v1");
                assert!(from.is_empty());
                assert!(!many);
            }
            _ => panic!("wrong kind"),
        }
    }

    #[test]
    fn grain_level_rights_are_the_declared_vocabulary() {
        // A cap grain declares `rights:` at the grain level; that's what
        // the dialog offers and the handshake/header carry.
        let m = parse(
            "id: forgejo\nname: Forgejo\nversion: '0'\n\
             runtime: { type: command, command: [/bin/true] }\n\
             rights: [read, write]\n\
             api: forgejo.v1\n",
        )
        .unwrap();
        let g = m.primary_grain();
        assert_eq!(grain_declared_roles(g), vec!["read", "write"]);
        // Owner = declared ∪ {owner}, for the ownership relation.
        assert_eq!(grain_owner_roles(g), vec!["read", "write", "owner"]);
    }

    #[test]
    fn owner_is_dropped_from_declared_roles() {
        // `owner` in the declared list is the ownership relation, not a
        // shareable right — filtered from what the dialog/handshake see,
        // but re-added by grain_owner_roles for the owner session.
        let m = parse(
            "id: x\nname: X\nversion: '0'\n\
             runtime: { type: command, command: [/bin/true] }\n\
             rights: [owner, edit, view]\n",
        )
        .unwrap();
        let g = m.primary_grain();
        assert_eq!(grain_declared_roles(g), vec!["edit", "view"]);
        assert_eq!(grain_owner_roles(g), vec!["edit", "view", "owner"]);
    }

    #[test]
    fn no_rights_declared_yields_empty_roles() {
        // A grain with no `rights:` (a pure provider/tool) has no
        // shareable roles — the dialog shows "no shareable roles".
        let m = parse(
            "id: x\nname: X\nversion: '0'\n\
             runtime: { type: command, command: [/bin/true] }\n\
             api: llm.chat.v1\n",
        )
        .unwrap();
        let g = m.primary_grain();
        assert!(grain_declared_roles(g).is_empty());
        assert_eq!(grain_owner_roles(g), vec!["owner"]);
    }

    #[test]
    fn parses_egress() {
        let yaml = r#"
id: foo
name: Foo
version: 0.1.0
runtime: { type: command, command: ["/bin/true"] }
requires:
  net:
    egress: true
"#;
        let m = parse(yaml).unwrap();
        let g = m.primary_grain();
        assert!(grain_egress(g));
        assert!(grain_egress_allow(g).is_empty()); // `egress: true` = any host
        assert!(!grain_needs_rpc(g));
    }

    #[test]
    fn parses_egress_allowlist() {
        let yaml = r#"
id: foo
name: Foo
version: 0.1.0
runtime: { type: command, command: ["/bin/true"] }
requires:
  net:
    egress: [api.openai.com, "*.anthropic.com"]
"#;
        let m = parse(yaml).unwrap();
        let g = m.primary_grain();
        assert!(grain_egress(g));
        assert_eq!(grain_egress_allow(g), vec!["api.openai.com", "*.anthropic.com"]);
    }

    #[test]
    fn empty_egress_list_is_disabled() {
        // `egress: []` must not silently mean "any host".
        let yaml = r#"
id: foo
name: Foo
version: 0.1.0
runtime: { type: command, command: ["/bin/true"] }
requires:
  net:
    egress: []
"#;
        let m = parse(yaml).unwrap();
        let g = m.primary_grain();
        assert!(!grain_egress(g));
    }

    #[test]
    fn parses_multigrain_with_sibling_wiring() {
        let yaml = r#"
id: chat-stack
name: Chat Stack
version: 1.0.0
default_grain: chat
grains:
  - id: provider
    auto_start: true
    runtime: { type: command, command: ["./provider"] }
    api: llm.chat.v1
  - id: enforcer
    auto_start: true
    runtime: { type: command, command: ["./enforcer"] }
    api: llm.chat.v1
    requires:
      llm:
        interface: llm.chat.v1
        from: provider
  - id: chat
    auto_start: true
    runtime: { type: command, command: ["./chat"] }
    routes:
      - { path: /, type: http }
    requires:
      llm:
        interface: llm.chat.v1
        from: enforcer
"#;
        let m = parse(yaml).unwrap();
        assert_eq!(m.grains.len(), 3);
        assert_eq!(m.auto_start_grains().count(), 3);
        let enforcer = m.grain("enforcer").unwrap();
        match enforcer.requires.get("llm").unwrap() {
            Requirement::Interface { from, .. } => {
                assert_eq!(from, &["provider".to_string()]);
            }
            _ => panic!("wrong kind"),
        }
        // The chat grain is the only one with an HTTP route.
        assert!(grain_has_http(m.grain("chat").unwrap()));
        assert!(!grain_has_http(m.grain("provider").unwrap()));
    }

    #[test]
    fn parses_many_require_with_from_list() {
        let yaml = r#"
id: router
name: Router
version: 0.1.0
default_grain: router
grains:
  - id: a
    auto_start: true
    runtime: { type: command, command: ["./a"] }
    api: llm.chat.v1
  - id: b
    auto_start: true
    runtime: { type: command, command: ["./b"] }
    api: llm.chat.v1
  - id: router
    auto_start: true
    runtime: { type: command, command: ["./router"] }
    requires:
      providers:
        interface: llm.chat.v1
        rights: [complete]
        many: true
        from: [a, b]
"#;
        let m = parse(yaml).unwrap();
        match m.grain("router").unwrap().requires.get("providers").unwrap() {
            Requirement::Interface { interface, rights, from, many } => {
                assert_eq!(interface, "llm.chat.v1");
                assert_eq!(rights, &["complete".to_string()]);
                assert_eq!(from, &["a".to_string(), "b".to_string()]);
                assert!(many);
            }
            _ => panic!("wrong kind"),
        }
    }

    #[test]
    fn many_require_unbound_parses() {
        // An open slot: many, no from — bound at runtime via powerbox.
        let yaml = r#"
id: router
name: Router
version: 0.1.0
runtime: { type: command, command: ["./router"] }
requires:
  providers:
    interface: llm.chat.v1
    many: true
"#;
        let m = parse(yaml).unwrap();
        match m.primary_grain().requires.get("providers").unwrap() {
            Requirement::Interface { from, many, .. } => {
                assert!(from.is_empty());
                assert!(many);
            }
            _ => panic!("wrong kind"),
        }
    }

    #[test]
    fn from_list_without_many_is_rejected() {
        let yaml = r#"
id: router
name: Router
version: 0.1.0
runtime: { type: command, command: ["./router"] }
requires:
  providers:
    interface: llm.chat.v1
    from: [a, b]
"#;
        let err = parse(yaml).unwrap_err().to_string();
        assert!(err.contains("many: true"), "got: {err}");
    }

    #[test]
    fn many_on_platform_interface_is_rejected() {
        let yaml = r#"
id: foo
name: Foo
version: 0.1.0
runtime: { type: command, command: ["./foo"] }
requires:
  spawners:
    interface: spawn.v1
    many: true
"#;
        let err = parse(yaml).unwrap_err().to_string();
        assert!(err.contains("not supported"), "got: {err}");
    }

    #[test]
    fn offer_to_parses_both_forms() {
        let yaml = r#"
id: stack
name: Stack
version: 0.1.0
default_grain: chat
grains:
  - id: chat
    auto_start: true
    runtime: { type: command, command: ["./chat"] }
  - id: search
    auto_start: true
    offer_to: chat
    runtime: { type: command, command: ["./search"] }
    api: web.search.v1
  - id: model
    auto_start: true
    offer_to: { grain: chat, slot: providers }
    runtime: { type: command, command: ["./model"] }
    api: llm.chat.v1
"#;
        let m = parse(yaml).unwrap();
        let search = m.grain("search").unwrap().offer_to.as_ref().unwrap();
        assert_eq!(search.grain(), "chat");
        assert_eq!(search.slot(), None);
        let model = m.grain("model").unwrap().offer_to.as_ref().unwrap();
        assert_eq!(model.grain(), "chat");
        assert_eq!(model.slot(), Some("providers"));
    }

    #[test]
    fn template_parses_flat_and_per_grain_default_none() {
        // Flat manifest: top-level key reaches the auto-promoted grain.
        let flat = parse(
            r#"
id: reader
name: Reader
version: 1.0.0
template: template
runtime: { type: command, command: ["./start.sh"] }
"#,
        )
        .unwrap();
        assert_eq!(flat.primary_grain().template.as_deref(), Some("template"));

        // Multi-grain: per-grain key, absent defaults to None.
        let multi = parse(
            r#"
id: stack
name: Stack
version: 1.0.0
default_grain: face
grains:
  - id: face
    auto_start: true
    template: template
    runtime: { type: command, command: ["./face"] }
  - id: db
    auto_start: true
    runtime: { type: command, command: ["./db"] }
"#,
        )
        .unwrap();
        assert_eq!(multi.grain("face").unwrap().template.as_deref(), Some("template"));
        assert_eq!(multi.grain("db").unwrap().template, None);
    }

    #[test]
    fn template_grains_are_not_auto_start() {
        let yaml = r#"
id: wave
name: Wave
version: 1.0.0
default_grain: launcher
grains:
  - id: launcher
    auto_start: true
    runtime: { type: command, command: ["./launcher"] }
    requires:
      spawner: { interface: spawn.v1 }
  - id: wave-grain
    runtime: { type: command, command: ["./wave-grain"] }
    api: wave.v1
"#;
        let m = parse(yaml).unwrap();
        assert_eq!(m.auto_start_grains().count(), 1);
        assert_eq!(m.primary_grain().id, "launcher");
        assert!(!m.grain("wave-grain").unwrap().auto_start);
        // default_grain is the declared face grain, not the (auto_start)
        // primary one.
        assert_eq!(m.default_grain_id(), "launcher");
    }

    #[test]
    fn default_grain_rules() {
        // Multi-grain without default_grain is rejected.
        let multi = r#"
id: two
name: Two
version: 1.0.0
grains:
  - id: a
    auto_start: true
    runtime: { type: command, command: ["./a"] }
  - id: b
    auto_start: true
    runtime: { type: command, command: ["./b"] }
"#;
        assert!(parse(multi).is_err());

        // ...and rejected when it names a grain that doesn't exist.
        let bad = multi.replace("name: Two", "name: Two\ndefault_grain: nope");
        assert!(parse(&bad).is_err());

        // ...and accepted (with the named grain) otherwise.
        let good = multi.replace("name: Two", "name: Two\ndefault_grain: b");
        assert_eq!(parse(&good).unwrap().default_grain_id(), "b");

        // Single/flat manifest defaults to its one grain, no field needed.
        let flat = r#"
id: solo
name: Solo
version: 1.0.0
runtime: { type: command, command: ["./solo"] }
"#;
        assert_eq!(parse(flat).unwrap().default_grain_id(), DEFAULT_GRAIN_ID);
    }

    #[test]
    fn config_fields_parse_with_defaults() {
        let m = parse(
            r#"
id: prov
name: Provider
version: 1.0.0
runtime: { type: command, command: ["./prov"] }
config:
  - key: key
    label: API key
    secret: true
  - key: model
"#,
        )
        .unwrap();
        assert_eq!(m.config.len(), 2);
        assert_eq!(m.config[0].key, "key");
        assert_eq!(m.config[0].label.as_deref(), Some("API key"));
        assert!(m.config[0].secret);
        // Defaults: no label, secret false.
        assert_eq!(m.config[1].key, "model");
        assert_eq!(m.config[1].label, None);
        assert!(!m.config[1].secret);
        // Absent config → empty.
        let flat = parse("id: x\nname: X\nversion: '0'\nruntime: { type: command, command: [/bin/true] }\n").unwrap();
        assert!(flat.config.is_empty());
    }

    #[test]
    fn parses_compose_runtime() {
        let yaml = r#"
id: immich
name: Immich
version: 1.0.0
grains:
  - id: app
    auto_start: true
    runtime:
      type: compose
      file: ./docker-compose.yml
      ingress: { service: immich-server, port: 2283 }
    routes:
      - { path: /, type: http }
    requires:
      net: { egress: true }
"#;
        let m = parse(yaml).unwrap();
        let g = m.grain("app").unwrap();
        match &g.runtime {
            RuntimeSpec::Compose { file, ingress, .. } => {
                assert_eq!(file, "./docker-compose.yml");
                assert_eq!(ingress.service, "immich-server");
                assert_eq!(ingress.port, 2283);
            }
            _ => panic!("expected compose runtime"),
        }
        assert!(grain_has_http(g));
        assert!(grain_egress(g));
        // Compose grains don't speak capnp.
        assert!(!grain_needs_rpc(g));
        // The command runs the platform's compose-runner.
        let cmd = grain_command(g);
        assert!(cmd[0].ends_with("compose-runner"));
        assert!(cmd.contains(&"immich-server".to_string()));
        assert!(cmd.contains(&"2283".to_string()));
    }

    #[test]
    fn parses_image_runtime() {
        let yaml = r#"
id: opencode
name: opencode
version: 0.1.0
grains:
  - id: app
    auto_start: true
    runtime:
      type: image
      image: "ghcr.io/example/opencode-dev@sha256:abc123"
      archive: "img.tar"
      command: ["opencode", "serve", "--port", "4096"]
      port: 4096
    routes:
      - { path: /, type: http }
"#;
        let m = parse(yaml).unwrap();
        let g = m.grain("app").unwrap();
        match &g.runtime {
            RuntimeSpec::Image { image, archive, command, port, .. } => {
                assert_eq!(image, "ghcr.io/example/opencode-dev@sha256:abc123");
                assert_eq!(archive.as_deref(), Some("img.tar"));
                assert_eq!(command, &["opencode", "serve", "--port", "4096"]);
                assert_eq!(*port, Some(4096));
            }
            _ => panic!("expected image runtime"),
        }
        assert_eq!(
            g.runtime.image(),
            Some("ghcr.io/example/opencode-dev@sha256:abc123")
        );
        assert_eq!(g.runtime.image_archive(), Some("img.tar"));
        assert_eq!(g.runtime.image_port(), Some(4096));
        assert!(grain_has_http(g));
        // Image grains run their argv inside the image, verbatim, no
        // {{workspace}} rewrite.
        let cmd = grain_command(g);
        assert_eq!(cmd, vec!["opencode", "serve", "--port", "4096"]);
        // No capabilities declared → readiness comes from http.sock, not capnp.
        assert!(!grain_needs_rpc(g));
    }

    #[test]
    fn caps_allows_self_service_set_rejects_others() {
        let with_caps = |caps: &str| {
            format!(
                r#"
id: x
name: x
version: 0.1.0
runtime:
  type: image
  image: "darude.local/x"
  archive: "img.tar"
  command: ["/bin/sh"]
  port: 8080
caps: [{caps}]
"#
            )
        };
        // The privilege-drop essentials parse — including CAP_KILL (a
        // supervisor of a uid-dropping child; pid-ns-confined on both tiers).
        let m = parse(&with_caps("CAP_SETUID, CAP_SETGID, CAP_CHOWN, CAP_KILL")).unwrap();
        assert_eq!(
            m.primary_grain().caps,
            vec!["CAP_SETUID", "CAP_SETGID", "CAP_CHOWN", "CAP_KILL"]
        );
        // Anything broader is refused at parse — not self-service.
        let err = parse(&with_caps("CAP_SYS_ADMIN")).unwrap_err().to_string();
        assert!(err.contains("CAP_SYS_ADMIN"), "got: {err}");
        assert!(err.contains("not"), "should explain it's not self-service: {err}");
    }

    #[test]
    fn rejects_duplicate_grain_ids() {
        let yaml = r#"
id: dup
name: Dup
version: 1.0.0
grains:
  - id: a
    runtime: { type: command, command: ["./a"] }
  - id: a
    runtime: { type: command, command: ["./a2"] }
"#;
        assert!(parse(yaml).is_err());
    }

    /// Every checked-in app manifest parses. Catches a manifest typo
    /// at test time instead of as a `seed: install failed` warning on
    /// the next platformd start.
    #[test]
    fn legacy_provides_is_rejected_with_pointer() {
        let yaml = "id: x\nname: X\nversion: \"0\"\nruntime: { type: command, command: [\"./x\"] }\nprovides:\n  - interface: wave.v1\n";
        let err = parse(yaml).unwrap_err().to_string();
        assert!(err.contains("`provides:` is gone") || err.contains("uses `provides:`"), "{err}");
        assert!(err.contains("api:"), "error must point at the replacement: {err}");
    }

    #[test]
    fn api_naming_a_hook_interface_is_rejected() {
        for hook in [ACCEPT_CAP_IFACE, RESTORABLE_IFACE] {
            let yaml = format!(
                "id: x\nname: X\nversion: \"0\"\nruntime: {{ type: command, command: [\"./x\"] }}\napi: {hook}\n"
            );
            let err = parse(&yaml).unwrap_err().to_string();
            assert!(err.contains("platform mechanism"), "{err}");
        }
    }

    #[test]
    fn unknown_hook_key_is_a_parse_error() {
        let yaml = "id: x\nname: X\nversion: \"0\"\nruntime: { type: command, command: [\"./x\"] }\nhooks: { accept_capz: true }\n";
        assert!(parse(yaml).is_err(), "typo'd hook must fail at parse");
    }

    #[test]
    fn hooks_map_to_exports() {
        let yaml = "id: x\nname: X\nversion: \"0\"\nruntime: { type: command, command: [\"./x\"] }\napi: wave.v1\nhooks: { accept_caps: true, restore: true }\n";
        let m = parse(yaml).unwrap();
        let g = m.primary_grain();
        assert_eq!(g.api.as_deref(), Some("wave.v1"));
        assert!(g.hooks.accept_caps && g.hooks.restore);
        assert_eq!(g.exports(), vec!["wave.v1", ACCEPT_CAP_IFACE, RESTORABLE_IFACE]);
        assert!(grain_needs_rpc(g));
    }

    #[test]
    fn checked_in_manifests_parse() {
        let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let mut found = 0;
        for apps_root in ["apps", "platformd-rs/crates/apps"] {
            for entry in std::fs::read_dir(workspace.join(apps_root)).unwrap() {
                let manifest = entry.unwrap().path().join("darude.app.yaml");
                if !manifest.is_file() {
                    continue;
                }
                let raw = std::fs::read_to_string(&manifest).unwrap();
                parse(&raw).unwrap_or_else(|e| panic!("{}: {e}", manifest.display()));
                found += 1;
            }
        }
        assert!(found >= 10, "expected to find the app manifests, got {found}");
    }
}
