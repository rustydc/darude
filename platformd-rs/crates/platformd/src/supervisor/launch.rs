// Cold-start path: start_instance, the gVisor/crun command builders,
// OCI spec + rootfs staging helpers, and the log-tailing task.

use super::*;

impl Supervisor {
    /// Bind (once) the ABI v2 platform.sock for `instance_id` and
    /// serve registrations on it. The ready callback gates on
    /// http.sock for HTTP grains — registration says "RPC init done";
    /// the shell's proxy still needs the HTTP surface before the
    /// grain is usefully Ready.
    fn ensure_platform_listener(
        self: &Rc<Self>,
        instance_id: &str,
        sock: std::path::PathBuf,
        grain: &GrainConfig,
    ) {
        if self.platform_listeners.borrow().contains_key(instance_id) {
            return;
        }
        let pool = self.sessions.clone();
        let broker = self.broker.clone();
        let resolver = self.sessions.requires_resolver();
        let http_sock = sock.with_file_name("http.sock");
        let sup = self.clone();
        let id = instance_id.to_string();
        // The listener outlives any one boot, and an update can change the
        // manifest between boots: ask the running boot, not the first one.
        let first = grain.clone();
        let sup_g = self.clone();
        let id_g = id.clone();
        let grain_now: Rc<dyn Fn() -> GrainConfig> = Rc::new(move || {
            sup_g.state.borrow().get(&id_g).map_or_else(|| first.clone(), |s| s.grain.clone())
        });
        let grain_at_ready = grain_now.clone();
        let on_ready: Rc<dyn Fn()> = Rc::new(move || {
            let sup = sup.clone();
            let id = id.clone();
            let http_sock = http_sock.clone();
            let has_http = grain_has_http(&grain_at_ready());
            tokio::task::spawn_local(async move {
                if has_http {
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
                    while !http_sock.exists() && tokio::time::Instant::now() < deadline {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
                sup.mark_ready(&id);
            });
        });
        // Identity provisioning for `embodied: true` grains: the
        // registration response carries a Principal built over the
        // Self machinery (docs/grain-abi-v2.md, "Principal"). The
        // closure captures the supervisor context grain_v2 must not
        // know about; a non-embodied manifest yields None (null field).
        let sup_p = self.clone();
        let id_p = instance_id.to_string();
        let mk_principal: crate::rpc::grain_v2::PrincipalFactory = Rc::new(move || {
            if !grain_now().embodied {
                return None;
            }
            let starter: Rc<dyn crate::rpc::InstanceStarter> =
                Rc::new(super::SupervisorStarter { sup: sup_p.clone() });
            // Anchor sever on the platform:self grant when one exists
            // (an embodied grain typically declares the self require);
            // "" = an anchorless handle (never severed).
            let authority = sup_p
                .broker
                .list_capabilities_for_subject(&id_p)
                .unwrap_or_default()
                .iter()
                .find(|r| r.display_tag.as_deref() == Some("platform:self"))
                .map(|r| r.id.clone())
                .unwrap_or_default();
            Some(crate::rpc::principal::principal_hook(crate::rpc::self_cap::SelfImpl {
                db: sup_p.broker.db(),
                broker: sup_p.broker.clone(),
                sessions: sup_p.sessions.clone(),
                starter,
                subject_id: id_p.clone(),
                principal: crate::rpc::session_pool::PrincipalKey::anonymous(),
                authority_cap_id: authority,
                session_id: "platform-channel".to_string(),
                rights: Vec::new(),
                synth: Some(crate::rpc::self_cap::SynthCtx {
                    data_dir: sup_p.data_dir.clone(),
                    cmd_tx: sup_p.cmd_tx(),
                    events: sup_p.snapshot.bus().cloned(),
                    public_scheme: sup_p.public_scheme.clone(),
                    public_host: sup_p.public_host.clone(),
                    volume_watch: Some(sup_p.volume_watch()),
                }),
            }))
        });
        let id2 = instance_id.to_string();
        let listener = tokio::task::spawn_local(async move {
            if let Err(e) = crate::rpc::grain_v2::serve_platform_sock(
                sock,
                id2.clone(),
                pool,
                broker,
                resolver,
                on_ready,
                mk_principal,
            )
            .await
            {
                tracing::warn!(instance = %id2, "platform.sock listener ended: {e}");
            }
        });
        self.platform_listeners
            .borrow_mut()
            .insert(instance_id.to_string(), listener.abort_handle());
    }

    pub async fn start_instance(self: &Rc<Self>, row: AppInstanceRow) -> Result<()> {
        // Fail fast, never block: the command loop runs StartInstance
        // inline, and the Resume command that releases a hold flows
        // through that same loop — waiting here would deadlock it.
        // Wake-on-call paths that can afford to wait go through
        // ensure_running, which parks on the hold instead.
        if self.maintenance_held(&row.id) {
            return Err(anyhow!(
                "instance {} is quiesced for backup/restore; try again when it finishes",
                row.id
            ));
        }
        if let Some(existing) = self.state.borrow().get(&row.id) {
            match *existing.status.borrow() {
                InstanceStatus::Ready | InstanceStatus::Starting => return Ok(()),
                _ => {}
            }
            // Crash-loop backoff. A grain that dies seconds into every boot
            // (workspace: ttyd exits, and ttyd IS the foreground process)
            // would otherwise be restarted instantly and forever — the
            // shell's wake page re-requests it the moment the reap marks it
            // Stopped, so each cycle re-runs skopeo/umoci on a ~1GB image.
            // After CRASH_LOOP_THRESHOLD consecutive short-lived boots,
            // refuse to start until the cooldown elapses; a boot that
            // survives longer than CRASH_LOOP_MIN_UPTIME clears the count
            // (see mark_short_boot in the reap task).
            let strikes = existing.crash_strikes.get();
            if strikes >= CRASH_LOOP_THRESHOLD {
                if let Some(since) = existing.last_crash_at.get().map(|t| t.elapsed()) {
                    if since < CRASH_LOOP_COOLDOWN {
                        let wait = CRASH_LOOP_COOLDOWN - since;
                        return Err(anyhow!(
                            "instance {} is crash-looping ({strikes} short-lived boots); \
                             cooling down for another {}s — see the grain log for the cause",
                            row.id,
                            wait.as_secs() + 1
                        ));
                    }
                    // Cooldown served: allow one probe boot.
                    existing.crash_strikes.set(0);
                }
            }
        }

        let release = self.release_of(&row)?;
        let manifest = self.load_manifest(&row)?;
        // Pin the release's image, so the bytes are verified even though a
        // first-party manifest can't carry a digest of its own.
        // (No digest and still no archive: let staging name the missing file.)
        let runtime = &manifest.grain.runtime;
        let image = match &release {
            Some(r) if r.image_digest.is_some() || r.has_archive(runtime) => {
                r.pinned_image(runtime.image())?
            }
            _ => runtime.image().to_string(),
        };
        // The package's one grain; the row's grain_id must agree.
        if manifest.grain.id != row.grain_id {
            return Err(anyhow!(
                "instance {} references grain `{}` not in package manifest {}",
                row.id,
                row.grain_id,
                manifest.id
            ));
        }
        let grain = manifest.grain.clone();
        let app_dir_rel = self.locate_app_dir(&row)?;
        let run_dir = self.data_dir.join("instances").join(&row.id).join("run");
        std::fs::create_dir_all(&run_dir)?;
        let http_socket_path =
            if grain_has_http(&grain) { Some(run_dir.join("http.sock")) } else { None };
        if let Some(p) = &http_socket_path {
            let _ = std::fs::remove_file(p);
        }
        // State-template builds are ordinary boots denied their instance
        // inputs (docs/grain-templates.md): egress is forced off (and the
        // synthetic build id has no grant rows, so requires resolve to
        // nothing) — the build can only do package-generic init.
        let is_template_build = self.template_builds.borrow().contains(&row.id);
        // A manifest updated in place may have gained a `self.v1` require
        // since install; mint its grant so the grain can pull its wiring.
        if !is_template_build {
            if let Err(e) = crate::install::ensure_self_caps(&self.broker, &row.id, &grain) {
                tracing::warn!(instance = %row.id, "ensure Self grants: {e:#}");
            }
        }
        let egress = grain_egress(&grain) && !is_template_build;
        // The per-grain egress UDS: bound on the host by the forward
        // proxy (below), bind-mounted into the grain's run dir, reached
        // from inside the netns via the injected egress bridge.
        let egress_sock = run_dir.join("egress.sock");
        let _ = std::fs::remove_file(&egress_sock);
        // Clear any stale session.sock a pre-stage-3 boot of this
        // instance may have left in run/ (the v1 session ABI is
        // retired; nothing binds or dials it anymore).
        let _ = std::fs::remove_file(run_dir.join("session.sock"));

        let state = Rc::new(InstanceState {
            row: row.clone(),
            manifest: manifest.clone(),
            grain: grain.clone(),
            app_dir_rel: app_dir_rel.clone(),
            run_dir: run_dir.clone(),
            http_socket_path: http_socket_path.clone(),
            egress,
            status: RefCell::new(InstanceStatus::Starting),
            status_change: Notify::new(),
            last_seen_at: RefCell::new(std::time::Instant::now()),
            pid: RefCell::new(None),
            kill_deadline: RefCell::new(None),
            active_calls: RefCell::new(0),
            sigkilled: std::cell::Cell::new(false),
            // Resolved after the runtime is picked (below); plain-bwrap
            // grains get inner-process signalling for graceful stops.
            runsc_stop: RefCell::new(None),
            teardown: RefCell::new(None),
            last_exit: RefCell::new(None),
            crash_strikes: std::cell::Cell::new(0),
            last_crash_at: std::cell::Cell::new(None),
            log: Rc::new(crate::grain_log::GrainLog::open(
                &self.data_dir.join("instances").join(&row.id),
                self.snapshot.bus().cloned().map(|b| (b, row.id.clone())),
            )),
            started_at: std::time::Instant::now(),
            fuse_bridges: RefCell::new(Vec::new()),
            egress_proxy: RefCell::new(None),
            udp_listeners: RefCell::default(),
        });
        self.state.borrow_mut().insert(row.id.clone(), state.clone());
        self.push_snapshot(&row.id);

        // 1. env + argv.
        // Egress shape — two cases:
        //   - no egress      → empty netns, no proxy
        //   - egress         → empty netns; the grain reaches the network
        //     ONLY through the per-grain forward proxy on its
        //     bind-mounted UDS. Same allowlist, same SSRF filter, same
        //     audit stream for every grain.
        let proxied_egress = egress;

        // Isolation = trust class → concrete runtime (docs/isolation-tiers.md).
        // The admin owns the trust class (default gVisor; HostKernel by
        // digest-keyed grant); packaging is no longer an axis, since every
        // grain ships as one OCI image. Nothing an app author controls picks
        // the class.
        //
        // Rollout gate — flipped: the default trust class is Gvisor, governed
        // by the digest-keyed grant whitelist. Only an explicit
        // DARUDE_DEFAULT_ISOLATION=bwrap|hostkernel opts the platform back into
        // the legacy everything-host-kernel behavior (dev fast path, hosts
        // where runsc can't run) — the value names are kept for compatibility
        // with existing deployments and grant rows.
        let class = if darude_sandbox::gvisor_default(
            std::env::var("DARUDE_DEFAULT_ISOLATION").ok().as_deref(),
        ) {
            // The release this grain runs, which its app may have moved past.
            let digest = match &release {
                Some(r) => Some(r.digest.clone()),
                None => self.broker.content_digest_for_package(&row.package_id)?,
            };
            let granted = self.broker.privileged_tier_for_digest(digest.as_deref())?;
            TrustClass::from_grant(granted.as_deref())
        } else {
            // Legacy opt-out: every grain runs host-kernel (crun).
            TrustClass::HostKernel
        };
        let runtime = resolve(class);
        let state_dir_spec = PathBuf::from(&row.state_path);
        let run_dir_spec = run_dir.clone();
        let (state_base, run_base) = ("/darude/state".to_string(), "/darude/run".to_string());
        let mut env: Vec<(String, String)> = vec![
            ("DARUDE_STATE_DIR".into(), state_base.clone()),
            // The ephemeral (never-templated, never-cloned) side of the
            // split in docs/grain-templates.md — sockets, derived
            // secrets, pids. Scripts must not hardcode /darude/run.
            ("DARUDE_RUN_DIR".into(), run_base.clone()),
            ("DARUDE_INSTANCE_ID".into(), row.id.clone()),
        ];
        if !is_template_build {
            let mut udp_env = Vec::new();
            match crate::udp::prepare(&self.db, &row.id, &manifest, &run_dir, &mut udp_env) {
                Ok(slots) => {
                    env.extend(udp_env);
                    for listener in slots {
                        state.udp_listeners.borrow_mut().insert(
                            listener.slot.clone(),
                            super::AbortOnDrop(tokio::task::spawn_local(listener.run())),
                        );
                    }
                }
                Err(e) => tracing::warn!(instance=%row.id,"UDP ingress unavailable: {e:#}"),
            }
        }
        if http_socket_path.is_some() {
            env.push(("DARUDE_HTTP_SOCKET".into(), format!("{run_base}/http.sock")));
        }
        // Dial-in registration (docs/grain-abi-v2.md): for any grain
        // with a capnp surface, bind the per-grain platform.sock
        // BEFORE spawning and point the grain at it. The grain dials
        // and REGISTERS when its init is done — registration is
        // readiness. The surface itself is the signal; there is no
        // `abi:` knob.
        if grain_needs_rpc(&manifest.grain) {
            env.push(("DARUDE_PLATFORM_SOCKET".into(), format!("{run_base}/platform.sock")));
            self.ensure_platform_listener(&row.id, run_dir.join("platform.sock"), &grain);
        }
        // Inject the grain's public-facing host so apps can match
        // their self-referential URLs to what the browser will see.
        // Wave reads this in start.sh to rewrite reference.conf's
        // http_frontend_public_address; without it Wave's
        // server.config fallback is "localhost:9898" (its internal
        // Jetty bind) and the browser ends up trying to fetch from
        // the wrong host.
        if let Some(host) = &row.route_host {
            let grain_host = format!("{}.{}", host, self.public_host);
            env.push(("DARUDE_GRAIN_HOST".into(), grain_host.clone()));
            env.push(("DARUDE_GRAIN_URL".into(), format!("{}://{grain_host}", self.public_scheme)));
        }
        // Owner identity deliberately does NOT reach the grain's
        // environment. Grains are owner-agnostic: per-request identity
        // arrives as proxy headers, per-session identity as the
        // handshake Principal, and rights come from the grant. The
        // owner is a control-plane fact (instance_owners) the platform
        // uses (grain lists, open_owner_session) — never the app.

        // No DARUDE_TEMPLATE_BUILD env: a template build is an ordinary
        // boot (docs/grain-templates.md). The platform still
        // withholds the build's instance inputs — egress is forced off
        // above and the synthetic id has no grant rows — but the app runs
        // ONE flow and never branches on "am I a build?". `is_template_build`
        // stays a platform-only fact (egress off, longer readiness budget).

        // Proxied-egress grains: point standard proxy env vars at the
        // in-netns bridge listener (127.0.0.1:<EGRESS_PROXY_PORT>).
        // reqwest, the OpenAI/Anthropic SDKs, curl, etc. all honor these.
        // The grain does no DNS of its own — the proxy resolves — so
        // there's nothing to leak by a name→IP mismatch.
        if proxied_egress {
            let proxy = format!("http://127.0.0.1:{EGRESS_PROXY_PORT}");
            for k in
                ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy", "ALL_PROXY", "all_proxy"]
            {
                env.push((k.to_string(), proxy.clone()));
            }
            // Loopback never leaves the grain's netns, and grains do run
            // loopback services proxy-honoring clients must reach
            // directly — the workspace's git shim (git clones from
            // 127.0.0.1:9419) and ttyd. Without this, git/curl route
            // those through the egress proxy, whose SSRF guard refuses
            // loopback targets (403).
            for k in ["NO_PROXY", "no_proxy"] {
                env.push((k.to_string(), "localhost,127.0.0.1,::1".to_string()));
            }
            // UDP-capable clients (torrent stacks and anything else
            // that speaks SOCKS5 UDP ASSOCIATE) get the bridge's SOCKS
            // listener. Deliberately NOT wired into ALL_PROXY: plenty
            // of HTTP clients honor ALL_PROXY but can't speak SOCKS,
            // so this is an explicit opt-in env the app is configured
            // with. socks5h = the proxy resolves names; the grain
            // still does no DNS of its own.
            env.push((
                "DARUDE_SOCKS_PROXY".to_string(),
                format!("socks5h://127.0.0.1:{EGRESS_SOCKS_PORT}"),
            ));
        }

        // Substitute {{workspace}} → real workspace path in the
        // manifest's command. The Rust apps' manifests use this
        // placeholder so the manifest is checked in without an
        // absolute host path baked in.
        let workspace_str = self.workspace_root.to_string_lossy().into_owned();
        let raw_command = grain_command(&grain);
        let mut command: Vec<String> =
            raw_command.into_iter().map(|s| s.replace("{{workspace}}", &workspace_str)).collect();

        // Proxied-egress grains are launched under the egress bridge:
        // `darude-egress-bridge --listen 127.0.0.1:PORT --uds … -- <cmd>`.
        // The bridge becomes the sandbox entrypoint; the sandbox builder
        // binds its host path into /darude/bin. The inner grain command
        // is rewritten to reference the workspace under its in-sandbox
        // mount (/darude/workspace) since the builder only binds argv[0].
        // The grain runs under `darude-egress-bridge` (as PID 1) when it needs
        // proxied egress and/or platform-supplied HTTP ingress. Egress applies
        // to any grain with egress (compose included — the bridge sits
        // in the grain netns; containers reach it via slirp's
        // host-loopback gateway). Ingress applies to image
        // Ingress bridging is for a *foreign* app that serves HTTP on a TCP
        // port (declared via `runtime.port`) rather than binding
        // `$DARUDE_HTTP_SOCKET` itself. A native darude grain still binds
        // http.sock on its own (it speaks the grain ABI), so it declares no
        // port and is NOT bridged — only the socket env is injected, as for
        // any http grain.
        let image_ingress = grain.runtime.image_port().is_some();
        if proxied_egress || image_ingress {
            // One static (musl) bridge for every grain — a static binary runs
            // inside any image rootfs, so there's a single artifact, built by
            // scripts/build-egress-bridge-static.sh.
            let bridge_host = std::env::var("DARUDE_EGRESS_BRIDGE_STATIC").unwrap_or_else(|_| {
                format!(
                    "{workspace_str}/platformd-rs/target/\
                     x86_64-unknown-linux-musl/release/darude-egress-bridge"
                )
            });
            if !std::path::Path::new(&bridge_host).exists() {
                return Err(anyhow!(
                    "instance {}: grain bridge not found at {bridge_host} — build it with \
                     scripts/build-egress-bridge-static.sh (or set DARUDE_EGRESS_BRIDGE_STATIC)",
                    row.id
                ));
            }
            let inner: Vec<String> = command
                .into_iter()
                .map(|c| match c.strip_prefix(&workspace_str) {
                    Some(rest) => format!("/darude/workspace{rest}"),
                    None => c,
                })
                .collect();
            let mut wrapped = vec![bridge_host];
            if proxied_egress {
                wrapped.extend([
                    "--listen".to_string(),
                    format!("127.0.0.1:{EGRESS_PROXY_PORT}"),
                    "--socks".to_string(),
                    format!("127.0.0.1:{EGRESS_SOCKS_PORT}"),
                    "--uds".to_string(),
                    format!("{run_base}/egress.sock"),
                ]);
            }
            if image_ingress {
                let port = grain.runtime.image_port().expect("checked above");
                wrapped.extend([
                    "--http-sock".to_string(),
                    format!("{run_base}/http.sock"),
                    "--http-to".to_string(),
                    format!("127.0.0.1:{port}"),
                ]);
            }
            wrapped.push("--".to_string());
            wrapped.extend(inner);
            command = wrapped;
        }

        // Start the per-grain egress data plane before the grain comes
        // up. Bind the UDS synchronously (so the bridge never races a
        // not-yet-bound socket), then hand the listener to whichever
        // server the grain's egress is routed to:
        //
        //   - no route (the common case) → the platform's direct forward
        //     proxy (allowlist + SSRF filter + audit), exactly as before.
        //   - an egress ROUTE to a provider grain → splice the listener to
        //     the provider's `egress-out.sock`, so the consumer's outbound
        //     flows through that provider (a filter, a tailnet node, a VPN
        //     gateway) instead of leaving directly (docs/egress-providers.md).
        //     Protocol-blind: the consumer's CONNECT bytes go straight to
        //     the provider, which terminates them.
        if proxied_egress {
            // Give the grain its egress CAPABILITY, derived from the
            // manifest allowlist and attenuated under its owner's egress
            // root (docs/egress-caps.md). From here the cap is the ONLY
            // authority the proxy consults — the manifest is a seed, not a
            // standing permission — so a grain that gets no cap here gets
            // no egress.
            //
            // The owner must be resolved by SUBTREE walk, not by
            // `owners::get_owner`: a spawned grain's ownership row is held
            // by the spawning *instance* with `logical: None`, so it never
            // appears in `instance_owners` and a direct lookup returns
            // nothing. Every spawned tool grain (web-fetch, web-search —
            // precisely the ones that exist to make outbound calls) would
            // silently lose egress. `resolve_subtree_owner` checks the
            // instance itself first, then walks up to the launched
            // ancestor's user owner.
            let manifest_allow = grain_egress_allow(&grain);
            match crate::rpc::spawner::resolve_subtree_owner(&self.db, &self.broker, &row.id) {
                Ok(Some(owner)) => {
                    if let Err(e) = crate::egress::ensure_instance_egress_cap(
                        &self.broker,
                        &row.id,
                        &owner.id,
                        &manifest_allow,
                    ) {
                        tracing::warn!(
                            instance = %&row.id[..8],
                            "egress: could not mint capability ({e}); this grain has no egress"
                        );
                    }
                }
                // No live user owner: an orphaned subtree, or a suspended
                // owner (ownership chains under the user root, so
                // suspension severs it). Either way there is no authority
                // to root egress under, and the grain gets none.
                Ok(None) => tracing::warn!(
                    instance = %&row.id[..8],
                    "egress: no live owner to root an egress capability under; no egress"
                ),
                Err(e) => tracing::warn!(
                    instance = %&row.id[..8],
                    "egress: owner lookup failed ({e}); no egress"
                ),
            }
            let listener = tokio::net::UnixListener::bind(&egress_sock).map_err(|e| {
                anyhow!(
                    "instance {}: failed to bind egress socket {}: {e}",
                    row.id,
                    egress_sock.display()
                )
            })?;
            // Every connection now goes through the platform proxy, which
            // ADMITS it against the consumer's own capability scope and
            // AUDITS it under the consumer's subject BEFORE any dial. If the
            // admitting capability's reach names a transport grain, the proxy
            // itself forwards the CONNECT to that grain's `egress-out.sock`.
            //
            // This replaces the old routing splice, which handed the
            // consumer's raw socket to the provider at launch: dialed by
            // filesystem path, outside the broker, so the consumer's
            // allowlist, ledger, and every `net.egress` row vanished the
            // moment a grain was routed. Routing is now ordinary delegation
            // (docs/egress-caps.md) and crosses the membrane like everything
            // else.
            //
            // Wake any transport the consumer's caps point at, so its socket
            // exists. Spawned, not awaited: awaiting would recurse
            // start_instance -> ensure_running -> start_instance, and a
            // not-yet-ready transport just fails the first connections —
            // which is safe, since the consumer gets no egress rather than
            // un-transported egress.
            for provider_id in self.broker.egress_transports_for(&row.id).unwrap_or_default() {
                let sup = self.clone();
                let consumer8 = row.id[..8].to_string();
                tokio::task::spawn_local(async move {
                    if let Err(e) = sup.ensure_running(&provider_id).await {
                        tracing::warn!(
                            consumer = %consumer8, provider = %provider_id,
                            "egress transport: could not start provider: {e}"
                        );
                    }
                });
            }
            let proxy = crate::egress::start(
                listener,
                self.broker.clone(),
                row.id.clone(),
                self.data_dir.clone(),
            );
            *state.egress_proxy.borrow_mut() = Some(super::AbortOnDrop(proxy));
        }

        tracing::info!(
            instance = %manifest.id,
            id = %&row.id[..8],
            egress,
            ?runtime,
            "supervisor: starting"
        );

        // Launcher per concrete runtime. Runsc is the default; Crun runs
        // digest-granted host-kernel packages (or everything, under the legacy
        // DARUDE_DEFAULT_ISOLATION=bwrap opt-out). Both take the same OCI
        // bundle — they differ only in the runtime binary and in how the
        // writable root is materialized (gVisor overlay vs reflink clone).
        //
        // A local image archive (runtime.archive) resolved under the app dir —
        // the egress-free source for stage_image_rootfs.
        let image_archive_abs = grain
            .runtime
            .image_archive()
            .map(|rel| self.workspace_root.join(&app_dir_rel).join(rel));
        let bridged = proxied_egress || image_ingress;
        // The mount plane (docs/fs-caps.md): each manifest requires slot
        // that declares `mount:` and is bound to a live volume grant
        // (the grant's `logical` names the slot) becomes a bind mount —
        // read-only unless the grant carries 'write'. Resolved at
        // launch, so a sever applies on the next restart (the
        // documented bind-mount revocation semantic).
        let volume_binds = self.volume_binds(&row.id, &grain);
        // The grain-served leg of the same plane: a `mount:` slot bound
        // to a provider grain's fs.v1 (not a volume) becomes a host-side
        // FUSE bridge we bind in the same way (docs/fs-caps.md). The
        // handles keep those mounts up for the life of the sandbox; the
        // reap task drops them once the child exits.
        let (fs_bridge_binds, fs_bridge_handles) = self.fs_bridge_binds(&row.id, &grain).await;
        *state.fuse_bridges.borrow_mut() = fs_bridge_handles;
        let mut all_binds = volume_binds;
        all_binds.extend(fs_bridge_binds);
        let mut cmd = match runtime {
            Runtime::Runsc => {
                self.build_gvisor_command(
                    &row,
                    &command,
                    &env,
                    &run_dir_spec,
                    &state_dir_spec,
                    bridged,
                    &image,
                    image_archive_abs.as_deref(),
                    &grain.caps,
                    &all_binds,
                )
                .await?
            }
            Runtime::Crun => {
                self.build_crun_command(
                    &row,
                    &command,
                    &env,
                    &run_dir_spec,
                    &state_dir_spec,
                    bridged,
                    &image,
                    image_archive_abs.as_deref(),
                    &grain.caps,
                    &all_binds,
                )
                .await?
            }
        };
        let spawn_what = match runtime {
            Runtime::Runsc => "spawn runsc",
            Runtime::Crun => "spawn crun",
        };
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| spawn_what)?;
        // Record the pid so the hibernation sweep can SIGTERM it.
        *state.pid.borrow_mut() = child.id();
        state.log.marker(&format!(
            "starting ({}, pid {})",
            spawn_what.trim_start_matches("spawn "),
            child.id().map_or_else(|| "?".into(), |p| p.to_string()),
        ));
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        if let Some(s) = stdout {
            tail_lines(s, state.log.clone(), "out", format!("[{}]", manifest.id));
        }
        if let Some(s) = stderr {
            tail_lines(s, state.log.clone(), "err", format!("[{}]", manifest.id));
        }

        // 3. readiness — grain-authoritative (docs/grain-templates.md).
        //    - v2 grains (any grain with a capnp surface): registration
        //      over platform.sock IS readiness; the watcher below is only
        //      the deadline log.
        //    - v1 grains (no capnp surface possible — the session ABI is
        //      retired): http.sock appears, or optimistic ready once
        //      spawned for a grain with no surface at all. For image
        //      grains the ingress bridge binds http.sock only once the
        //      app's TCP port answers (egress-bridge serve_ingress), so
        //      it tracks real HTTP readiness.
        let sup = self.clone();
        let id = row.id.clone();
        let manifest_id = manifest.id.clone();
        let http_sock = http_socket_path.clone();
        // ABI v2: registration IS readiness — the platform.sock
        // Bootstrap marks Ready when registerGrain arrives (gated on
        // http.sock for HTTP grains). The watcher's only job here is
        // the deadline log; the reap task below runs for both ABIs.
        let is_v2 = grain_needs_rpc(&grain);
        if is_v2 {
            let ready_deadline = if is_template_build {
                Duration::from_secs(180)
            } else {
                Duration::from_secs(grain.ready_secs.unwrap_or(30))
            };
            let sup2 = sup.clone();
            let id2 = id.clone();
            let manifest_id2 = manifest_id.clone();
            let watch_pid = *state.pid.borrow();
            tokio::task::spawn_local(async move {
                tokio::time::sleep(ready_deadline).await;
                let current_pid = sup2.state.borrow().get(&id2).and_then(|s| *s.pid.borrow());
                if current_pid != watch_pid || watch_pid.is_none() {
                    return;
                }
                let ready = sup2
                    .state
                    .borrow()
                    .get(&id2)
                    .is_some_and(|s| matches!(*s.status.borrow(), InstanceStatus::Ready));
                if !ready {
                    if let Some(s) = sup2.state.borrow().get(&id2).cloned() {
                        s.log.marker(&format!(
                            "readiness deadline ({}s) passed without a v2 registration",
                            ready_deadline.as_secs()
                        ));
                    }
                    tracing::warn!(instance = %manifest_id2,
                        "grain v2: no registration within the readiness deadline");
                }
            });
        }
        // Template builds get a longer readiness budget: an app's first
        // boot runs its full init (initdb, migrations, doc/repo creation)
        // before signalling ready, precisely so "ready" means "init
        // done" for the seal — which can exceed the normal 30s (grist).
        // A template-less grain whose first boot is legitimately slow can
        // widen its own budget via manifest `ready_secs:` (mealie's
        // migration chain runs ~35s before the bridge registers).
        let ready_deadline = if is_template_build {
            Duration::from_secs(180)
        } else {
            Duration::from_secs(grain.ready_secs.unwrap_or(30))
        };
        // The pid THIS watcher is watching. A relaunch overwrites the
        // instance's pid (and stop/reap clears it), which is how a stale
        // watcher from a previous incarnation knows to retire instead of
        // marking a successor's grain ready.
        let watch_pid = *state.pid.borrow();
        tokio::task::spawn_local(async move {
            // v2 grains: readiness came from registration; this v1
            // socket watcher has nothing to do.
            if is_v2 {
                return;
            }
            let deadline = tokio::time::Instant::now() + ready_deadline;
            let mut past_gate = false;
            loop {
                // Retire if our child is gone or superseded: the reap task
                // owns the Stopped transition, and a newer launch owns the
                // fresh watcher. Without this check a long-lived watcher
                // could mark a NEW incarnation ready off the OLD sockets.
                let current_pid = sup.state.borrow().get(&id).and_then(|s| *s.pid.borrow());
                if current_pid != watch_pid || watch_pid.is_none() {
                    return;
                }
                // HTTP surface up (or none declared — then ready
                // immediately). Only surface-less grains land here;
                // anything with a capnp surface got the registration
                // watcher above.
                if http_sock.as_ref().is_none_or(|s| s.exists()) {
                    sup.mark_ready(&id);
                    return;
                }
                // Missing the gate is an alert, not a verdict. The old
                // behavior returned here, which left a slow-but-healthy
                // boot wedged at `starting` FOREVER: the process keeps
                // running, the sockets appear seconds later, and nothing
                // ever promotes the instance — ensure_running blocks on a
                // ready that can't come, wake-on-demand 503s, offer replay
                // skips the grain. Seen live: a cold-cache gVisor wake
                // bound session.sock 4s after a 120s gate. So keep
                // watching while the child is alive; mark_ready's
                // "ready after N.Ns" marker records the lateness.
                if !past_gate && tokio::time::Instant::now() >= deadline {
                    past_gate = true;
                    tracing::warn!(
                        instance = %manifest_id,
                        "supervisor: readiness gate ({ready_deadline:?}) passed; still waiting (process alive)"
                    );
                    if let Some(s) = sup.state.borrow().get(&id).cloned() {
                        s.log.marker(&format!(
                            "readiness gate ({ready_deadline:?}) passed; still waiting (process alive)"
                        ));
                    }
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });

        // 4. reap.
        let sup = self.clone();
        let id = row.id.clone();
        let manifest_id = manifest.id.clone();
        // THIS boot's state, not whatever `state[id]` holds by the time
        // the child exits: a restart starts the next boot while this one
        // is still Stopping, and that boot's proxy must survive our reap.
        let boot = Rc::downgrade(&state);
        let teardown = state.teardown.borrow().clone();
        tokio::task::spawn_local(async move {
            let exit = match child.wait().await {
                Ok(status) => {
                    tracing::info!(instance = %manifest_id, ?status, "supervisor: child exited");
                    Some(status)
                }
                Err(e) => {
                    tracing::warn!("supervisor: wait failed: {e}");
                    None
                }
            };
            // A SIGKILLed launcher leaves its container running. Remove it
            // before anyone is told the grain has stopped, unless a newer
            // boot already took over the container's name (launching clears
            // the old one itself).
            let killed = exit.is_none_or(|st| {
                std::os::unix::process::ExitStatusExt::signal(&st) == Some(libc::SIGKILL)
            });
            let superseded = sup
                .state
                .borrow()
                .get(&id)
                .is_some_and(|s| boot.upgrade().is_none_or(|b| !Rc::ptr_eq(&b, s)));
            if let (true, false, Some(t)) = (killed, superseded, teardown) {
                t.run(&id).await;
            }
            if let Some(s) = sup.state.borrow().get(&id).cloned() {
                match exit {
                    Some(status) => s.log.marker(&format!("exited: {status}")),
                    None => s.log.marker("exited: unknown (wait failed)"),
                }
            }
            // Evict any cached SessionPool entries — the hooks they
            // hold reference the now-dead RpcSystem driver task, and
            // the next caretaker resolve must open a fresh session.
            sup.sessions.evict_grain(&id);
            if let Some(s) = sup.state.borrow().get(&id).cloned() {
                // Crash-loop accounting: a boot that died young is a
                // strike; anything longer-lived clears the count (a normal
                // hibernation or a healthy grain's eventual stop).
                if s.started_at.elapsed() < CRASH_LOOP_MIN_UPTIME
                    && exit.map(|st| !st.success()).unwrap_or(true)
                {
                    s.crash_strikes.set(s.crash_strikes.get() + 1);
                    s.last_crash_at.set(Some(std::time::Instant::now()));
                    if s.crash_strikes.get() == CRASH_LOOP_THRESHOLD {
                        s.log.marker(&format!(
                            "crash loop detected ({} short-lived boots); pausing restarts for {}s",
                            CRASH_LOOP_THRESHOLD,
                            CRASH_LOOP_COOLDOWN.as_secs()
                        ));
                    }
                } else {
                    s.crash_strikes.set(0);
                }
                *s.last_exit.borrow_mut() = exit;
                *s.status.borrow_mut() = InstanceStatus::Stopped;
                *s.pid.borrow_mut() = None;
                *s.kill_deadline.borrow_mut() = None;
                // The sandbox (the FUSE client) is gone: drop this grain's
                // host-side fs.v1 bridges now (docs/fs-caps.md, teardown
                // invariant). Safe here — no in-flight FUSE op can deadlock
                // the LocalSet — and before any restart re-mounts. Runs on
                // the LocalSet, single-threaded w.r.t. start_instance, so
                // it can't race a re-mount.
                s.fuse_bridges.borrow_mut().clear();
                s.status_change.notify_waiters();
                // Mirror Stopped into the read snapshot so /api/instances
                // reflects a hibernated/stopped grain (start_instance and
                // mark_ready are the only other writers).
                sup.push_snapshot(&id);
            }
            // Close this boot's egress listener. Per boot, not per id
            // (see `boot` above); a boot already superseded and dropped
            // aborted its proxy then.
            if let Some(b) = boot.upgrade() {
                b.egress_proxy.borrow_mut().take();
                b.udp_listeners.borrow_mut().clear();
            }
        });

        Ok(())
    }

    /// Build the `runsc` command for a grain's gVisor sandbox (the untrusted
    /// tier). Stages a readonly rootfs that mirrors a grain's bwrap view —
    /// the host `/usr` bound read-only behind the merged-usr symlinks (so
    /// interpreters and shared libs resolve), the workspace bound read-only at
    /// `/darude/workspace`, the state/run dirs bound writable — then writes
    /// the OCI bundle via `darude_sandbox::build_oci_config` and returns the
    /// `runsc run` Command. The grain ABI is identical to bwrap (same
    /// `/darude/run/session.sock` listener, same `/darude/workspace` layout,
    /// same cwd), so a grain's `command` runs unmodified — single binary or
    /// multi-arg (`[java, -cp, dist, Main]`, `[/bin/bash, ./start.sh]`).
    /// Proven in `crates/gvisor-session-spike` and `scripts/e2e-gvisor-rs.sh`.
    ///
    /// Proxied egress works the same as under bwrap: the supervisor binds the
    /// per-grain forward-proxy UDS in the run dir (already bound at
    /// `/darude/run`) and wraps the command in `darude-egress-bridge`, which
    /// listens on `127.0.0.1` (gVisor's netstack `lo`, up under
    /// `--network=none`) and splices to the host UDS through `--host-uds=all`.
    /// The grain's `HTTP(S)_PROXY` points at the bridge. (docs/isolation-tiers.md)
    /// Resolve the mount-plane binds for an instance: manifest requires
    /// slots with `mount:` matched against the instance's live volume
    /// grants by slot name. An unbound or severed slot simply doesn't
    /// mount (the app sees an empty path where it declared one — the
    /// fail-closed shape); a mount on a non-fs.v1 slot is a manifest
    /// smell we warn about and skip.
    fn volume_binds(
        &self,
        instance_id: &str,
        grain: &crate::manifest::GrainConfig,
    ) -> Vec<OciBind> {
        let grants = match crate::volumes::live_volume_grants_for_instance(
            &self.broker,
            &self.db,
            instance_id,
        ) {
            Ok(g) => g,
            Err(e) => {
                tracing::warn!(instance = %instance_id, error = %e, "volume grant lookup failed");
                return Vec::new();
            }
        };
        let mut out = Vec::new();
        for (slot, req) in &grain.requires {
            let crate::manifest::Requirement::Interface { interface, mount: Some(mount), .. } = req
            else {
                continue;
            };
            if interface != crate::volumes::FS_IFACE {
                tracing::warn!(
                    instance = %instance_id, slot = %slot, interface = %interface,
                    "mount: declared on a non-fs.v1 slot; ignored"
                );
                continue;
            }
            let Some(g) = grants.iter().find(|g| g.slot.as_deref() == Some(slot.as_str())) else {
                tracing::info!(instance = %instance_id, slot = %slot, "mount slot unbound; skipping");
                continue;
            };
            let source = crate::volumes::volume_dir(&self.data_dir, &g.volume_id);
            if !source.is_dir() {
                tracing::warn!(
                    instance = %instance_id, slot = %slot, volume = %g.volume_id,
                    "volume dir missing; skipping mount"
                );
                continue;
            }
            let readonly = !g.rights.iter().any(|r| r == crate::volumes::RIGHT_WRITE);
            tracing::info!(
                instance = %instance_id, slot = %slot, volume = %g.volume_id,
                mount = %mount, readonly, "mounting volume"
            );
            out.push(OciBind { source, destination: mount.clone(), readonly });
        }
        out
    }

    /// Resolve a grain-served fs.v1 provider's face into a client the
    /// FUSE bridge drives. The client is a generic caretaker over a
    /// LazyProvider::direct, so every FUSE op re-resolves the provider —
    /// waking it if hibernated, surviving its restart — and sever-checks +
    /// audits like any cross-grain call (the "wake-on-call caretaker"
    /// the bridge doc-comment expects). Dials the provider as the grant's
    /// offerer, mirroring self_cap::vend_grant's principal rule.
    async fn resolve_fs_provider(
        self: &Rc<Self>,
        grant: &crate::volumes::InstanceFsGrant,
        consumer_id: &str,
    ) -> Result<darude_wire::fs_v1_capnp::fs_v1::Client> {
        use capnp::capability::FromClientHook;
        let row = self
            .broker
            .get_capability(&grant.cap_id)?
            .ok_or_else(|| anyhow!("fs.v1 grant {} row is gone", grant.cap_id))?;
        let principal = match grant.offerer.as_deref() {
            Some(u) if !u.is_empty() => crate::rpc::session_pool::PrincipalKey {
                username: u.to_string(),
                display_name: crate::rpc::offer::lookup_display_name(&self.db, u)
                    .unwrap_or_default(),
            },
            _ => crate::rpc::session_pool::PrincipalKey::anonymous(),
        };
        let starter: Rc<dyn InstanceStarter> = Rc::new(SupervisorStarter { sup: self.clone() });
        let provider = crate::rpc::lazy_provider::LazyProvider::direct(
            grant.provider_id.clone(),
            crate::volumes::FS_IFACE.to_string(),
            starter,
            self.sessions.clone(),
            principal,
            grant.rights.clone(),
        );
        let hook = crate::rpc::generic_caretaker::mint_caretaker(
            &self.broker,
            &row,
            crate::volumes::FS_IFACE,
            consumer_id,
            "fs-bridge",
            provider,
        )
        .ok_or_else(|| anyhow!("fs.v1 caretaker mint failed for {}", grant.provider_id))?;
        Ok(FromClientHook::new(hook))
    }

    /// The grain-served leg of the mount plane (docs/fs-caps.md): the
    /// complement of `volume_binds`. A `mount:` slot bound to an fs.v1
    /// grant whose provider is another GRAIN (not a directory-backed
    /// volume) becomes a host-side FUSE bridge over that provider's
    /// fs.v1 face, and the mountpoint is bound into the sandbox — the
    /// gofer then hands a gVisor consumer ordinary file semantics (mmap
    /// included), the shape the FUSE spikes settled on. Read-only in v1.
    ///
    /// Fail-closed per slot, exactly like `volume_binds`: a resolve or
    /// mount failure logs and skips (the app sees an empty path), never
    /// blocking the launch — including where the host lacks `/dev/fuse`
    /// or `CAP_SYS_ADMIN`, so a platform that can't FUSE degrades to "no
    /// mount" rather than "no boot". Returns the binds plus the live
    /// handles the caller stashes on InstanceState; the reap task drops
    /// them once the sandbox (the FUSE client) is gone.
    async fn fs_bridge_binds(
        self: &Rc<Self>,
        instance_id: &str,
        grain: &crate::manifest::GrainConfig,
    ) -> (Vec<OciBind>, Vec<super::fs_bridge::FsBridgeHandle>) {
        let grants = match crate::volumes::live_grain_fs_grants_for_instance(
            &self.broker,
            &self.db,
            instance_id,
        ) {
            Ok(g) => g,
            Err(e) => {
                tracing::warn!(instance = %instance_id, error = %e, "grain fs.v1 grant lookup failed");
                return (Vec::new(), Vec::new());
            }
        };
        let mut binds = Vec::new();
        let mut handles = Vec::new();
        for (slot, req) in &grain.requires {
            let crate::manifest::Requirement::Interface { interface, mount: Some(mount), .. } = req
            else {
                continue;
            };
            if interface != crate::volumes::FS_IFACE {
                // A non-fs.v1 `mount:` is already warned about in volume_binds.
                continue;
            }
            // Only slots bound to a GRAIN-served grant land here; a slot
            // bound to a volume (or unbound) is volume_binds' business.
            let Some(g) = grants.iter().find(|g| g.slot.as_deref() == Some(slot.as_str())) else {
                continue;
            };
            let client = match self.resolve_fs_provider(g, instance_id).await {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(
                        instance = %instance_id, slot = %slot, provider = %g.provider_id,
                        error = %e, "fs-bridge: resolve provider failed; skipping mount"
                    );
                    continue;
                }
            };
            // Host-side mountpoint, OUTSIDE the run-dir bind: a dedicated
            // per-instance fs-mounts/<slot> dir we bind into the sandbox
            // at the manifest's `mount:` path. Clear a stale one from a
            // prior boot first (the previous mount was already torn down
            // in that boot's reap).
            let mountpoint =
                self.data_dir.join("instances").join(instance_id).join("fs-mounts").join(slot);
            let _ = std::fs::remove_dir_all(&mountpoint);
            // The mount's rw/ro mode follows the grant's mutate right,
            // exactly like a volume bind: a read-only grant mounts ro
            // (and binds ro), a write grant mounts rw. The bridge serves
            // the write plane over fs.v1's writeFile/mkdir/remove/rename.
            // `write` is fs.v1/volume vocabulary; `control` is the mutate
            // right of a workspace-family provider (remote-host) serving
            // fs.v1 as a second face — accept either (docs/fs-caps.md).
            let writable =
                g.rights.iter().any(|r| r == crate::volumes::RIGHT_WRITE || r == "control");
            match super::fs_bridge::mount(client, mountpoint.clone(), writable) {
                Ok(handle) => {
                    tracing::info!(
                        instance = %instance_id, slot = %slot, provider = %g.provider_id,
                        mount = %mount, writable, "fs-bridge: grain-served fs.v1 mounted"
                    );
                    binds.push(OciBind {
                        source: mountpoint,
                        destination: mount.clone(),
                        readonly: !writable,
                    });
                    handles.push(handle);
                }
                Err(e) => {
                    tracing::warn!(
                        instance = %instance_id, slot = %slot, error = %e,
                        "fs-bridge: mount failed; skipping (needs /dev/fuse + CAP_SYS_ADMIN host-side)"
                    );
                }
            }
        }
        (binds, handles)
    }

    #[allow(clippy::too_many_arguments)]
    async fn build_gvisor_command(
        &self,
        row: &AppInstanceRow,
        command: &[String],
        env: &[(String, String)],
        run_dir: &std::path::Path,
        state_dir: &std::path::Path,
        // The command is wrapped by `darude-egress-bridge` (argv[0] is the
        // bridge host path) — true for proxied egress and/or image ingress.
        bridged: bool,
        image: &str,
        image_archive: Option<&std::path::Path>,
        caps: &[String],
        volume_binds: &[OciBind],
    ) -> Result<tokio::process::Command> {
        // The bundle (config.json + the overlay upper) lives under the
        // instance run dir; the unpacked image is the rootfs.
        let bundle = run_dir.join("oci-bundle");
        let _ = std::fs::remove_dir_all(&bundle);
        std::fs::create_dir_all(&bundle)?;

        // The unpacked image *is* the rootfs (its own /usr + toolchain), shared
        // read-only across instances and made writable by a runsc overlay.
        // Nothing of the host filesystem is bound in.
        //
        // Staging (skopeo/umoci) is blocking; offload it so the
        // single-threaded supervisor runtime stays responsive while a big
        // image stages on first launch.
        let rootfs = {
            let data_dir = self.data_dir.clone();
            let image = image.to_string();
            let archive = image_archive.map(|p| p.to_path_buf());
            tokio::task::spawn_blocking(move || {
                Self::stage_image_rootfs(&data_dir, &image, archive.as_deref())
            })
            .await
            .with_context(|| format!("instance {}: stage image rootfs task", row.id))?
            .with_context(|| format!("instance {}: stage image rootfs", row.id))?
        };
        let mut spec = gvisor_oci_spec_image(
            rootfs,
            command,
            env,
            run_dir,
            state_dir,
            bridged,
            caps,
            volume_binds,
        )
        .map_err(|e| anyhow!("instance {}: {e}", row.id))?;
        let overlay =
            std::env::var("DARUDE_RUNSC_OVERLAY").unwrap_or_else(|_| "root:memory".into());

        // Resolve to an absolute path: we env_clear() the launcher below, which
        // drops PATH, so a bare program name (the default) wouldn't resolve.
        let runsc = std::env::var("DARUDE_RUNSC").unwrap_or_else(|_| "runsc".into());
        let runsc = if runsc.starts_with('/') {
            runsc
        } else {
            resolve_from_host_path(&runsc).unwrap_or(runsc)
        };
        let state_root = self.data_dir.join("runsc").to_string_lossy().into_owned();
        let platform = std::env::var("DARUDE_RUNSC_PLATFORM").unwrap_or_else(|_| "systrap".into());
        // Rootless unless we're root: runsc must remap into an unprivileged
        // userns whenever platformd is non-root (otherwise it reaches for the
        // newuidmap setuid helper and fails). Default off for root (today's
        // behavior), on for non-root; `DARUDE_RUNSC_ROOTLESS` overrides either
        // way. So an escape lands as the unprivileged host uid, not root.
        let rootless = match std::env::var("DARUDE_RUNSC_ROOTLESS") {
            Ok(v) => v == "1" || v.eq_ignore_ascii_case("true"),
            Err(_) => unsafe { libc::geteuid() != 0 },
        };
        // Cgroup enforcement: the mem/pid/cpu caps in the OCI spec only bite if
        // runsc can place the sandbox in a writable cgroup. Auto-detect a
        // delegated cgroup-v2 subtree; when there is one, nest the grain's
        // cgroup under it (so rootless enforcement works) and enforce; when
        // there isn't, --ignore-cgroups so the launch degrades to limit-less
        // rather than hard-failing (legacy v1 hosts, rootless w/o delegation).
        // `DARUDE_RUNSC_IGNORE_CGROUPS` (1/0) forces either way.
        let decision = cgroup_decision();
        decision.warn_if_advisory(&row.id);
        let ignore_cgroups = decision.ignore_cgroups();
        // See the crun path: app id, not the sandbox implementation.
        spec.hostname = Some(sanitize_hostname(&row.name));
        spec.cgroups_path = decision.grain_cgroup(&row.id);
        tracing::info!(
            instance = %row.id, %platform, rootless, ignore_cgroups,
            cgroups_path = ?spec.cgroups_path, "gvisor: runsc launch"
        );

        let mut cfg = build_oci_config(&spec);
        // Multi-uid grains: a grain that declares CAP_SETUID does so to drop a
        // bundled server to a *second* uid (the manifest's self-service caps are
        // exactly the privilege-drop set — e.g. Postgres at uid 999). Under
        // rootless runsc the default single-uid map leaves that second uid
        // unmapped, so the gofer can't `chown` host-backed state to it and
        // `initdb` fails with EACCES. Give these grains a range-mapped userns
        // (via /etc/subuid delegation + newuidmap, which runsc honors from the
        // spec) instead of the `--rootless` single-uid map. Root platformd needs
        // none of this — its gofer is real root and can reown freely — so this
        // only applies on the rootless (non-root) path.
        let mut flag_rootless = rootless;
        let needs_uid_range = rootless && caps.iter().any(|c| c == "CAP_SETUID");
        if needs_uid_range {
            let uid = unsafe { libc::geteuid() };
            let gid = unsafe { libc::getegid() };
            let name = username_for_uid(uid);
            let (sub_uid_base, sub_uid_count) = resolve_subid_range(
                "/etc/subuid",
                "DARUDE_SUBUID_BASE",
                "DARUDE_SUBUID_COUNT",
                uid,
                name.as_deref(),
            )
            .ok_or_else(|| {
                anyhow!(
                    "instance {}: grain declares CAP_SETUID (drops to a second uid) but no \
                     /etc/subuid range is delegated to uid {uid}. Add `<user>:100000:65536` to \
                     /etc/subuid and /etc/subgid and install the uidmap package (newuidmap/\
                     newgidmap), or run platformd as root.",
                    row.id
                )
            })?;
            let (sub_gid_base, sub_gid_count) = resolve_subid_range(
                "/etc/subgid",
                "DARUDE_SUBGID_BASE",
                "DARUDE_SUBGID_COUNT",
                gid,
                name.as_deref(),
            )
            .unwrap_or((sub_uid_base, sub_uid_count));
            apply_range_userns(
                &mut cfg,
                uid,
                gid,
                sub_uid_base,
                sub_uid_count,
                sub_gid_base,
                sub_gid_count,
            );
            // runsc honors the spec's range userns via newuidmap; the --rootless
            // flag would override it back to a single-uid map.
            flag_rootless = false;
            tracing::info!(
                instance = %row.id, uid, sub_uid_base, sub_uid_count,
                "gvisor: range-mapped userns (multi-uid grain)"
            );
        }
        std::fs::write(bundle.join("config.json"), serde_json::to_string_pretty(&cfg)?)?;

        let global_flags =
            runsc_global_flags(&state_root, &platform, ignore_cgroups, flag_rootless, &overlay);
        let cid = format!("grain-{}", row.id);

        // Record how to graceful-stop this grain via the OCI `kill` subcommand.
        // A raw SIGTERM to the recorded `runsc run` pid does NOT reach pid 1
        // inside the sandbox (verified: runsc dies signalled / exits its
        // generic-error code, and the entrypoint's trap never runs), so the
        // grain exits uncleanly and a state-template seal is refused. `runsc
        // kill <id> SIGTERM` delivers to pid 1, so the entrypoint flushes and
        // exits 0. Set before the spawn so a stop racing startup still finds it.
        if let Some(s) = self.state.borrow().get(&row.id) {
            let delete = ["delete".into(), "--force".into(), cid.clone()];
            *s.teardown.borrow_mut() = Some(Teardown {
                program: runsc.clone(),
                args: global_flags.iter().cloned().chain(delete).collect(),
                env: Vec::new(),
            });
            *s.runsc_stop.borrow_mut() = Some(RunscStop {
                runsc: runsc.clone(),
                global_flags: global_flags.clone(),
                container: cid.clone(),
            });
        }

        // Reap any stale container of the same id left behind by a previous
        // boot. runsc keeps per-container metadata under --root; if an earlier
        // run of this instance was torn down without `runsc delete` (a crash,
        // a host restart, a hibernate/SIGKILL), `runsc run grain-<id>` aborts
        // with "cannot lock container metadata file: container already exists"
        // and the grain enters a relaunch loop. A force-delete is a no-op when
        // there's nothing to remove, so run it unconditionally before launch.
        let mut reap = tokio::process::Command::new(&runsc);
        reap.args(&global_flags).arg("delete").arg("--force").arg(&cid).env_clear();
        match reap.output().await {
            // Success means a stale container actually existed and was cleared.
            Ok(out) if out.status.success() => {
                tracing::info!(instance = %row.id, %cid, "gvisor: reaped stale container before relaunch");
            }
            // Usually nothing to delete (runsc exits non-zero; debug only).
            // But a leftover can also survive the force-delete — seen after
            // a platformd container restart, when RMS then failed every
            // launch with "container already exists" — so ask runsc what it
            // sees, and clear a stopped container's files by hand.
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                let status = tokio::process::Command::new(&runsc)
                    .args(&global_flags)
                    .arg("state")
                    .arg(&cid)
                    .env_clear()
                    .output()
                    .await
                    .ok()
                    .filter(|o| o.status.success())
                    .and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok())
                    .and_then(|v| v["status"].as_str().map(String::from));
                if status.is_none() {
                    tracing::debug!(
                        instance = %row.id, %cid, code = ?out.status.code(), %stderr,
                        "gvisor: stale-container reap (no-op if none existed)"
                    );
                } else {
                    tracing::warn!(
                        instance = %row.id, %cid, code = ?out.status.code(), %stderr,
                        runsc_status = ?status, "gvisor: stale-container reap failed"
                    );
                    let root = std::path::Path::new(&state_root);
                    // runsc judges "running" by whether the recorded sandbox
                    // pid exists. Its state lives on the data volume, so after
                    // a platformd container restart (pids count from 1 again)
                    // that pid can belong to an unrelated process: runsc then
                    // reports a dead container as running, refuses to delete
                    // it, and every launch fails "container already exists".
                    // No live runsc behind the pid means it is stale.
                    let stale = match status.as_deref() {
                        Some("stopped") => true,
                        Some(_) => !runsc_sandbox_alive(root, &cid),
                        None => false,
                    };
                    if stale && clear_runsc_state_files(root, &cid) > 0 {
                        tracing::warn!(
                            instance = %row.id, %cid, runsc_status = ?status,
                            "gvisor: removed a dead container's state files that delete couldn't"
                        );
                    }
                }
            }
            Err(e) => {
                tracing::warn!(instance = %row.id, "gvisor: stale-container reap could not spawn runsc: {e}");
            }
        }

        let mut c = tokio::process::Command::new(&runsc);
        c.args(global_flags);
        c.arg("run").arg(format!("--bundle={}", bundle.display())).arg(&cid);
        // runsc doesn't --clearenv the guest the way bwrap does; the guest's
        // env is exactly the OCI spec's process.env. Clear the host env on
        // the runsc process itself for hygiene — but keep PATH: when a grain
        // gets a range-mapped userns (multi-uid grains, e.g. mealie/Postgres),
        // runsc execs the `newuidmap`/`newgidmap` setuid helpers to write the
        // map, and with an empty PATH it can't find them ("newuidmap failed:
        // executable file not found in $PATH"), so the launch dies and the
        // grain never becomes ready. PATH lives on runsc's own process, not
        // the guest's (the guest env is the OCI spec's), so this can't leak in.
        c.env_clear();
        c.env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| {
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into()
            }),
        );
        Ok(c)
    }

    /// Build the `crun` command for a **host-kernel image** grain (the
    /// `(HostKernel, Image)` cell). Same image ABI as the gVisor path — the
    /// staged-and-verified image rootfs, `gvisor_oci_spec_image`'s bundle, the
    /// unified grain bridge for egress/ingress — but run by `crun` on the real
    /// host kernel (no gVisor sentry, ~bwrap speed), which is why this is the
    /// host-kernel-by-grant tier rather than the fail-safe default.
    ///
    /// Two crun-vs-runsc differences:
    ///   - **Writable root by clone, not overlay.** runsc gives each instance a
    ///     gVisor overlay over the shared cache; crun has no such flag, so we
    ///     reflink-or-copy (`clone_dir`) the cached rootfs into a per-instance
    ///     bundle rootfs. The shared cache stays pristine; on a reflink fs the
    ///     clone is ~free, on ext4 it's a byte copy (cheap for scratch/static
    ///     images).
    ///   - **Isolation via the OCI spec, not runsc flags.** The empty network
    ///     namespace comes from the spec's `network` namespace (crun brings
    ///     `lo` up automatically), and the per-instance session/http/egress
    ///     sockets are real bind-mounted files — no `--host-uds`. When platformd
    ///     is non-root, a single-uid user namespace maps container root → the
    ///     host uid (rootless, no newuidmap helper), mirroring runsc `--rootless`.
    #[allow(clippy::too_many_arguments)]
    async fn build_crun_command(
        &self,
        row: &AppInstanceRow,
        command: &[String],
        env: &[(String, String)],
        run_dir: &std::path::Path,
        state_dir: &std::path::Path,
        bridged: bool,
        image: &str,
        image_archive: Option<&std::path::Path>,
        caps: &[String],
        volume_binds: &[OciBind],
    ) -> Result<tokio::process::Command> {
        let bundle = run_dir.join("oci-bundle");
        let _ = std::fs::remove_dir_all(&bundle);
        std::fs::create_dir_all(&bundle)?;

        // Per-instance writable rootfs: reflink-or-copy the shared, digest-
        // verified cache into the bundle so crun has a writable root without
        // mutating (or overlay-mounting) the cache. The staging (skopeo/umoci)
        // and the clone are blocking syscalls/subprocesses; run them on the
        // blocking pool so the single-threaded supervisor runtime keeps
        // serving other grains (and the readiness timer) while a big image
        // stages on first launch.
        let cached = {
            let data_dir = self.data_dir.clone();
            let image = image.to_string();
            let archive = image_archive.map(|p| p.to_path_buf());
            tokio::task::spawn_blocking(move || {
                Self::stage_image_rootfs(&data_dir, &image, archive.as_deref())
            })
            .await
            .with_context(|| format!("instance {}: stage image rootfs task", row.id))?
            .with_context(|| format!("instance {}: stage image rootfs", row.id))?
        };
        let rootfs = bundle.join("rootfs");
        tracing::info!(instance = %row.id, "crun: cloning image rootfs into per-instance bundle");
        {
            let cached = cached.clone();
            let rootfs = rootfs.clone();
            tokio::task::spawn_blocking(move || {
                crate::state_templates::clone_dir(&cached, &rootfs)
            })
            .await
            .with_context(|| format!("instance {}: clone image rootfs task", row.id))?
            .with_context(|| format!("instance {}: clone image rootfs", row.id))?;
        }

        let mut spec = gvisor_oci_spec_image(
            rootfs,
            command,
            env,
            run_dir,
            state_dir,
            bridged,
            caps,
            volume_binds,
        )
        .map_err(|e| anyhow!("instance {}: {e}", row.id))?;

        // Resource caps: enforced only where crun can place a cgroup. Mirror the
        // runsc detection; without a writable delegated cgroup-v2 subtree, run
        // crun with its cgroup manager disabled (limit-less, like the bwrap
        // binary tier) rather than hard-failing.
        let decision = cgroup_decision();
        decision.warn_if_advisory(&row.id);
        let enforce = decision.enforce_under.clone();
        // Hostname = the app id, so a shell prompt inside the grain reads
        // `root@workspace` instead of leaking the sandbox implementation
        // (`root@runsc`).
        spec.hostname = Some(sanitize_hostname(&row.name));
        spec.cgroups_path = decision.grain_cgroup(&row.id);

        // Rootless: when platformd is non-root, crun needs a user namespace +
        // single-uid map (container root → our uid) to create the other
        // namespaces and mounts. Same trigger/override as runsc.
        let rootless = match std::env::var("DARUDE_RUNSC_ROOTLESS") {
            Ok(v) => v == "1" || v.eq_ignore_ascii_case("true"),
            Err(_) => unsafe { libc::geteuid() != 0 },
        };
        let mut cfg = build_oci_config(&spec);
        if rootless {
            let uid = unsafe { libc::geteuid() };
            let gid = unsafe { libc::getegid() };
            apply_rootless_userns(&mut cfg, uid, gid);
        }
        std::fs::write(bundle.join("config.json"), serde_json::to_string_pretty(&cfg)?)?;

        let crun = std::env::var("DARUDE_CRUN").unwrap_or_else(|_| "crun".into());
        let crun = if crun.starts_with('/') {
            crun
        } else {
            resolve_from_host_path(&crun).unwrap_or(crun)
        };
        let state_root = self.data_dir.join("crun").to_string_lossy().into_owned();
        let _ = std::fs::create_dir_all(&state_root); // crun --root + its runtime dir
        tracing::info!(
            instance = %row.id, rootless, enforce_cgroups = enforce.is_some(),
            cgroups_path = ?spec.cgroups_path, "crun: launch"
        );
        if let Some(s) = self.state.borrow().get(&row.id) {
            *s.teardown.borrow_mut() = Some(Teardown {
                program: crun.clone(),
                args: vec![
                    format!("--root={state_root}"),
                    "delete".into(),
                    "--force".into(),
                    format!("grain-{}", row.id),
                ],
                env: vec![
                    ("PATH".into(), "/usr/bin:/bin".into()),
                    ("HOME".into(), state_root.clone()),
                    ("XDG_RUNTIME_DIR".into(), state_root.clone()),
                ],
            });
        }
        // Reap any stale container of the same id — the crun twin of the
        // runsc reap above. crun keeps container state under --root; a
        // previous run torn down without `crun delete` (crash, SIGKILL
        // escalation, host restart) makes `crun run grain-<id>` abort with
        // "container `grain-<id>` already exists" and the grain can never
        // wake again. Force-delete is a no-op when nothing exists.
        {
            let mut reap = tokio::process::Command::new(&crun);
            reap.arg(format!("--root={state_root}"))
                .arg("delete")
                .arg("--force")
                .arg(format!("grain-{}", row.id))
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", &state_root)
                .env("XDG_RUNTIME_DIR", &state_root);
            match reap.output().await {
                Ok(out) if out.status.success() => {
                    tracing::info!(instance = %row.id, "crun: reaped stale container before relaunch");
                }
                Ok(out) => {
                    tracing::debug!(
                        instance = %row.id, code = ?out.status.code(),
                        stderr = %String::from_utf8_lossy(&out.stderr).trim(),
                        "crun: stale-container reap (no-op if none existed)"
                    );
                    // `delete --force` can fail on a container crun was
                    // killed tearing down (see clear_dead_crun_state); crun
                    // then refuses `run` forever. Ask crun what it sees, and
                    // clear the dir by hand if nothing runs there.
                    let dir = std::path::Path::new(&state_root).join(format!("grain-{}", row.id));
                    let status = tokio::process::Command::new(&crun)
                        .arg(format!("--root={state_root}"))
                        .arg("state")
                        .arg(format!("grain-{}", row.id))
                        .env_clear()
                        .env("PATH", "/usr/bin:/bin")
                        .env("HOME", &state_root)
                        .env("XDG_RUNTIME_DIR", &state_root)
                        .output()
                        .await
                        .ok()
                        .filter(|o| o.status.success())
                        .and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok())
                        .and_then(|v| v["status"].as_str().map(String::from));
                    if clear_dead_crun_state(&dir, status.as_deref()) {
                        tracing::warn!(
                            instance = %row.id, crun_status = ?status,
                            "crun: removed a dead container's state dir that delete couldn't"
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!(instance = %row.id, "crun: stale-container reap: {e}");
                }
            }
        }
        let mut c = tokio::process::Command::new(&crun);
        c.arg(format!("--root={state_root}"));
        if enforce.is_none() {
            // No enforceable cgroup → don't let crun try to create one.
            c.arg("--cgroup-manager=disabled");
        }
        c.arg("run").arg(format!("--bundle={}", bundle.display())).arg(format!("grain-{}", row.id));
        // The grain's own env is the OCI spec's process.env; crun's *own*
        // process just needs enough to operate rootless (a writable runtime
        // dir + HOME for its state, PATH to find helpers). Clear the rest.
        c.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &state_root)
            .env("XDG_RUNTIME_DIR", &state_root);
        Ok(c)
    }

    /// Stage an OCI image to a flat rootfs, cached by digest and shared
    /// read-only by every instance of that image (a runsc overlay gives each
    /// instance a writable upper, so the cached tree is never mutated).
    /// Rootless and daemonless: `skopeo` copies the image into an oci-layout
    /// dir, the staged manifest digest is **verified** against the pinned
    /// `@sha256:` (fail-closed), then `umoci` unpacks it to a rootfs. The
    /// cache lives at `<data>/runsc/images/<digest>/rootfs`; a present
    /// `rootfs` is a hit. A release's launch always pins its image, so the
    /// un-pinned path is only for rows without one.
    ///
    /// The source is `archive` when set — a local OCI archive/layout that
    /// ships with the app, so the control plane makes **no** outbound
    /// connection (the preferred, egress-free path). When `archive` is
    /// `None` the platform falls back to a registry pull of `image`, which is
    /// off by default (it gives the control plane ambient egress, outside the
    /// per-grain proxy) and enabled with `DARUDE_ALLOW_REGISTRY_PULL=1`.
    /// Mediating that pull through the forward proxy is a follow-up.
    pub(super) fn stage_image_rootfs(
        data_dir: &std::path::Path,
        image: &str,
        archive: Option<&std::path::Path>,
    ) -> Result<PathBuf> {
        // The pin (`repo@sha256:…`), if any. Pinned refs cache-hit without
        // staging and are verified on stage. An *un-pinned* ref is allowed only
        // with a local archive (a first-party grain whose binary — hence image
        // digest — changes every build, so a checked-in manifest can't carry a
        // pin): the digest is discovered from the staged archive and used as
        // the cache key. A registry pull still requires a pin.
        let pin = image.rsplit_once('@').map(|(_, d)| d);
        let images_dir = data_dir.join("runsc").join("images");
        let cache_for = |digest: &str| -> PathBuf {
            let safe: String =
                digest.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
            images_dir.join(safe).join("rootfs")
        };

        // Fast path: pinned and already unpacked.
        if let Some(pin) = pin {
            let rootfs = cache_for(pin);
            if rootfs.exists() {
                return Ok(rootfs);
            }
        }
        std::fs::create_dir_all(&images_dir)?;
        let tmp = images_dir.join(format!(".staging-{}", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp)?;
        // Best-effort cleanup of the temp dir on any early return.
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _guard = Cleanup(tmp.clone());

        let skopeo = std::env::var("DARUDE_SKOPEO").unwrap_or_else(|_| "skopeo".into());
        let umoci = std::env::var("DARUDE_UMOCI").unwrap_or_else(|_| "umoci".into());
        let oci_layout = tmp.join("oci");

        let src = match archive {
            Some(p) => {
                if !p.exists() {
                    return Err(anyhow!(
                        "instance image archive not found: {} (runtime.archive)",
                        p.display()
                    ));
                }
                oci_copy_source(p)
            }
            None => {
                let allow = std::env::var("DARUDE_ALLOW_REGISTRY_PULL")
                    .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                    .unwrap_or(false);
                if pin.is_none() {
                    return Err(anyhow!(
                        "image `{image}` is un-pinned and has no local archive — \
                         an un-pinned ref needs a runtime.archive (a registry pull requires a digest pin)"
                    ));
                }
                if !allow {
                    return Err(anyhow!(
                        "image `{image}` has no local archive and registry pull is disabled — \
                         ship the bytes via runtime.archive, or set DARUDE_ALLOW_REGISTRY_PULL=1 \
                         (note: a pull gives the control plane ambient egress, unproxied)"
                    ));
                }
                format!("docker://{image}")
            }
        };

        tracing::info!(%image, %src, "stage image: skopeo copy (this can take a while on first launch)");
        let st = std::process::Command::new(&skopeo)
            .arg("copy")
            // The archive's own digest is the release's identity; without
            // this, skopeo may recompress a layer and change it.
            .arg("--preserve-digests")
            .arg(&src)
            .arg(format!("oci:{}:img", oci_layout.display()))
            .status()
            .with_context(|| format!("running `{skopeo} copy {src}` (is skopeo installed?)"))?;
        if !st.success() {
            return Err(anyhow!("skopeo copy of {src} failed ({st})"));
        }
        tracing::info!(%image, "stage image: skopeo copy done");

        // The staged image's actual manifest digest. With a pin, verify against
        // it (fail-closed) — so we run exactly the named bytes, the identity an
        // admin grants a tier against. Without a pin (local first-party
        // archive), *discover* it: it's the true content digest, just not
        // declared, and the source is local bytes we produced.
        let got = read_oci_index_digest(&oci_layout)
            .with_context(|| "reading staged OCI index digest")?;
        if let Some(pin) = pin {
            if got != pin {
                return Err(anyhow!(
                    "this release's image is {pin}, but {src} now holds {got}; \
                     update the grain to the app's current release"
                ));
            }
        }

        // Dedupe by the (verified or discovered) digest — re-staging the same
        // bytes reuses the unpacked rootfs.
        let rootfs = cache_for(&got);
        if rootfs.exists() {
            return Ok(rootfs);
        }

        tracing::info!(%image, digest = %got, "stage image: umoci unpack");
        let st = std::process::Command::new(&umoci)
            .arg("unpack")
            .arg("--rootless")
            .arg("--image")
            .arg(format!("{}:img", oci_layout.display()))
            .arg(tmp.join("unpacked"))
            .status()
            .with_context(|| format!("running `{umoci} unpack` (is umoci installed?)"))?;
        if !st.success() {
            return Err(anyhow!("umoci unpack of {image} failed ({st})"));
        }
        if let Some(parent) = rootfs.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Two instances of the same (cold) image can stage concurrently;
        // whoever renames second hits the already-populated cache dir
        // (ENOTEMPTY). The digest names identical bytes, so losing the
        // race IS success — use the winner's rootfs.
        if let Err(e) = std::fs::rename(tmp.join("unpacked").join("rootfs"), &rootfs) {
            if !rootfs.is_dir() {
                return Err(e).with_context(|| "moving unpacked image rootfs into the cache");
            }
            tracing::debug!(rootfs = %rootfs.display(), "stage image: lost the cache race; reusing winner");
        }
        tracing::info!(%image, digest = %got, rootfs = %rootfs.display(), "stage image: rootfs cached");
        Ok(rootfs)
    }
}

