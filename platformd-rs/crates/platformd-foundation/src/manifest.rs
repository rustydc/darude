// darude.app.yaml schema — direct port of packages/runtime/src/manifest.ts.
//
// A package IS one grain: one sandboxed process with its own
// runtime/api/hooks/requires/routes/hibernate (multi-grain packages
// were retired — compose at runtime with launches + powerbox wiring).
// The manifest is flat (top-level runtime/api/etc); the grain's id is
// always "main". (The pre-`api:` `provides:` and the multi-grain
// `grains:` shapes are NOT accepted — each fails with a pointer at
// the replacement.)

use anyhow::{anyhow, Result};
use serde::Deserialize;
use serde_yaml::Value as Yaml;
use std::collections::BTreeMap;

/// The one grain's id — every instance row's grain_id (migration
/// 0010 backfilled 'main' onto legacy rows).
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
    /// The package's ONE grain (a package IS a grain; id "main").
    pub grain: GrainConfig,
}

/// The package's sandboxed process.
#[derive(Debug, Clone)]
pub struct GrainConfig {
    pub id: String,
    /// Human-facing label for this grain's instance, shown in the
    /// shell's instances list. None falls back to the package id.
    pub name: Option<String>,
    pub runtime: RuntimeSpec,
    pub routes: Vec<HttpRoute>,
    /// THE interface an offer of this grain delivers — the grain's one
    /// peer-facing API (`api:` in the manifest). Scalar by design: one
    /// offerable interface per grain is doctrine (a grain wanting two
    /// splits into two grains — independent grant, sever, and audit
    /// per surface). None = not offerable (plumbing- or UI-only).
    pub api: Option<String>,
    /// SECONDARY offerable interfaces this grain also serves, beyond the
    /// primary `api:` (manifest `exports:`). The escape valve for the one
    /// case the "split into two grains" rule can't cover: two faces
    /// backed by ONE stateful resource — remote-host serving both
    /// `workspace.v1` and `fs.v1` over a single SSH connection +
    /// credential (docs/fs-caps.md, "a grain whose stuff is files serves
    /// fs.v1 as a second face"). Each face still gets its OWN grant,
    /// interface, rights, sever, and audit trail — only the process is
    /// shared. Folded into `exports()`, so the offer/powerbox path
    /// accepts them; `api:` stays the single default an unpinned offer
    /// delivers. Empty for the ordinary single-face grain.
    pub exports: Vec<String>,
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
    /// Permit grain-scoped device passwords on /_darude/client/ only.
    pub device_access: bool,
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
    /// This grain is an EMBODIMENT (manifest `embodied:`; docs/
    /// grain-abi-v2.md "Principal"): an agent-like grain that peruses
    /// its own authority. Structural, like `egress:` — the platform
    /// provisions a Principal cap in the registerGrain response
    /// (whoami/held/granted/restore), instead of the grain wiring one.
    /// Meaningful only for a grain with a capnp surface (embodiment
    /// arrives in the registration response).
    pub embodied: bool,
    /// Readiness budget in seconds (manifest `ready_secs:`; default 30). For
    /// grains whose FIRST boot legitimately outlives the default before their
    /// sockets appear — a migration chain, an initdb — and that don't (yet)
    /// ship a pre-sealed state template. Prefer a `template:` where possible
    /// (docs/grain-templates.md): it makes every boot fast instead of merely
    /// tolerated-slow. Template builds always get 180s regardless.
    pub ready_secs: Option<u64>,
    /// This grain is an egress TRANSPORT: it carries a network the
    /// platform does not have — a tailnet, a VPN — and serves it as a
    /// CONNECT-over-UDS proxy on `egress-out.sock`
    /// (docs/egress-caps.md).
    ///
    /// Marker only, and it no longer means "routing": routing is ordinary
    /// capability delegation now, and what this gates is which grains the
    /// shell offers as a transport to root one under. The name is kept
    /// because renaming it would churn every shipped manifest.
    ///
    /// A transport still needs its own way out — `net: egress` for one
    /// that tunnels to public infrastructure (how `egress-tailscale`
    /// reaches its control plane and DERP relays), or its own netstack.
    /// Note that a transport CANNOT be used to reach the platform's own
    /// LAN: its egress is floored like any other grain's, which is why
    /// LAN access is `reach: lan` on a capability rather than a grain.
    pub egress_provider: bool,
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
    /// A single OCI image run directly as one grain — the only packaging the
    /// platform has. The image *is* the rootfs: it carries its own `/usr` +
    /// toolchain, so nothing of the host filesystem is bound in and a grain
    /// has no host coupling to go wrong under gVisor. Resolves to `Runsc`
    /// under the fail-safe default trust class, `Crun` under an admin
    /// host-kernel grant — see `docs/isolation-tiers.md`. A foreign app that
    /// serves HTTP on a TCP port (rather than binding `$DARUDE_HTTP_SOCKET`
    /// itself) declares that port in `port`; the platform runs the grain under
    /// a bridge that binds `$DARUDE_HTTP_SOCKET` and forwards to it (the
    /// ingress contract every grain meets, supplied for the image).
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
        /// TCP port the app serves HTTP on inside the image. When the grain
        /// declares http routes, the platform bridges `$DARUDE_HTTP_SOCKET`
        /// to `127.0.0.1:<port>`. Required iff the grain has http routes.
        #[serde(default)]
        port: Option<u16>,
    },
}

