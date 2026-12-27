// workspace-init — image entrypoint for a workspace/devcontainer grain.
//
// Wires the drop-ins onto an otherwise-normal devcontainer image:
//
//   1. git connection(s) — receive the bound `forgejo.v1` caps the
//      platform pushes via `requires: repos` (a `many` require) through
//      the session handshake. The only way caps reach a process in an
//      image grain: image-packaging swaps the rootfs, not the session ABI,
//      so something native (this) runs serve_sessions to receive them.
//
//   2. localhost git remote — serve those caps as git smart-HTTP (reusing
//      the forgejo-git-shim core), routed by `<name>`, so unmodified `git`
//      goes through the right cap with no credentials in the container.
//      A git `insteadOf` rule (written into ~/.gitconfig) also maps each
//      repo's canonical forgejo URL onto its loopback shim URL, so a
//      clone/submodule URL copied from the forge web UI resolves through
//      the cap too — a pre-dial textual rewrite, so the canonical https://
//      is never spoken (no TLS, no creds); see `write_insteadof`.
//
//   3. persistent home + pre-clone — HOME is moved onto the bound state
//      dir (the image rootfs is overlay-ephemeral), seeded once from the
//      image's baked home, so the whole ~ survives hibernation. Each repo
//      is cloned into ~/repos/<name>, so the human lands in a ready,
//      durable working tree.
//
//   4. discovery — names come from the binding label (grain-per-repo's
//      forgejo "owner/repo" is a constant dummy, so we don't use it); the
//      set is at GET 127.0.0.1:9419/_darude/repos and in $DARUDE_REPOS.
//
//   5. terminal UI — launch ttyd in the repos dir; the platform bridges
//      $DARUDE_HTTP_SOCKET to its port.
//
//   6. workspace.v1 — provide a programmatic process launcher on the same
//      session (see `workspace` + `process` modules). A holder of the
//      workspace.v1 cap can launch a command and drive/observe it through
//      the returned Process handle (info/attach/write/signal/wait). Output
//      streams over the shared TextWriter sink. Because this is an image
//      grain with no static manifest, the provide is declared dynamically
//      in the SessionProvides the factory returns — there's no app.yaml.
//      Launches are pipe-backed by default or PTY-backed (req.pty), with
//      live resize on the latter. ttyd (5) stays the default UI alongside.

mod bridge;
mod process;
mod pty;
mod publish;
mod workspace;

use anyhow::{anyhow, Result};
use capnp::capability::FromClientHook;
use darude_forgejo_git_shim::{forgejo_v1, serve, RepoEntry, Repos};
use darude_runtime::rights;
use darude_runtime::sessions::{
    serve_grain, GrainProfile, SessionContext, SessionFactory, SessionProvides, SlotDecl,
};
use darude_runtime::watch::WatchSet;
use darude_runtime::workspace_v1;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::process::ProcessManager;
use crate::workspace::{exit_hit, WatchScope, Watches, WorkspaceV1Impl, WATCH_POLL_INTERVAL};

const GIT_LISTEN: &str = "127.0.0.1:9419";
const GIT_BASE: &str = "http://127.0.0.1:9419";

/// Subcommand ttyd invokes us under to act as the per-tab workspace.v1
/// bridge (see `bridge`).
const PTY_BRIDGE_ARG: &str = "__pty-bridge";

/// Where workspace.v1 is served for in-grain consumers (the ttyd bridge).
fn local_socket_path() -> PathBuf {
    let dir = std::env::var("DARUDE_STATE_DIR").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(dir).join("workspace.v1.sock")
}

fn repos_file() -> String {
    std::env::var("DARUDE_REPOS").unwrap_or_else(|_| "/tmp/darude-repos.json".to_string())
}

/// Repos dir: ~/repos, where ~ is the persisted home (see `setup_home`),
/// so clones survive restart/hibernation.
fn repos_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/root".into())).join("repos")
}