/// Build the OCI spec for a grain. The unpacked image *is* the rootfs (its own
/// `/usr` + toolchain), so nothing of the host is bound in: no host `/usr`, no
/// workspace, no `$PATH` resolution or `/darude/bin` rewrite of argv[0] (the
/// binary lives in the image and runs verbatim). Only the platform's run
/// and state dirs are bound writable: the run dir carries `session.sock` /
/// `http.sock` (the grain ABI), and the state dir is the grain's persistent
/// private storage and `HOME`, so an app's caches/config survive restarts even
/// though the image root is overlay-ephemeral. Pure but for the bind-source
/// existence check.
#[allow(clippy::too_many_arguments)]
pub(super) fn gvisor_oci_spec_image(
    rootfs: PathBuf,
    command: &[String],
    env: &[(String, String)],
    run_dir: &std::path::Path,
    state_dir: &std::path::Path,
    bridged: bool,
    caps: &[String],
    volume_binds: &[OciBind],
) -> std::result::Result<OciGrainSpec, String> {
    if command.is_empty() {
        return Err(
            "image runtime requires an explicit command (image CMD/Entrypoint is not read yet)"
                .into(),
        );
    }

    let mut binds = vec![
        OciBind {
            source: run_dir.to_path_buf(),
            destination: "/darude/run".into(),
            readonly: false,
        },
        OciBind {
            source: state_dir.to_path_buf(),
            destination: "/darude/state".into(),
            readonly: false,
        },
    ];
    // The mount plane (docs/fs-caps.md): volume-backed requires slots,
    // resolved by the caller. Under gVisor the gofer mediates these
    // exactly like the state dir; `readonly` is kernel-enforced.
    binds.extend_from_slice(volume_binds);

    // A bridged image grain (proxied egress and/or http ingress) is launched
    // under the static bridge: the spawn path has already wrapped argv as
    // `[<bridge-host-path>, <bridge flags…>, --, <image cmd>…]`. The bridge is
    // a host binary, so bind it into the image at /darude/bin and rewrite
    // argv[0] to that in-sandbox path; the *inner* command (after `--`) stays
    // an image path, run by the bridge via the image's own PATH. (An unbridged
    // image runs its argv verbatim — argv[0] lives in the image, nothing of
    // the host is bound.)
    let mut argv = command.to_vec();
    if bridged {
        let in_bin = "/darude/bin/darude-egress-bridge";
        binds.push(OciBind {
            source: PathBuf::from(&argv[0]),
            destination: in_bin.to_string(),
            readonly: true,
        });
        argv[0] = in_bin.to_string();
    }
    // The image provides its own PATH/toolchain. Just ensure HOME + the XDG
    // caches resolve to the persistent state dir (installs/config survive the
    // ephemeral root overlay), and default a conventional PATH only if the
    // manifest set none (OCI needs one to resolve a bare argv[0] like
    // `opencode`).
    let mut env = env.to_vec();
    let ensure = |env: &mut Vec<(String, String)>, k: &str, v: &str| {
        if !env.iter().any(|(ek, _)| ek == k) {
            env.push((k.to_string(), v.to_string()));
        }
    };
    ensure(&mut env, "HOME", "/darude/state");
    ensure(&mut env, "XDG_CACHE_HOME", "/darude/state/cache");
    ensure(&mut env, "XDG_DATA_HOME", "/darude/state/data");
    ensure(&mut env, "XDG_CONFIG_HOME", "/darude/state/config");
    ensure(&mut env, "PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin");

    Ok(OciGrainSpec {
        hostname: None,
        rootfs,
        // The shared image rootfs stays pristine; a runsc overlay backs in-image
        // writes (see `runsc_global_flags`' `overlay`).
        root_readonly: false,
        command: argv,
        env,
        binds,
        // Run from the grain's persistent state (also HOME); the image's own
        // WORKDIR isn't read yet.
        cwd: "/darude/state".into(),
        limits: {
            let (cpu_quota_us, cpu_period_us) =
                cpu_bandwidth(std::env::var("DARUDE_GRAIN_CPUS").ok().as_deref());
            OciResourceLimits {
                // Heavier than a binary grain: an image bundles a dev toolchain
                // (compilers, language servers) that builds and runs code.
                memory_bytes: Some(2 * 1024 * 1024 * 1024),
                pids: Some(2048),
                cpu_quota_us,
                cpu_period_us,
            }
        },
        cgroups_path: None,
        caps: caps.to_vec(),
    })
}