impl RuntimeSpec {
    /// The app's internal HTTP port, when it serves HTTP on TCP rather than
    /// binding `$DARUDE_HTTP_SOCKET` itself.
    pub fn image_port(&self) -> Option<u16> {
        match self {
            RuntimeSpec::Image { port, .. } => *port,
        }
    }

    /// The grain's OCI image reference.
    pub fn image(&self) -> &str {
        match self {
            RuntimeSpec::Image { image, .. } => image,
        }
    }

    /// The local image-archive source (path relative to the app dir), when the
    /// app ships its bytes rather than relying on a registry pull.
    pub fn image_archive(&self) -> Option<&str> {
        match self {
            RuntimeSpec::Image { archive, .. } => archive.as_deref(),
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

/// The retired powerbox delivery inlet's wire name. Kept only so a
/// manifest declaring `api: accept_cap.v1` gets the platform-mechanism
/// refusal; the accept push itself is gone (offered caps are grants,
/// pulled from Self.held()).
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
    /// RETIRED — parsed only so `parse()` can refuse it with a
    /// pointer (offered caps are grants, pulled from Self.held()).
    /// Always false in a parsed Manifest.
    #[serde(default)]
    pub accept_caps: bool,
    /// Exports `restorable.v1`: the platform can rebuild this grain's
    /// durable sub-objects on wake.
    #[serde(default)]
    pub restore: bool,
}

#[derive(Debug, Clone)]
pub enum Requirement {
    Interface {
        interface: String,
        rights: Vec<String>,
        /// Multi-binding slot: 0..N caps of `interface` may be bound
        /// under this logical name (launch-time bindings, ad-hoc
        /// bindings, or powerbox offers routed into the slot). The
        /// session handshake delivers every binding; the grain reads
        /// them with `SessionRequires::take_all`. Singular requires
        /// (`many: false`, the default) keep exactly-one semantics.
        many: bool,
        /// Mount point for the binding's data plane (docs/fs-caps.md):
        /// an absolute in-sandbox path. When the slot is bound to a
        /// platform VOLUME (an fs.v1 grant whose `logical` names this
        /// slot), the supervisor bind-mounts the volume directory here
        /// at launch — read-only unless the grant carries 'write'.
        /// Bindings that aren't volume-backed ignore it (a future FUSE
        /// consumer bridge is the grain-served story). Incompatible
        /// with `many` — one path mounts one tree.
        mount: Option<String>,
    },
    Egress {
        /// Named inbound UDP sockets, independent of outbound access.
        udp: Vec<String>,
        enabled: bool,
        /// Host allowlist for outbound connections. Empty means "any
        /// host" (the legacy `egress: true` shape) — still funneled
        /// through the platform forward proxy, still audited, still
        /// SSRF-filtered, just not restricted to named hosts. A
        /// non-empty list restricts the grain to exactly these hosts
        /// (exact match, or a leading-dot / `*.` wildcard for
        /// subdomains). An entry may be scoped to one transport with a
        /// `tcp:` / `udp:` prefix (`udp:tracker.example.org`); bare
        /// entries cover both. This is the manifest's `egress: [hosts]`
        /// form.
        allow: Vec<String>,
    },
}

// Serde shapes for the typed pass. `requires` is decoded separately
// (manually) because it's heterogeneous — the field below only claims
// the key so deny_unknown_fields accepts it. Unknown top-level keys
// are a hard parse error for the same reason `Hooks` makes them one:
// a typo'd (or imagined) key must fail at install, not silently no-op
// — a manifest once shipped a whole `secrets:` block the platform
// never read.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    /// Claimed for deny_unknown_fields only; decode_requires reads the
    /// raw YAML node.
    #[serde(default)]
    #[allow(dead_code)]
    requires: Option<serde_yaml::Value>,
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
    exports: Vec<String>,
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
    device_access: bool,
    #[serde(default)]
    template: Option<String>,
    #[serde(default)]
    caps: Vec<String>,
    #[serde(default)]
    ready_secs: Option<u64>,
    #[serde(default)]
    embodied: bool,
    #[serde(default)]
    egress_provider: bool,
    /// Retired multi-grain shapes, kept only to reject them with a
    /// pointer at the runtime-wiring replacement instead of a silent
    /// ignore.
    #[serde(default)]
    grains: Option<serde_yaml::Value>,
    #[serde(default)]
    default_grain: Option<serde_yaml::Value>,
    #[serde(default)]
    config: Option<serde_yaml::Value>,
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
             and platform mechanisms under `hooks:` (restore: true)"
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

/// Validate the secondary `exports:` list: each entry is a real,
/// non-empty wire interface, not a platform mechanism (those are
/// `hooks:`), and not a redundant restatement of the primary `api:`.
/// A grain declaring `exports:` without any `api:` is fine — a
/// plumbing grain can still serve an offerable secondary face.
fn validate_exports(grain_id: &str, exports: &[String], api: Option<&str>) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for e in exports {
        let e = e.trim();
        if e.is_empty() {
            return Err(anyhow!("manifest: grain `{grain_id}` has an empty `exports:` entry"));
        }
        if e == ACCEPT_CAP_IFACE || e == RESTORABLE_IFACE {
            return Err(anyhow!(
                "manifest: grain `{grain_id}` lists `{e}` in `exports:` — that's a \
                 platform mechanism; opt in under `hooks:` instead"
            ));
        }
        if Some(e) == api {
            return Err(anyhow!(
                "manifest: grain `{grain_id}` lists its own `api: {e}` in `exports:` — \
                 the primary interface is offerable already; list only ADDITIONAL faces"
            ));
        }
        if !out.iter().any(|x: &String| x == e) {
            out.push(e.to_string());
        }
    }
    Ok(out)
}

pub fn parse(raw: &str) -> Result<Manifest> {
    let yaml: Yaml = serde_yaml::from_str(raw)?;
    let raw_m: RawManifest =
        serde_yaml::from_value(yaml.clone()).map_err(|e| anyhow!("manifest parse: {e}"))?;

    // Multi-grain packages are gone: a package IS one grain. Reject the
    // retired shape with a pointer instead of silently mis-parsing.
    // Composition happens at runtime — launch each grain's package and
    // wire post-launch with powerbox offers (the recipe pattern).
    if raw_m.grains.is_some() || raw_m.default_grain.is_some() {
        return Err(anyhow!(
            "manifest: `grains:`/`default_grain:` are gone — multi-grain packages \
             were retired. Ship one package per grain and wire them at runtime \
             (launch `requiresBindings`, powerbox offers)"
        ));
    }

    let runtime =
        raw_m.runtime.clone().ok_or_else(|| anyhow!("manifest: manifest needs a `runtime`"))?;
    let requires = decode_requires(yaml.get("requires"))?;
    let api = validate_api(&raw_m.id, raw_m.provides.as_ref(), raw_m.api.clone())?;
    let exports = validate_exports(&raw_m.id, &raw_m.exports, api.as_deref())?;
    // The accept_cap push is retired (docs/self-discovery.md step 5):
    // offered caps are durable grants the grain projects out of
    // Self.held(). Reject the opt-in with a pointer instead of
    // silently never delivering.
    if raw_m.hooks.as_ref().is_some_and(|h| h.accept_caps) {
        return Err(anyhow!(
            "manifest: `hooks.accept_caps` is gone — the accept_cap push was \
             retired. Offered caps are durable grants; declare a \
             `self: {{ interface: self.v1, rights: [read] }}` require and \
             project them from Self.held()"
        ));
    }
    // First-run config forms are retired: grains configure through their
    // own web UI after launch (every real key/connection UI already lives
    // in-grain), and a SPAWNING grain seeds a child via spawn.v1 `params`
    // -> init.dat. Reject the schema with the pointer.
    if raw_m.config.is_some() {
        return Err(anyhow!(
            "manifest: `config:` is gone — the first-run config form was \
             retired. Serve a config page from the grain's own web UI \
             (grain-private state); spawn-time init rides spawn.v1 params \
             -> init.dat"
        ));
    }
    let grain = GrainConfig {
        id: DEFAULT_GRAIN_ID.to_string(),
        name: None,
        runtime,
        routes: raw_m.routes.clone(),
        api,
        exports,
        hooks: raw_m.hooks.clone().unwrap_or_default(),
        requires,
        rights: raw_m.rights.clone(),
        hibernate: raw_m.hibernate.clone(),
        service_worker: validate_service_worker(DEFAULT_GRAIN_ID, raw_m.service_worker.clone())?,
        device_access: raw_m.device_access,
        template: raw_m.template.clone(),
        caps: raw_m.caps.clone(),
        ready_secs: raw_m.ready_secs,
        embodied: raw_m.embodied,
        egress_provider: raw_m.egress_provider,
    };

    // Reject any self-declared capability outside the safe, self-service set.
    // A manifest may take the privilege-drop essentials (to run a bundled
    // daemon as a non-root uid — all contained within the gVisor sandbox), but
    // NOT broader caps like CAP_SYS_ADMIN/NET_ADMIN/DAC_OVERRIDE: those widen
    // the sentry's attack surface and become real host power on the host-kernel
    // tier, so they must not be grantable by the package author alone. (A
    // future digest-pinned admin grant can extend this, mirroring the isolation
    // tier — see docs/isolation-tiers.md.)
    for cap in &grain.caps {
        if !SELF_SERVICE_CAPS.contains(&cap.as_str()) {
            return Err(anyhow!(
                "manifest: grain `{}` requests capability `{}`, which is not \
                 self-service. Allowed without an admin grant: {}.",
                grain.id,
                cap,
                SELF_SERVICE_CAPS.join(", ")
            ));
        }
    }

    Ok(Manifest {
        id: raw_m.id,
        name: raw_m.name,
        version: raw_m.version,
        hidden: raw_m.hidden,
        icon: raw_m.icon,
        grain,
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
        let logical =
            k.as_str().ok_or_else(|| anyhow!("manifest: requires key not a string"))?.to_string();
        let entry =
            v.as_mapping().ok_or_else(|| anyhow!("manifest: requires.{logical} not a map"))?;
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
            let mut udp = Vec::new();
            if let Some(slots) = entry.get("udp") {
                let list = slots
                    .as_sequence()
                    .ok_or_else(|| anyhow!("requires.net.udp must be a list"))?;
                if logical != "net" || list.len() > 4 {
                    return Err(anyhow!("declare up to four UDP slots under requires.net"));
                }
                for v in list {
                    let slot = v.as_str().unwrap_or_default();
                    if !valid_udp_slot(slot) || udp.iter().any(|s| s == slot) {
                        return Err(anyhow!("invalid or duplicate UDP slot {slot:?}"));
                    }
                    udp.push(slot.to_owned());
                }
            }
            out.insert(logical, Requirement::Egress { enabled, allow, udp });
        } else if let Some(Yaml::String(iface)) = entry.get(Yaml::String("interface".into())) {
            let rights = entry
                .get(Yaml::String("rights".into()))
                .and_then(|v| v.as_sequence())
                .map(|s| s.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
                .unwrap_or_default();
            // `from:` (install-time sibling wiring) died with
            // multi-grain packages — wire post-launch (powerbox offers)
            // or via the powerbox instead.
            if entry.get(Yaml::String("from".into())).is_some() {
                return Err(anyhow!(
                    "manifest: requires.{logical}.from is gone — install-time sibling \
                     wiring was retired with multi-grain packages. Wire post-launch \
                     via the powerbox"
                ));
            }
            let many =
                entry.get(Yaml::String("many".into())).and_then(|v| v.as_bool()).unwrap_or(false);
            let mount = entry
                .get(Yaml::String("mount".into()))
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            if let Some(m) = &mount {
                if !m.starts_with('/') {
                    return Err(anyhow!(
                        "manifest: requires.{logical}.mount must be an absolute in-sandbox \
                         path (got {m:?})"
                    ));
                }
                if many {
                    return Err(anyhow!(
                        "manifest: requires.{logical}: `mount` is incompatible with \
                         `many` — one path mounts one tree"
                    ));
                }
            }
            // The platform-synthesized interfaces are singletons by
            // construction — a multi-binding slot of them is meaningless.
            if many
                && matches!(iface.as_str(), "spawn.v1" | "schedule.v1" | "saver.v1" | "deliver.v1")
            {
                return Err(anyhow!(
                    "manifest: requires.{logical}: `many: true` is not supported for \
                     platform interface {iface}"
                ));
            }
            out.insert(
                logical,
                Requirement::Interface { interface: iface.clone(), rights, many, mount },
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
// in the supervisor, or via manifest.grain elsewhere).

pub fn valid_udp_slot(slot: &str) -> bool {
    slot.len() <= 24
        && slot.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && slot.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

pub fn grain_udp(g: &GrainConfig) -> &[String] {
    match g.requires.get("net") {
        Some(Requirement::Egress { udp, .. }) => udp,
        _ => &[],
    }
}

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

/// True iff the grain has a capnp surface (an api, secondary exports,
/// a hook, or an interface require). THE dial-in signal: the
/// supervisor binds platform.sock (and readiness is registration) for
/// exactly these grains; pure-HTTP grains get readiness from
/// http.sock. There is no `abi:` knob — the surface is the fact
/// (docs/grain-abi-v2.md).
pub fn grain_needs_rpc(g: &GrainConfig) -> bool {
    if g.api.is_some() || !g.exports.is_empty() || g.hooks.restore {
        return true;
    }
    g.requires.values().any(|r| matches!(r, Requirement::Interface { .. }))
}

pub fn grain_has_http(g: &GrainConfig) -> bool {
    g.routes.iter().any(|r| r.kind == "http")
}

pub fn grain_command(g: &GrainConfig) -> Vec<String> {
    match &g.runtime {
        // Grains run their declared argv *inside the image* — no host-path
        // resolution, no {{workspace}} (the binary lives in the image, not
        // the workspace).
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
        // Secondary faces (manifest `exports:`), deduped against the api.
        for e in &self.exports {
            if !out.contains(e) {
                out.push(e.clone());
            }
        }
        if self.hooks.restore && !out.iter().any(|i| i == RESTORABLE_IFACE) {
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

    // The mount plane (docs/fs-caps.md): a requires slot may declare an
    // absolute in-sandbox mount point; relative paths and many-slots
    // are refused at parse time.
    #[test]
    fn parses_embodied_flag() {
        let base = r#"
id: agent
name: Agent
version: 0.1.0
runtime:
  type: image
  image: "darude.local/agent"
  command: ["/agent"]
"#;
        assert!(!parse(base).unwrap().grain.embodied, "default off");
        let m = parse(&format!("{base}embodied: true\n")).unwrap();
        assert!(m.grain.embodied);
    }

    #[test]
    fn parses_mount_slots() {
        let base = r#"
id: jellyfin
name: Jellyfin
version: 0.1.0
runtime:
  type: image
  image: "darude.local/jellyfin"
  command: ["/start"]
requires:
  media:
    interface: fs.v1
    rights: [read]
    mount: MOUNT
"#;
        let m = parse(&base.replace("MOUNT", "/media")).unwrap();
        match m.grain.requires.get("media").unwrap() {
            Requirement::Interface { interface, mount, .. } => {
                assert_eq!(interface, "fs.v1");
                assert_eq!(mount.as_deref(), Some("/media"));
            }
            _ => panic!("wrong kind"),
        }

        let err = parse(&base.replace("MOUNT", "media")).unwrap_err().to_string();
        assert!(err.contains("absolute"), "got: {err}");

        let err = parse(&base.replace("mount: MOUNT", "mount: /media\n    many: true"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("incompatible with `many`"), "got: {err}");
    }

    #[test]
    fn parses_real_basic_chat_manifest() {
        let yaml = r#"
id: basic-chat
name: Basic Chat
version: 0.1.0
runtime:
  type: image
  image: "darude.local/basic-chat"
  command: ["/basic-chat"]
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
        let g = &m.grain;
        assert_eq!(g.id, DEFAULT_GRAIN_ID);
        match &g.runtime {
            RuntimeSpec::Image { command, image, .. } => {
                assert_eq!(command, &["/basic-chat"]);
                assert_eq!(image, "darude.local/basic-chat");
            }
        }
        assert!(grain_has_http(g));
        assert!(grain_needs_rpc(g));
        assert!(!grain_egress(g));
        match g.requires.get("llm").unwrap() {
            Requirement::Interface { interface, many, .. } => {
                assert_eq!(interface, "llm.chat.v1");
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
             runtime: { type: image, image: darude.local/t, command: [/bin/true] }\n\
             rights: [read, write]\n\
                          api: forgejo.v1\n",
        )
        .unwrap();
        let g = &m.grain;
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
             runtime: { type: image, image: darude.local/t, command: [/bin/true] }\n\
             rights: [owner, edit, view]\n",
        )
        .unwrap();
        let g = &m.grain;
        assert_eq!(grain_declared_roles(g), vec!["edit", "view"]);
        assert_eq!(grain_owner_roles(g), vec!["edit", "view", "owner"]);
    }

    #[test]
    fn no_rights_declared_yields_empty_roles() {
        // A grain with no `rights:` (a pure provider/tool) has no
        // shareable roles — the dialog shows "no shareable roles".
        let m = parse(
            "id: x\nname: X\nversion: '0'\n\
             runtime: { type: image, image: darude.local/t, command: [/bin/true] }\n\
                          api: llm.chat.v1\n",
        )
        .unwrap();
        let g = &m.grain;
        assert!(grain_declared_roles(g).is_empty());
        assert_eq!(grain_owner_roles(g), vec!["owner"]);
    }

    #[test]
    fn udp_is_independent_of_egress() {
        let decode = |net: &str| {
            decode_requires(Some(&serde_yaml::from_str::<Yaml>(&format!("net: {net}")).unwrap()))
        };
        let slots = decode("{udp: [media, feed_2]}").unwrap();
        assert!(
            matches!(&slots["net"], Requirement::Egress {udp, enabled: false, ..} if udp == &["media","feed_2"])
        );
        assert!(matches!(
            &decode("{udp: [media], egress: [example.com]}").unwrap()["net"],
            Requirement::Egress { enabled: true, .. }
        ));
        for invalid in ["media", "[a, a]", "[a, A]", "[../bad]", "[a, b, c, d, e]", "[null]"] {
            assert!(decode(&format!("{{udp: {invalid}}}")).is_err());
        }
    }

    #[test]
    fn parses_egress() {
        let yaml = r#"
id: foo
name: Foo
version: 0.1.0
runtime: { type: image, image: darude.local/t, command: ["/bin/true"] }
requires:
  net:
    egress: true
"#;
        let m = parse(yaml).unwrap();
        let g = &m.grain;
        assert!(grain_egress(g));
        assert!(grain_egress_allow(g).is_empty()); // `egress: true` = any host
        assert!(!grain_needs_rpc(g));
    }

    #[test]
    fn parses_egress_provider_flag() {
        let m = parse(
            "id: eg\nname: Egress\nversion: 0.1.0\nruntime:\n  type: image\n  \
             image: x\n  command: [\"/eg\"]\negress_provider: true\n",
        )
        .unwrap();
        assert!(m.grain.egress_provider);
        // Absent defaults to false (ordinary grains aren't providers).
        let m2 = parse(
            "id: x\nname: X\nversion: 0.1.0\nruntime:\n  type: image\n  \
             image: x\n  command: [\"/x\"]\n",
        )
        .unwrap();
        assert!(!m2.grain.egress_provider);
    }

    #[test]
    fn parses_egress_allowlist() {
        let yaml = r#"
id: foo
name: Foo
version: 0.1.0
runtime: { type: image, image: darude.local/t, command: ["/bin/true"] }
requires:
  net:
    egress: [api.openai.com, "*.anthropic.com"]
"#;
        let m = parse(yaml).unwrap();
        let g = &m.grain;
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
runtime: { type: image, image: darude.local/t, command: ["/bin/true"] }
requires:
  net:
    egress: []
"#;
        let m = parse(yaml).unwrap();
        let g = &m.grain;
        assert!(!grain_egress(g));
    }

    #[test]
    fn multigrain_shape_is_rejected_with_a_pointer() {
        // The retired `grains:` list must fail loudly at the pointer,
        // not silently mis-parse into a single-grain manifest.
        let yaml = r#"
id: chat-stack
name: Chat Stack
version: 1.0.0
default_grain: chat
grains:
  - id: chat
    auto_start: true
    runtime: { type: image, image: darude.local/t, command: ["./chat"] }
"#;
        let err = parse(yaml).unwrap_err().to_string();
        assert!(err.contains("multi-grain"), "got: {err}");
        assert!(err.contains("powerbox"), "got: {err}");
    }

    #[test]
    fn from_wiring_is_rejected_with_a_pointer() {
        // `from:` (install-time sibling wiring) died with multi-grain
        // packages; the error names the runtime replacement.
        let yaml = r#"
id: enforcer
name: Enforcer
version: 0.1.0
runtime: { type: image, image: darude.local/t, command: ["./enforcer"] }
requires:
  llm:
    interface: llm.chat.v1
    from: provider
"#;
        let err = parse(yaml).unwrap_err().to_string();
        assert!(err.contains("from is gone"), "got: {err}");
        assert!(err.contains("powerbox"), "got: {err}");
    }

    #[test]
    fn many_require_unbound_parses() {
        // An open slot: many, no bindings — bound at runtime via powerbox.
        let yaml = r#"
id: router
name: Router
version: 0.1.0
runtime: { type: image, image: darude.local/t, command: ["./router"] }
requires:
  providers:
    interface: llm.chat.v1
    many: true
"#;
        let m = parse(yaml).unwrap();
        match m.grain.requires.get("providers").unwrap() {
            Requirement::Interface { many, .. } => {
                assert!(many);
            }
            _ => panic!("wrong kind"),
        }
    }

    #[test]
    fn many_on_platform_interface_is_rejected() {
        let yaml = r#"
id: foo
name: Foo
version: 0.1.0
runtime: { type: image, image: darude.local/t, command: ["./foo"] }
requires:
  spawners:
    interface: spawn.v1
    many: true
"#;
        let err = parse(yaml).unwrap_err().to_string();
        assert!(err.contains("not supported"), "got: {err}");
    }

    #[test]
    fn template_parses() {
        // Top-level key reaches the package's one grain.
        let flat = parse(
            r#"
id: reader
name: Reader
version: 1.0.0
template: template
runtime: { type: image, image: darude.local/t, command: ["./start.sh"] }
"#,
        )
        .unwrap();
        assert_eq!(flat.grain.template.as_deref(), Some("template"));
    }

    #[test]
    fn default_grain_is_the_one_grain() {
        // A stray `default_grain:` key is a retired multi-grain shape.
        let with_key = r#"
id: solo
name: Solo
version: 1.0.0
default_grain: solo
runtime: { type: image, image: darude.local/t, command: ["./solo"] }
"#;
        let err = parse(with_key).unwrap_err().to_string();
        assert!(err.contains("multi-grain"), "got: {err}");

        // The default grain is always the package's one grain.
        let flat = r#"
id: solo
name: Solo
version: 1.0.0
runtime: { type: image, image: darude.local/t, command: ["./solo"] }
"#;
        assert_eq!(parse(flat).unwrap().grain.id, DEFAULT_GRAIN_ID);
    }

    #[test]
    fn config_block_is_rejected_with_pointer() {
        // The first-run config form is retired; the schema must fail
        // loudly with the migration pointer, not parse into a form
        // nobody renders.
        let err = parse(
            r#"
id: prov
name: Provider
version: 1.0.0
runtime: { type: image, image: darude.local/t, command: ["./prov"] }
config:
  - key: key
    secret: true
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("`config:` is gone"), "{err}");
        assert!(err.contains("web UI"), "error must point at the replacement: {err}");
    }

    #[test]
    fn parses_image_runtime() {
        let yaml = r#"
id: opencode
name: opencode
version: 0.1.0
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
        let g = &m.grain;
        match &g.runtime {
            RuntimeSpec::Image { image, archive, command, port } => {
                assert_eq!(image, "ghcr.io/example/opencode-dev@sha256:abc123");
                assert_eq!(archive.as_deref(), Some("img.tar"));
                assert_eq!(command, &["opencode", "serve", "--port", "4096"]);
                assert_eq!(*port, Some(4096));
            }
        }
        assert_eq!(g.runtime.image(), "ghcr.io/example/opencode-dev@sha256:abc123");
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
        assert_eq!(m.grain.caps, vec!["CAP_SETUID", "CAP_SETGID", "CAP_CHOWN", "CAP_KILL"]);
        // Anything broader is refused at parse — not self-service.
        let err = parse(&with_caps("CAP_SYS_ADMIN")).unwrap_err().to_string();
        assert!(err.contains("CAP_SYS_ADMIN"), "got: {err}");
        assert!(err.contains("not"), "should explain it's not self-service: {err}");
    }

    /// Every checked-in app manifest parses. Catches a manifest typo
    /// at test time instead of as a `seed: install failed` warning on
    /// the next platformd start.
    #[test]
    fn legacy_provides_is_rejected_with_pointer() {
        let yaml = "id: x\nname: X\nversion: \"0\"\nruntime: { type: image, image: darude.local/t, command: [\"./x\"] }\nprovides:\n  - interface: wave.v1\n";
        let err = parse(yaml).unwrap_err().to_string();
        assert!(err.contains("`provides:` is gone") || err.contains("uses `provides:`"), "{err}");
        assert!(err.contains("api:"), "error must point at the replacement: {err}");
    }

    #[test]
    fn api_naming_a_hook_interface_is_rejected() {
        for hook in [ACCEPT_CAP_IFACE, RESTORABLE_IFACE] {
            let yaml = format!(
                "id: x\nname: X\nversion: \"0\"\nruntime: {{ type: image, image: darude.local/t, command: [\"./x\"] }}\napi: {hook}\n"
            );
            let err = parse(&yaml).unwrap_err().to_string();
            assert!(err.contains("platform mechanism"), "{err}");
        }
    }

    #[test]
    fn unknown_hook_key_is_a_parse_error() {
        let yaml = "id: x\nname: X\nversion: \"0\"\nruntime: { type: image, image: darude.local/t, command: [\"./x\"] }\nhooks: { accept_capz: true }\n";
        assert!(parse(yaml).is_err(), "typo'd hook must fail at parse");
    }

    #[test]
    fn unknown_top_level_key_is_a_parse_error() {
        let yaml = "id: x\nname: X\nversion: \"0\"\nruntime: { type: image, image: darude.local/t, command: [\"./x\"] }\nsecrets: [{ id: t }]\n";
        assert!(parse(yaml).is_err(), "unknown top-level key must fail at parse");
        let yaml = "id: x\nname: X\nversion: \"0\"\nruntime: { type: image, image: darude.local/t, command: [\"./x\"] }\nready_sec: 60\n";
        assert!(parse(yaml).is_err(), "typo'd top-level key must fail at parse");
    }

    #[test]
    fn hooks_map_to_exports() {
        let yaml = "id: x\nname: X\nversion: \"0\"\nruntime: { type: image, image: darude.local/t, command: [\"./x\"] }\napi: wave.v1\nhooks: { restore: true }\n";
        let m = parse(yaml).unwrap();
        let g = &m.grain;
        assert_eq!(g.api.as_deref(), Some("wave.v1"));
        assert!(g.hooks.restore);
        assert_eq!(g.exports(), vec!["wave.v1", RESTORABLE_IFACE]);
        assert!(grain_needs_rpc(g));
    }

    #[test]
    fn secondary_exports_are_offerable_beyond_the_primary_api() {
        // The remote-host shape: a primary api plus a secondary fs.v1
        // face over one connection (docs/fs-caps.md). exports() carries
        // both, so the offer/powerbox path accepts either.
        let yaml = "id: rh\nname: RH\nversion: \"0\"\n\
                    runtime: { type: image, image: darude.local/t, command: [\"./x\"] }\n\
                    api: workspace.v1\nexports: [fs.v1]\n";
        let g = &parse(yaml).unwrap().grain;
        assert_eq!(g.api.as_deref(), Some("workspace.v1"));
        assert_eq!(g.exports(), vec!["workspace.v1", "fs.v1"]);
    }

    #[test]
    fn exports_rejects_platform_mechanisms_and_self_restatement() {
        let base = "id: x\nname: X\nversion: \"0\"\n\
                    runtime: { type: image, image: darude.local/t, command: [\"./x\"] }\n";
        // A platform mechanism belongs under hooks:, not exports:.
        let err = parse(&format!("{base}api: wave.v1\nexports: [restorable.v1]\n"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("platform mechanism"), "{err}");
        // Restating the primary api in exports is an error (it's already offerable).
        let err =
            parse(&format!("{base}api: wave.v1\nexports: [wave.v1]\n")).unwrap_err().to_string();
        assert!(err.contains("already"), "{err}");
        // A plumbing grain with no api but a secondary export is fine.
        let g = &parse(&format!("{base}exports: [fs.v1]\n")).unwrap().grain;
        assert_eq!(g.exports(), vec!["fs.v1"]);
    }

    #[test]
    fn accept_caps_hook_is_rejected_with_pointer() {
        // The accept push is retired; the opt-in must fail loudly with
        // the migration pointer, not parse into a hook nobody serves.
        let yaml = "id: x\nname: X\nversion: \"0\"\nruntime: { type: image, image: darude.local/t, command: [\"./x\"] }\nhooks: { accept_caps: true }\n";
        let err = parse(yaml).unwrap_err().to_string();
        assert!(err.contains("accept_caps"), "{err}");
        assert!(err.contains("Self.held"), "error must point at the pull path: {err}");
        // An explicit false still parses (the field exists only for
        // the refusal).
        let yaml = "id: x\nname: X\nversion: \"0\"\nruntime: { type: image, image: darude.local/t, command: [\"./x\"] }\nhooks: { accept_caps: false }\n";
        assert!(parse(yaml).is_ok());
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