/// Move HOME onto the bound (persistent) state dir so the whole home —
/// dotfiles, shell history, ~/.gitconfig, ~/repos, tool caches — survives
/// hibernation, since the image rootfs is overlay-ephemeral. On first boot
/// the persistent home is empty, so seed it from the image's baked home
/// (.bashrc etc.); thereafter the persistent copy shadows the image's,
/// exactly like a named volume over a populated dir. Runs before the async
/// runtime so the env mutation is single-threaded; all child processes
/// (git, ttyd) then inherit the persistent HOME.
/// Make the image's /etc match the sandbox the grain actually runs in.
///
/// Two things bite every interactive user and agent otherwise:
///
///  * **hostname resolution.** The OCI hostname isn't in /etc/hosts, so
///    anything that resolves its own host (sudo, most notably) stalls and
///    warns "unable to resolve host".
///  * **apt vs. the egress proxy.** A grain has NO DNS — it lives in an
///    empty netns and reaches the network only through the platform's
///    forward proxy on $HTTP_PROXY. apt doesn't honor the env var
///    reliably (it wants Acquire::*::Proxy), and `sudo` strips the env
///    entirely, so `sudo apt update` fails with "Temporary failure
///    resolving archive.ubuntu.com" — which reads like no network at all
///    rather than "use the proxy". Write the apt config so apt works out
///    of the box, for humans and agents alike.
fn setup_etc() {
    let host = std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "grain".to_string());
    let hosts = std::fs::read_to_string("/etc/hosts").unwrap_or_default();
    if !hosts.split_whitespace().any(|w| w == host) {
        let line = format!("127.0.1.1\t{host}\n");
        let updated = if hosts.is_empty() {
            format!("127.0.0.1\tlocalhost\n{line}")
        } else {
            format!("{hosts}{line}")
        };
        if let Err(e) = std::fs::write("/etc/hosts", updated) {
            tracing::warn!("workspace-init: /etc/hosts: {e}");
        }
    }

    let proxy = std::env::var("HTTP_PROXY")
        .or_else(|_| std::env::var("http_proxy"))
        .or_else(|_| std::env::var("HTTPS_PROXY"))
        .or_else(|_| std::env::var("https_proxy"))
        .unwrap_or_default();
    if proxy.is_empty() {
        return; // no egress granted; nothing to configure
    }
    let conf = format!(
        "// Written by workspace-init: a grain has no DNS and reaches the\n\
         // network only through the platform's audited forward proxy.\n\
         Acquire::http::Proxy \"{proxy}\";\n\
         Acquire::https::Proxy \"{proxy}\";\n\
         // apt sandboxes its methods by dropping to the _apt user, which\n\
         // in a grain leaves it unable to exec gpgv (\"Could not execute\n\
         // 'gpgv'\" -> \"repository is not signed\") and unable to chmod its\n\
         // own lists dir. The grain IS the boundary here — a uid inside the\n\
         // sandbox buys nothing — so run apt's methods as root and keep\n\
         // signature verification working.\n\
         APT::Sandbox::User \"root\";\n"
    );
    let dir = std::path::Path::new("/etc/apt/apt.conf.d");
    if dir.is_dir() {
        if let Err(e) = std::fs::write(dir.join("99-darude-proxy"), conf) {
            tracing::warn!("workspace-init: apt proxy conf: {e}");
        }
    }
}