/// Add a single-uid user namespace to a crun OCI spec for rootless launch:
/// a `user` namespace plus a 1-wide map of container root → the host uid/gid.
/// One identity needs no `/etc/subuid` range or `newuidmap` helper, so an
/// unprivileged platformd can run crun directly (mirrors runsc `--rootless`).
pub(super) fn apply_rootless_userns(cfg: &mut serde_json::Value, uid: u32, gid: u32) {
    if let Some(ns) = cfg["linux"]["namespaces"].as_array_mut() {
        if !ns.iter().any(|n| n.get("type").and_then(|t| t.as_str()) == Some("user")) {
            ns.push(serde_json::json!({ "type": "user" }));
        }
    }
    cfg["linux"]["uidMappings"] =
        serde_json::json!([{ "containerID": 0, "hostID": uid, "size": 1 }]);
    cfg["linux"]["gidMappings"] =
        serde_json::json!([{ "containerID": 0, "hostID": gid, "size": 1 }]);
    // The base spec's devpts stanza carries `gid=5` (the tty group), the
    // standard OCI template. Under a 1-wide gid map, gid 5 is unmapped in
    // the new user namespace and the kernel refuses the option: the grain
    // dies at launch with "mount `devpts` to `dev/pts`: Invalid argument"
    // (seen on every hosted CI run). crun's own `spec --rootless` omits
    // the option for the same reason; so do we. The range-mapped variant
    // keeps it — there gid 5 lands on a real host sub-gid.
    if let Some(mounts) = cfg["mounts"].as_array_mut() {
        for m in mounts.iter_mut() {
            if m["type"].as_str() != Some("devpts") {
                continue;
            }
            if let Some(opts) = m["options"].as_array_mut() {
                opts.retain(|o| o.as_str().is_none_or(|s| !s.starts_with("gid=")));
            }
        }
    }
}

/// Add a **range-mapped** user namespace to an OCI spec for a rootless grain
/// that drops to a *second* uid inside the sandbox (a bundled server which
/// refuses to run as root — e.g. Outline/miniflux's PostgreSQL drops to uid
/// 999). The single-uid `apply_rootless_userns` maps only container-root → the
/// host uid, so any other container uid is unmapped: the gofer cannot `chown` a
/// host-backed state file to it, and Postgres' `initdb`/server (which require
/// the data dir to be *owned* by the running uid) fail with EACCES. This maps
/// container-root → the host uid (size 1) **plus** container ids `1..=count` →
/// the host's delegated sub-id range, so container uid 999 lands on a real
/// (unprivileged) host sub-uid the gofer can reown. Container-root still maps to
/// the platform uid, so at-rest state owned by container-root stays readable by
/// platformd (the grain normalizes the drop-uid files back to root on clean
/// shutdown). Mirrors how compose grains get multi-uid via podman's
/// range-mapped userns; requires `/etc/subuid`+`/etc/subgid` delegation and the
/// `newuidmap`/`newgidmap` setuid helpers (which runsc invokes).
pub(super) fn apply_range_userns(
    cfg: &mut serde_json::Value,
    uid: u32,
    gid: u32,
    sub_uid_base: u32,
    sub_uid_count: u32,
    sub_gid_base: u32,
    sub_gid_count: u32,
) {
    if let Some(ns) = cfg["linux"]["namespaces"].as_array_mut() {
        if !ns.iter().any(|n| n.get("type").and_then(|t| t.as_str()) == Some("user")) {
            ns.push(serde_json::json!({ "type": "user" }));
        }
    }
    cfg["linux"]["uidMappings"] = serde_json::json!([
        { "containerID": 0, "hostID": uid, "size": 1 },
        { "containerID": 1, "hostID": sub_uid_base, "size": sub_uid_count },
    ]);
    cfg["linux"]["gidMappings"] = serde_json::json!([
        { "containerID": 0, "hostID": gid, "size": 1 },
        { "containerID": 1, "hostID": sub_gid_base, "size": sub_gid_count },
    ]);
}