fn setup_home() {
    let state = std::env::var("DARUDE_STATE_DIR").unwrap_or_else(|_| "/darude/state".into());
    let persist = format!("{state}/home");
    let orig = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
    if !Path::new(&persist).exists() {
        if let Err(e) = std::fs::create_dir_all(&persist) {
            tracing::warn!("workspace-init: create {persist}: {e}");
        } else if orig != persist && Path::new(&orig).is_dir() {
            // Seed dotfiles from the image's home (cp -a preserves
            // perms/symlinks/hidden files).
            let _ = std::process::Command::new("cp")
                .args(["-a", &format!("{orig}/."), &persist])
                .status();
        }
    }
    // Present the persistent home at the image's NATIVE home path
    // (/root, /home/vscode, …) by replacing that path with a symlink to
    // the state dir. Everything then reads and writes normal-looking
    // paths — `~` resolves to /root, tools that hardcode $HOME's
    // conventional location work, and the ugly /darude/state/home never
    // surfaces in a prompt or a config file — while the bytes still live
    // on the durable bind. A real bind mount would be nicer, but mount(2)
    // needs CAP_SYS_ADMIN, which is not self-service (manifest.rs).
    //
    // Symlink swap only when `orig` isn't already the link we want: the
    // seed above copied its contents to `persist`, so removing it loses
    // nothing, and a second boot finds the symlink already in place.
    let mut home = persist.clone();
    if orig != persist {
        let orig_path = Path::new(&orig);
        let already =
            std::fs::read_link(orig_path).map(|t| t == Path::new(&persist)).unwrap_or(false);
        if already {
            home = orig.clone();
        } else {
            let replaceable = orig_path.is_dir() && !orig_path.is_symlink();
            let removed = if replaceable {
                std::fs::remove_dir_all(orig_path).is_ok()
            } else {
                !orig_path.exists()
            };
            if removed {
                match std::os::unix::fs::symlink(&persist, orig_path) {
                    Ok(()) => home = orig.clone(),
                    // Fall back to the state path: an un-symlinkable home
                    // is cosmetic, not fatal.
                    Err(e) => tracing::warn!("workspace-init: symlink {orig} -> {persist}: {e}"),
                }
            }
        }
    }
    std::env::set_var("HOME", &home);
    // Pin the discovery hints into our own env (still single-threaded here)
    // so every child inherits them — both ttyd and the shells the
    // ProcessManager launches for workspace.v1 / the ttyd bridge.
    std::env::set_var("DARUDE_GIT_BASE", GIT_BASE);
    std::env::set_var("DARUDE_REPOS", repos_file());
    std::env::set_var("WORKSPACE_LOCAL_SOCKET", local_socket_path());
}

/// Make a binding label safe as a single URL/path segment (the `<name>`).
fn sanitize(label: &str) -> String {
    let s: String = label
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '-' })
        .collect();
    let s = s.trim_matches(|c| c == '-' || c == '.').to_string();
    if s.is_empty() {
        "repo".to_string()
    } else {
        s
    }
}

/// Build a repo entry from its cap. Returns the entry plus the repo's
/// canonical forgejo URL(s) (its `cloneUrl` and `htmlUrl`, as the forge
/// presents them in its web UI — `https://<grain-host>/…`), which seed the
/// git `insteadOf` rewrites in `write_insteadof`. The default branch is
/// cosmetic (discovery); name is the already-resolved unique label.
async fn repo_entry(name: String, cap: forgejo_v1::Client) -> (RepoEntry, Vec<String>) {
    let mut default_branch = String::new();
    let mut canonical = Vec::new();
    if let Ok(reply) = cap.get_repo_request().send().promise.await {
        if let Ok(repo) = reply.get().and_then(|r| r.get_repo()) {
            if let Some(s) = repo.get_default_branch().ok().and_then(|t| t.to_str().ok()) {
                default_branch = s.to_string();
            }
            // cloneUrl (…/repo.git) and htmlUrl (…/repo) — both are
            // canonical external prefixes a user might clone/submodule.
            // git's longest-prefix match makes carrying both safe (the
            // .git rule wins for the .git form).
            for u in [repo.get_clone_url(), repo.get_html_url()]
                .into_iter()
                .filter_map(|r| r.ok())
                .filter_map(|t| t.to_str().ok())
            {
                let u = u.trim();
                if !u.is_empty() {
                    canonical.push(u.to_string());
                }
            }
        }
    }
    let clone_url = format!("{GIT_BASE}/{name}.git");
    (RepoEntry { name, default_branch, clone_url, cap }, canonical)
}

/// Marker header for the managed git-config include — also how we detect
/// "already wired" without re-parsing.
const INSTEADOF_HEADER: &str =
    "# Managed by darude workspace-init — regenerated each boot. Do not edit.\n\
     # Maps each repo's canonical forgejo URL to its credential-free loopback\n\
     # git shim, so canonical clone/submodule URLs resolve through the cap with\n\
     # no network hop and no credentials.\n";

/// Render the `url.<shim>.insteadOf = <canonical>` config body. `rewrites`
/// is `(shim_clone_url, [canonical_url, …])` per repo. Pure (no I/O) so it
/// can be unit-tested.
fn insteadof_config(rewrites: &[(String, Vec<String>)]) -> String {
    let mut body = String::from(INSTEADOF_HEADER);
    for (shim, canonical) in rewrites {
        for c in canonical {
            let c = c.trim();
            if c.is_empty() {
                continue;
            }
            // Section name is the *replacement*; the value is the prefix to
            // match. So a URL starting with `c` is rewritten to `shim`.
            body.push_str(&format!("[url \"{shim}\"]\n\tinsteadOf = {c}\n"));
        }
    }
    body
}