/// Look up the login name for a uid via `/etc/passwd` (no libc/unsafe). Used to
/// match a `/etc/subuid` line, which may be keyed by name or by uid.
pub(super) fn username_for_uid(uid: u32) -> Option<String> {
    let id = uid.to_string();
    for line in std::fs::read_to_string("/etc/passwd").ok()?.lines() {
        let f: Vec<&str> = line.split(':').collect();
        if f.len() >= 3 && f[2] == id {
            return Some(f[0].to_string());
        }
    }
    None
}

/// Resolve the contiguous sub-id range delegated to a uid/gid from
/// `/etc/subuid` or `/etc/subgid` (the same files `newuidmap`/`newgidmap`
/// authorize against). Lines are `name-or-id:base:count`. Env overrides win for
/// hosts that delegate ranges differently: `DARUDE_SUBUID_BASE`+
/// `DARUDE_SUBUID_COUNT` (and the `_SUBGID_` pair). Returns `(base, count)`.
pub(super) fn resolve_subid_range(
    path: &str,
    env_base: &str,
    env_count: &str,
    id: u32,
    name: Option<&str>,
) -> Option<(u32, u32)> {
    if let (Ok(b), Ok(c)) = (std::env::var(env_base), std::env::var(env_count)) {
        if let (Ok(b), Ok(c)) = (b.parse::<u32>(), c.parse::<u32>()) {
            return Some((b, c));
        }
    }
    let id_s = id.to_string();
    for line in std::fs::read_to_string(path).ok()?.lines() {
        let mut it = line.split(':');
        let who = it.next()?;
        let base: u32 = it.next()?.parse().ok()?;
        let count: u32 = it.next()?.parse().ok()?;
        if who == id_s || Some(who) == name {
            return Some((base, count));
        }
    }
    None
}