fn home_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/root".into()))
}

/// (Re)write the managed `insteadOf` include and ensure ~/.gitconfig pulls
/// it in. The include file is wholly ours (overwritten every bind, so a
/// rebind's URLs are always current); the `[include]` line is appended to
/// ~/.gitconfig once, never touching the user's own config. No-op when
/// there's nothing to rewrite.
fn write_insteadof(rewrites: &[(String, Vec<String>)]) {
    if rewrites.iter().all(|(_, c)| c.is_empty()) {
        return;
    }
    let inc = home_dir().join(".config/git/darude-insteadof.inc");
    if let Some(parent) = inc.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            tracing::warn!("workspace-init: create {}: {e}", parent.display());
            return;
        }
    }
    if let Err(e) = std::fs::write(&inc, insteadof_config(rewrites)) {
        tracing::warn!("workspace-init: write {}: {e}", inc.display());
        return;
    }
    // Wire the include into ~/.gitconfig, idempotently (absolute path so it
    // resolves regardless of git's cwd).
    let gitconfig = home_dir().join(".gitconfig");
    let inc_str = inc.to_string_lossy().into_owned();
    let existing = std::fs::read_to_string(&gitconfig).unwrap_or_default();
    if existing.contains(&inc_str) {
        return;
    }
    let mut out = existing;
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!("[include]\n\tpath = {inc_str}\n"));
    if let Err(e) = std::fs::write(&gitconfig, out) {
        tracing::warn!("workspace-init: update {}: {e}", gitconfig.display());
    }
}