/// The skopeo source string for a local image: an OCI layout *directory* is
/// `oci:<path>`, a *file* (a `.tar` archive) is `oci-archive:<path>`. Both are
/// copied into a fresh layout we can verify + unpack.
pub(super) fn oci_copy_source(path: &std::path::Path) -> String {
    if path.is_dir() {
        format!("oci:{}", path.display())
    } else {
        format!("oci-archive:{}", path.display())
    }
}

/// Read the image manifest digest from a staged OCI layout's `index.json`.
/// That digest is exactly what `repo@sha256:<digest>` names, so comparing it
/// to the manifest pin verifies we run the named bytes. Errors if the index is
/// missing/malformed or carries no manifest.
pub(super) fn read_oci_index_digest(layout_dir: &std::path::Path) -> Result<String> {
    let index = layout_dir.join("index.json");
    let bytes = std::fs::read(&index).with_context(|| format!("read {}", index.display()))?;
    let v: serde_json::Value =
        serde_json::from_slice(&bytes).with_context(|| format!("parse {}", index.display()))?;
    v.get("manifests")
        .and_then(|m| m.get(0))
        .and_then(|m| m.get("digest"))
        .and_then(|d| d.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| anyhow!("no manifest digest in {}", index.display()))
}

/// CPU bandwidth for one grain from `DARUDE_GRAIN_CPUS` (a number of
/// CPUs, fractional allowed; default 2; `0` means unlimited), as the
/// OCI `(quota, period)` pair over a 100 ms period. Memory and pids
/// already default to hard caps; without a CPU cap one grain spinning
/// every core starves the platform process and every other grain on the
/// box, which a hostile or merely runaway grain will do.
pub(super) fn cpu_bandwidth(cpus: Option<&str>) -> (Option<i64>, Option<u64>) {
    const PERIOD_US: u64 = 100_000;
    let cpus = match cpus.map(str::trim) {
        None | Some("") => 2.0,
        Some(raw) => match raw.parse::<f64>() {
            Ok(v) if v.is_finite() && v >= 0.0 => v,
            _ => {
                tracing::warn!("DARUDE_GRAIN_CPUS={raw:?} is not a CPU count; using 2");
                2.0
            }
        },
    };
    if cpus == 0.0 {
        return (None, None);
    }
    // At least 1 ms of quota, so a tiny fraction never rounds to "none".
    let quota = ((cpus * PERIOD_US as f64).round() as i64).max(1_000);
    (Some(quota), Some(PERIOD_US))
}