/// Clone any not-yet-present repos into the persistent repos dir. Idempotent
/// across restarts: existing trees are left alone (the clone URL is stable).
async fn preclone(dir: &Path, repos: &[(String, String)]) {
    for (name, clone_url) in repos {
        let target = dir.join(name);
        // A real clone (has .git) is left untouched across restarts. A
        // bare leftover dir — a clone that died mid-flight, or the
        // remnant of a racing handshake's attempt — must not mask the
        // retry, so only an empty one is swept; anything else is the
        // user's and gets a warning instead.
        if target.join(".git").exists() {
            continue;
        }
        if target.exists() {
            match std::fs::remove_dir(&target) {
                Ok(()) => {}
                Err(_) => {
                    tracing::warn!(%name, "workspace-init: {} exists without .git; leaving it", target.display());
                    continue;
                }
            }
        }
        // Retry a few times: the very first fetch as a fresh principal
        // can race the forge's collaborator reconcile (best-effort, in
        // the auth path), which converges one request later.
        for attempt in 1..=3u32 {
            match tokio::process::Command::new("git")
                .args(["clone", clone_url, &target.to_string_lossy()])
                .env("GIT_TERMINAL_PROMPT", "0")
                .status()
                .await
            {
                Ok(s) if s.success() => {
                    tracing::info!(%name, "workspace-init: cloned");
                    break;
                }
                Ok(s) if attempt < 3 => {
                    tracing::info!(%name, "workspace-init: clone attempt {attempt} failed ({s}); retrying");
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
                Ok(s) => tracing::warn!(%name, "workspace-init: clone failed: {s}"),
                Err(e) => {
                    tracing::warn!(%name, "workspace-init: clone spawn failed: {e}");
                    break;
                }
            }
        }
    }
}

fn main() -> Result<()> {
    // ttyd runs us as a per-tab workspace.v1 bridge; that mode shares no
    // setup with the init path (and must keep stdout clean for the
    // terminal — no tracing), so branch before anything else.
    let called_as = std::env::args().next().unwrap_or_default();
    if Path::new(&called_as).file_name().is_some_and(|n| n == "darude-publish") {
        std::process::exit(publish::run());
    }
    if std::env::args().nth(1).as_deref() == Some(PTY_BRIDGE_ARG) {
        let code = bridge::run()?;
        std::process::exit(code);
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    // Persist HOME on the bound state dir before any async/threads.
    setup_home();
    setup_etc();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let repos = Repos::new();
        let repos_file = repos_file();
        let repos_dir = repos_dir();
        let _ = std::fs::create_dir_all(&repos_dir);
        // Empty list so `cat $DARUDE_REPOS` works before bind.
        let _ = std::fs::write(&repos_file, repos.discovery_json());

        // Shared process manager backing the provided workspace.v1 cap:
        // one registry per grain. Launches default to HOME (the shell a
        // human opens starts there too); ~/repos is a cd away and may be
        // empty when no forgejo caps are bound.
        let mgr = ProcessManager::new(home_dir());

        // Durable exit watches: persisted rows reload cap-less; each is
        // re-armed via Self.restore at the next handshake. The probe is a
        // registry lookup (Sync, in-memory), so the WatchSet (Rc, !Send)
        // stays on this LocalSet with serve_sessions while the poller reads
        // through the manager's thread-safe API. An unknown id means the
        // grain restarted and the child died with it — fire once as lost.
        let watches: Watches =
            WatchSet::load("workspace.exited", darude_runtime::watch::default_run_dir());
        {
            let mgr_w = mgr.clone();
            tokio::task::spawn_local(watches.clone().poll_loop(
                WATCH_POLL_INTERVAL,
                move |scope: WatchScope, _cursor| {
                    let mgr = mgr_w.clone();
                    async move { Ok(exit_hit(&scope, mgr.state(&scope.process_id))) }
                },
            ));
        }

        // Serve workspace.v1 on a local socket for in-grain consumers — the
        // ttyd bridge dials this to launch each tab's shell as a managed
        // PTY process. Its launches are attributed to "local".
        {
            let mgr_l = mgr.clone();
            let watches_l = watches.clone();
            let sock = local_socket_path();
            tokio::task::spawn_local(async move {
                if let Err(e) = workspace::serve_local(&sock, mgr_l, "local".into(), watches_l).await
                {
                    tracing::warn!("workspace-init: local workspace.v1 serve ended: {e}");
                }
            });
        }

        // The publish.v1 cap, for `darude-publish` to reach from the shell.
        let publisher: publish::Slot = Default::default();
        {
            let slot = publisher.clone();
            tokio::task::spawn_local(async move {
                if let Err(e) = publish::serve_local(&publish::socket_path(), slot).await {
                    tracing::warn!("workspace-init: publish socket ended: {e}");
                }
            });
        }

        // (1)+(3)+(4) Receive caps, resolve unique names, publish + pre-clone.
        // (6) Provide workspace.v1 on the same session so a holder can
        //     launch + observe processes in this grain.
        let repos_f = repos.clone();
        let file_f = repos_file.clone();
        let dir_f = repos_dir.clone();
        let mgr_f = mgr.clone();
        let watches_f = watches.clone();
        let publisher_f = publisher.clone();
        let factory: SessionFactory = Rc::new(move |sctx: SessionContext| {
            let (repos, file, dir) = (repos_f.clone(), file_f.clone(), dir_f.clone());
            let mgr = mgr_f.clone();
            let watches = watches_f.clone();
            let publisher = publisher_f.clone();
            let principal = sctx.principal.username.clone();
            // observe = read-only (list/info/attach, plus reading the
            // tree: readFile/readLines/search/glob); control gates the
            // mutating surface (launch/exec/writeFile/write/signal/resize). A
            // read-only holder — the monitor, or an explorer subagent
            // holding an attenuated cap — never gets launch/kill. `owner` is
            // the whole-grain right owner sessions carry (the shell
            // console dispatches an owner's calls under it), so it
            // implies control — the forgejo bridge's write||owner
            // convention.
            let allow_control = rights::allows(&sctx.rights, "control");
            Box::pin(async move {
                let mut requires = sctx.requires;
                // Re-arm persisted watches: re-derive each saved
                // token's durable Trigger via Self.restore (the
                // pushed `restored` re-vend is retired).
                if let Some(sc) =
                    requires.take::<darude_runtime::self_::Client>("self")
                {
                    watches.rearm_from_self(&sc).await;
                    // Initial bindings are a PULL: the handshake pushes
                    // only the platform-synth bootstrap; the `repos`
                    // slot merges in from Self.held() before the
                    // take_all below.
                    requires.pull_from_self(&sc).await;
                }
                if let Some(p) = requires.take::<darude_runtime::publisher::Client>("publish") {
                    *publisher.borrow_mut() = Some(p);
                }
                let bound = requires.take_all::<forgejo_v1::Client>("repos");
                if !bound.is_empty() {
                    // Unique names from the binding labels (dedup defensively).
                    let mut seen = HashSet::new();
                    let mut entries = Vec::with_capacity(bound.len());
                    let mut rewrites: Vec<(String, Vec<String>)> = Vec::new();
                    for (label, cap) in bound {
                        let base = sanitize(&label);
                        let mut name = base.clone();
                        let mut n = 2;
                        while !seen.insert(name.clone()) {
                            name = format!("{base}-{n}");
                            n += 1;
                        }
                        let (entry, canonical) = repo_entry(name, cap).await;
                        if !canonical.is_empty() {
                            rewrites.push((entry.clone_url.clone(), canonical));
                        }
                        entries.push(entry);
                    }
                    let to_clone: Vec<(String, String)> =
                        entries.iter().map(|e| (e.name.clone(), e.clone_url.clone())).collect();
                    repos.replace(entries);
                    if let Err(e) = std::fs::write(&file, repos.discovery_json()) {
                        tracing::warn!("workspace-init: write {file}: {e}");
                    }
                    // Map canonical forgejo URLs → loopback shim before the
                    // pre-clone, so submodule URLs resolve during it too.
                    write_insteadof(&rewrites);
                    tracing::info!(count = repos.len(), "workspace-init: bound repos");
                    // Clone off the handshake path.
                    tokio::task::spawn_local(async move { preclone(&dir, &to_clone).await });
                }
                let ws = WorkspaceV1Impl::new(mgr, principal, allow_control, watches);
                let cap: workspace_v1::Client = capnp_rpc::new_client(ws);
                Ok(SessionProvides::new().add("workspace.v1", cap.into_client_hook()))
            })
        });
        tokio::task::spawn_local(async move {
            let profile = GrainProfile {
                // The git connections — code-declared (the manifest
                // exit); forgejo grains are offered in via the
                // powerbox (read → clone, write → push).
                slots: vec![SlotDecl {
                    name: "repos".into(),
                    interface: "forgejo.v1".into(),
                    // Minimum a binding needs: read binds-and-clones;
                    // a read+write cap still pushes. Declaring write
                    // here would make read-only repos unbindable.
                    rights: vec!["read".into()],
                    many: true,
                    doc: "forgejo repos served as local git remotes".into(),
                }],
                ..Default::default()
            };
            if let Err(e) = serve_grain(factory, profile).await {
                tracing::warn!("workspace-init: serve_grain ended: {e}");
            }
        });

        // (2) Serve the caps as localhost git remotes + discovery endpoint.
        let listener = tokio::net::TcpListener::bind(GIT_LISTEN)
            .await
            .map_err(|e| anyhow!("bind {GIT_LISTEN}: {e}"))?;
        tracing::info!(listen = GIT_LISTEN, "workspace-init: git smart-HTTP + discovery ready");
        let repos_s = repos.clone();
        tokio::task::spawn_local(async move {
            if let Err(e) = serve(listener, repos_s).await {
                tracing::warn!("workspace-init: git server ended: {e}");
            }
        });

        // (5) Launch ttyd as the grain UI. Instead of running bash directly,
        // ttyd runs us as the workspace.v1 bridge (PTY_BRIDGE_ARG): each tab
        // becomes a managed PTY process, so the human's terminal is itself a
        // workspace.v1 process (observable via list/attach, attributed). The
        // platform bridges $DARUDE_HTTP_SOCKET -> 127.0.0.1:<port>; discovery
        // hints + the local socket path reach the shell via inherited env.
        let port = std::env::var("WORKSPACE_TTYD_PORT").unwrap_or_else(|_| "7681".into());
        let self_exe = std::env::current_exe()
            .map_err(|e| anyhow!("resolve own exe for ttyd bridge: {e}"))?;
        let self_exe = self_exe.to_string_lossy().into_owned();
        // `-t disableLeaveAlert=true`: ttyd's frontend registers a
        // `beforeunload` handler while its socket is open, so tearing the
        // frame down pops the browser's "Changes you made may not be
        // saved" dialog. Inside the shell that fires on every tab switch
        // (the grain iframe is unmounted), and it is a false alarm: the
        // bridge's shell is a workspace.v1 process that outlives the
        // WebSocket, and the next connection reattaches to it with the
        // scrollback replayed (see bridge.rs). Nothing is lost, so don't
        // ask.
        let mut child = tokio::process::Command::new("ttyd")
            .args([
                "-W",
                "-p",
                &port,
                "-i",
                "0.0.0.0",
                "-t",
                "disableLeaveAlert=true",
                &self_exe,
                PTY_BRIDGE_ARG,
            ])
            // Open in HOME, not ~/repos: repos may be empty (no forgejo
            // caps bound), and HOME is the durable dir a user expects a
            // shell to start in. `cd ~/repos` is one command away.
            .current_dir(home_dir())
            .spawn()
            .map_err(|e| anyhow!("spawn ttyd (is it baked into the image?): {e}"))?;
        tracing::info!(
            %port,
            "workspace-init: launched ttyd (workspace.v1 bridge) in {}; repos at {GIT_BASE}/_darude/repos",
            repos_dir.display()
        );

        // ttyd is the foreground process; when it exits, the grain is done.
        let status = child.wait().await?;
        Err(anyhow!("ttyd exited: {status}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_makes_single_url_segment() {
        assert_eq!(sanitize("acme/web"), "acme-web");
        assert_eq!(sanitize("My Repo!"), "My-Repo");
        assert_eq!(sanitize("--weird--"), "weird");
        assert_eq!(sanitize(""), "repo");
        assert_eq!(sanitize("///"), "repo");
        assert_eq!(sanitize("keep.dots_and-dashes"), "keep.dots_and-dashes");
    }

    #[test]
    fn insteadof_maps_canonical_to_shim() {
        let shim = "http://127.0.0.1:9419/web.git".to_string();
        let rewrites = vec![(
            shim.clone(),
            vec![
                "https://grain-host.example/forgejo.grain/repo.git".to_string(),
                "https://grain-host.example/forgejo.grain/repo".to_string(),
            ],
        )];
        let cfg = insteadof_config(&rewrites);
        assert!(cfg.starts_with(INSTEADOF_HEADER), "keeps the managed-file marker");
        // Section name is the replacement (shim); value is the prefix to match.
        assert!(cfg.contains(&format!(
            "[url \"{shim}\"]\n\tinsteadOf = https://grain-host.example/forgejo.grain/repo.git\n"
        )));
        // Both the .git and bare forms are present; git's longest-prefix
        // match means the .git rule wins for the .git URL, so carrying the
        // shorter bare-form rule can't corrupt a .git clone.
        assert!(cfg.contains("insteadOf = https://grain-host.example/forgejo.grain/repo\n"));
    }

    #[test]
    fn insteadof_skips_blank_canonical() {
        let rewrites = vec![(
            "http://127.0.0.1:9419/web.git".to_string(),
            vec!["".to_string(), "  ".to_string()],
        )];
        let cfg = insteadof_config(&rewrites);
        // Only the header — nothing to rewrite.
        assert_eq!(cfg, INSTEADOF_HEADER);
        assert!(!cfg.contains("[url"));
    }

    #[test]
    fn insteadof_one_block_per_canonical_across_repos() {
        let rewrites = vec![
            (
                "http://127.0.0.1:9419/a.git".to_string(),
                vec!["https://h1/forgejo.grain/repo.git".to_string()],
            ),
            (
                "http://127.0.0.1:9419/b.git".to_string(),
                vec!["https://h2/forgejo.grain/repo.git".to_string()],
            ),
        ];
        let cfg = insteadof_config(&rewrites);
        assert_eq!(cfg.matches("[url ").count(), 2);
        assert!(cfg.contains("[url \"http://127.0.0.1:9419/a.git\"]"));
        assert!(cfg.contains("[url \"http://127.0.0.1:9419/b.git\"]"));
    }
}