/// How this launch treats the OCI resource limits: enforced under a
/// writable cgroup-v2 subtree, or advisory (written into the spec but
/// binding nothing). Shared by the runsc and crun paths so both log the
/// same way and honour `DARUDE_RUNSC_IGNORE_CGROUPS` identically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CgroupDecision {
    /// The delegated subtree the grain's cgroup nests under; `None` means
    /// the limits are advisory.
    pub enforce_under: Option<String>,
    /// What decided it: the operator's override, or the host probe.
    pub source: CgroupSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CgroupSource {
    /// `DARUDE_RUNSC_IGNORE_CGROUPS=1`: limits off by operator choice.
    ForcedOff,
    /// `DARUDE_RUNSC_IGNORE_CGROUPS=0`: enforce even if the probe found
    /// nothing (the launch then fails at runsc/crun rather than silently
    /// running unlimited).
    ForcedOn,
    /// Unset: whatever the probe found.
    Probed,
}

impl CgroupDecision {
    /// Whether runsc gets `--ignore-cgroups`. Only a probe that found
    /// nothing (or an explicit off) ignores; forced-on never does, so a
    /// host that cannot deliver the limits fails the launch loudly.
    pub fn ignore_cgroups(&self) -> bool {
        match self.source {
            CgroupSource::ForcedOff => true,
            CgroupSource::ForcedOn => false,
            CgroupSource::Probed => self.enforce_under.is_none(),
        }
    }

    /// The grain's own cgroup path under the delegated subtree, when enforcing.
    pub fn grain_cgroup(&self, instance_id: &str) -> Option<String> {
        self.enforce_under
            .as_ref()
            .filter(|_| !self.ignore_cgroups())
            .map(|b| format!("{}/grain-{instance_id}", b.trim_end_matches('/')))
    }

    /// Fail loud, not silent: an operator reading the log must be able to
    /// tell that a grain's memory/pid/CPU caps are not binding.
    pub fn warn_if_advisory(&self, instance_id: &str) {
        match (self.source, self.enforce_under.is_some()) {
            (_, true) => {}
            (CgroupSource::ForcedOff, false) => tracing::warn!(
                instance = %instance_id,
                "cgroup limits are ADVISORY for this grain: disabled by \
                 DARUDE_RUNSC_IGNORE_CGROUPS=1 (memory/pid/CPU caps do not bind)"
            ),
            (CgroupSource::ForcedOn, false) => tracing::error!(
                instance = %instance_id,
                "DARUDE_RUNSC_IGNORE_CGROUPS=0 but no writable delegated cgroup-v2 \
                 subtree was found; the launch will fail rather than run unlimited"
            ),
            (CgroupSource::Probed, false) => tracing::warn!(
                instance = %instance_id,
                "cgroup limits are ADVISORY for this grain: no writable delegated \
                 cgroup-v2 subtree (run platformd under a systemd unit with \
                 Delegate=yes, or as root on a cgroup-v2 host); memory/pid/CPU \
                 caps do not bind"
            ),
        }
    }
}

/// The decision for this host and environment. Pure over its inputs via
/// `cgroup_decision_from`; this reads the real probe and env.
pub fn cgroup_decision() -> CgroupDecision {
    let detected = cgroup2_enforceable(
        std::path::Path::new("/sys/fs/cgroup"),
        &std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default(),
    );
    cgroup_decision_from(detected, std::env::var("DARUDE_RUNSC_IGNORE_CGROUPS").ok().as_deref())
}

pub(super) fn cgroup_decision_from(
    detected: Option<String>,
    override_var: Option<&str>,
) -> CgroupDecision {
    match override_var {
        Some("1") | Some("true") => {
            CgroupDecision { enforce_under: None, source: CgroupSource::ForcedOff }
        }
        Some("0") | Some("false") => {
            CgroupDecision { enforce_under: detected, source: CgroupSource::ForcedOn }
        }
        _ => CgroupDecision { enforce_under: detected, source: CgroupSource::Probed },
    }
}

/// Boot-time version of `warn_if_advisory`: one line at startup saying
/// whether grain resource limits will bind on this host at all, so the
/// operator does not have to wait for the first launch to find out.
pub fn log_cgroup_enforcement_at_boot() {
    let d = cgroup_decision();
    match (&d.enforce_under, d.source) {
        (Some(base), _) => {
            tracing::info!(cgroup_base = %base, "grain resource limits: enforced (cgroup v2)")
        }
        (None, CgroupSource::ForcedOff) => tracing::warn!(
            "grain resource limits are ADVISORY: DARUDE_RUNSC_IGNORE_CGROUPS=1 (every \
             grain's memory/pid/CPU caps are written but not enforced)"
        ),
        (None, CgroupSource::ForcedOn) => tracing::error!(
            "DARUDE_RUNSC_IGNORE_CGROUPS=0 but no writable delegated cgroup-v2 subtree \
             was found; every grain launch will fail until one is delegated"
        ),
        (None, CgroupSource::Probed) => tracing::warn!(
            "grain resource limits are ADVISORY: no writable delegated cgroup-v2 subtree \
             (run platformd under a systemd unit with Delegate=yes, or as root on a \
             cgroup-v2 host). Every grain's memory/pid/CPU caps are written but not \
             enforced. Set DARUDE_RUNSC_IGNORE_CGROUPS=1 to acknowledge, or =0 to \
             refuse launches instead."
        ),
    }
}

/// Decide whether the gVisor tier can *enforce* the OCI resource limits, and
/// under which cgroup-v2 subtree. Enforcement needs a unified cgroup-v2
/// hierarchy that has *delegated* a writable subtree to platformd — a systemd
/// slice with `Delegate=yes`, or platformd as root on a complete cgroup2 host.
/// Returns that subtree's absolute path (the grain's cgroup nests under it);
/// `None` means "no writable cgroup" → the supervisor passes `--ignore-cgroups`
/// so a limit-less launch degrades gracefully instead of hard-failing (legacy
/// v1 hosts, or rootless without delegation). Reads `proc_self_cgroup` (the
/// contents of `/proc/self/cgroup`) and the files under `sysfs_cgroup`.
/// A manifest id reduced to a legal hostname label (RFC 1123): lowercase
/// alnum + dashes, no leading/trailing dash, <= 63 chars. Empty input
/// (or an id with nothing usable) falls back to "grain".
pub(super) fn sanitize_hostname(app_id: &str) -> String {
    let mut out: String = app_id
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() {
                c
            } else {
                '-'
            }
        })
        .collect();
    out.truncate(63);
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "grain".into()
    } else {
        trimmed
    }
}

pub(super) fn cgroup2_enforceable(
    sysfs_cgroup: &std::path::Path,
    proc_self_cgroup: &str,
) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;
    // A cgroup-v2 unified root carries cgroup.controllers; a v1/hybrid mount
    // (per-controller dirs) does not — we only target the unified hierarchy.
    if !sysfs_cgroup.join("cgroup.controllers").exists() {
        return None;
    }
    // Our own cgroup is the unified ("0::<path>") line of /proc/self/cgroup.
    let rel = proc_self_cgroup.lines().find_map(|l| l.strip_prefix("0::"))?.trim();
    let dir = sysfs_cgroup.join(rel.trim_start_matches('/'));
    // The controllers we cap (memory, pids) must be delegated into our subtree
    // — a delegated parent lists them in our cgroup.controllers.
    let ctrls = std::fs::read_to_string(dir.join("cgroup.controllers")).ok()?;
    let has = |c: &str| ctrls.split_whitespace().any(|x| x == c);
    if !has("memory") || !has("pids") {
        return None;
    }
    // And the subtree must be writable, so runsc can create the grain's child
    // cgroup. access(W_OK) reflects the delegation for platformd's (non-root)
    // uid; as root it's always writable, which is the correct answer there.
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    if unsafe { libc::access(c.as_ptr(), libc::W_OK) } != 0 {
        return None;
    }
    // Listed + writable is necessary but NOT sufficient: the controllers must
    // be enableable for children via cgroup.subtree_control, and the kernel's
    // no-internal-process rule forbids exactly that in the environment that
    // passes every check above — a privileged Docker container's root cgroup
    // (the stock deploy), which already hosts processes. There runsc dies at
    // launch writing subtree_control ("operation not supported") and crun's
    // child cgroup never grows a memory.max. Probe what the runtime will do:
    // enabled already, or enableable now, else honestly not enforceable (the
    // caller then launches limit-less, matching the bwrap tier).
    let sub = dir.join("cgroup.subtree_control");
    let enabled = std::fs::read_to_string(&sub).unwrap_or_default();
    let on = |c: &str| enabled.split_whitespace().any(|x| x == c);
    if !(on("memory") && on("pids")) && std::fs::write(&sub, "+memory +pids").is_err() {
        return None;
    }
    Some(if rel.starts_with('/') { rel.to_string() } else { format!("/{rel}") })
}

/// Spawn a task that pipes the child process's stdout/stderr into our
/// tracing log, line by line, with the instance's `[<app-id>]` prefix.
/// Tail one of the child's output streams into the grain's own log
/// file (the shell's /api/instances/:id/log source). The old behavior
/// — dumping every grain's output into platformd's combined stream —
/// survives only at debug level, so the service log stays readable.
pub(super) fn tail_lines<R>(
    stream: R,
    log: Rc<crate::grain_log::GrainLog>,
    tag: &'static str,
    prefix: String,
) where
    R: tokio::io::AsyncRead + Unpin + 'static,
{
    use tokio::io::AsyncBufReadExt;
    tokio::task::spawn_local(async move {
        let mut reader = tokio::io::BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) => return,
                Ok(_) => {
                    let l = line.trim_end_matches(['\n', '\r']);
                    log.line(tag, l);
                    tracing::debug!("{prefix} {l}");
                }
                Err(e) => {
                    tracing::warn!("supervisor: read child stream: {e}");
                    return;
                }
            }
        }
    });
}

/// Remove a runsc container's metadata from its --root (the
/// `<cid>_sandbox:<cid>.state` file and its `.lock`), for a container runsc
/// reports stopped but `delete --force` couldn't clear. Returns how many
/// files it removed.
/// Whether the sandbox process runsc recorded for `cid` is still a live
/// runsc process (runsc runs in platformd's pid namespace). False when the
/// state can't be read, the pid is gone, or it now belongs to something
/// else: a recycled pid must never make a dead container look alive.
pub(super) fn runsc_sandbox_alive(root: &std::path::Path, cid: &str) -> bool {
    let state = root.join(format!("{cid}_sandbox:{cid}.state"));
    let pid = std::fs::read(&state)
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v["sandbox"]["pid"].as_i64())
        .filter(|p| *p > 0);
    let Some(pid) = pid else { return false };
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|c| String::from_utf8_lossy(&c).contains("runsc"))
        .unwrap_or(false)
}

pub(super) fn clear_runsc_state_files(root: &std::path::Path, cid: &str) -> usize {
    let prefix = format!("{cid}_sandbox:");
    let Ok(entries) = std::fs::read_dir(root) else { return 0 };
    entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
        .filter(|e| std::fs::remove_file(e.path()).is_ok())
        .count()
}

/// Remove a crun container state dir that `crun delete --force` couldn't,
/// when nothing runs there. Two shapes seen after a container restart
/// killed crun mid-teardown: config.json gone (crun can read no state —
/// `crun_status` None), and a "stopped" container whose recorded pid no
/// longer exists (delete fails opening its pidfd). Whatever crun reports as
/// running, created or paused is left alone; with no readable state the dir
/// goes only if its recorded pid is not a live process (crun runs in
/// platformd's pid namespace). True iff it removed the dir.
pub(super) fn clear_dead_crun_state(dir: &std::path::Path, crun_status: Option<&str>) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let dead = match crun_status {
        Some("stopped") => true,
        Some(_) => false,
        None => std::fs::read_to_string(dir.join("status"))
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .and_then(|v| v["pid"].as_u64())
            .is_none_or(|pid| !std::path::Path::new(&format!("/proc/{pid}")).exists()),
    };
    dead && std::fs::remove_dir_all(dir).is_ok()
}
