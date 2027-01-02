# Authoring a grain: the contract, the traps, the checklist

The practitioner's guide to adding an app to the catalog. The deep
dives live elsewhere — templates and the startup flow in
[`grain-templates.md`](grain-templates.md), sandbox tiers in
[`isolation-tiers.md`](isolation-tiers.md), how caps lower to every
calling surface in
[`tool-calling-conventions.md`](tool-calling-conventions.md), durable
change-notification in `platformd-rs/docs/durable-held-caps.md` — this
doc is the map, the sharp edges, and the ship checklist.

For owner-configured integrations, see [OAuth callbacks](oauth-callbacks.md).
The [shared schema generator](../platformd-rs/crates/schema-gen/src/lib.rs)
builds introspectable interfaces from method and record definitions. See
[Google Bridge](../platformd-rs/crates/apps/google-bridge/) for a pinned
Discovery implementation.

Motivating context: porting the current catalog surfaced the same
handful of bugs over and over, and none of them show up on a grain's
*first* boot. Mealie boot-looped after hibernation (an unconditional
`ln -sfn` into a dir its root could no longer write), miniflux
boot-looped after hibernation (a root-side `initdb` probe that could
no longer *read* the cluster it was probing), hedgedoc's capability
surface silently never came up on a fresh instance (the bridge's
first session raced the app's lazy note-create). All three shipped
"live-verified." The verification was of the first boot.

## 1. What you're building

A grain is one sandboxed process tree plus three contracts:

- **State** — a private directory, bind-mounted at
  `$DARUDE_STATE_DIR` (host side: `data/instances/<id>/state`). The
  only thing that survives restart and hibernation.
- **HTTP** (optional) — serve your UI on the Unix socket at
  `$DARUDE_HTTP_SOCKET`. The platform proxies to it and *injects
  identity* (§4). Declaring `port:` in the manifest instead makes the
  platform bridge the socket to your TCP port for you.
- **Capability surface** (optional but what makes a grain
  agent-usable) — a capnp interface registered by dialing
  `$DARUDE_PLATFORM_SOCKET` and calling `Bootstrap.registerGrain`
  (§5). **Readiness = the register call arriving** (for HTTP-only
  grains with no capnp surface, `http.sock` binding is the gate), so
  register last, after everything the surface depends on is actually
  up.

Environment a grain can rely on: `DARUDE_STATE_DIR`,
`DARUDE_RUN_DIR` (the ephemeral run dir for sockets and derived
secrets — never templated, never cloned), `DARUDE_INSTANCE_ID`,
`DARUDE_HTTP_SOCKET` (when the manifest has an HTTP surface),
`DARUDE_PLATFORM_SOCKET` (when it has a capnp surface),
`DARUDE_GRAIN_HOST` / `DARUDE_GRAIN_URL` (its public origin, when
routed), and — egress grains only — `HTTPS_PROXY` (§6). Everything else in the
image's env is yours to define; image grains get the *platform's*
manifest `command` env, not the image's baked `ENV` (restate what you
need in `start.sh` — mealie's does).

Two grain shapes in practice:

- **First-party Rust** (`platformd-rs/crates/apps/*`): a single musl
  binary, packed by `scripts/pack-first-party.sh`. Cheap, no
  template needed.
- **Bridged third-party** (`apps/*`): upstream app + a small Rust
  bridge translating capnp ↔ the app's REST/realtime API, packed by
  `fetch.sh` into an OCI `img.tar` (`scripts/pack-app-image.sh`,
  daemonless skopeo+umoci). Copy the nearest existing port: memos
  (patched Go app), mealie (unpatched, sso shim), grist (native
  forward-auth), photoprism (prebuilt upstream package, packed to an image).

## 2. The five boots (write start.sh for all of them)

Your grain will boot in five distinct situations, and **only the
first one is the one you'll test by default**:

| Boot | State dir contains | Who owns it |
| --- | --- | --- |
| 1. Cold first boot | nothing | root (fresh mkdir) |
| 2. Template build | nothing → sealed at exit | root |
| 3. Clone first boot | the sealed template | root (clone normalizes) |
| 4. Restart / stop-start | everything you wrote | **whatever you chowned it to** |
| 5. Hibernation wake | everything you wrote | **whatever you chowned it to** |

Boots 4 and 5 are where ports die, because of one platform rule:

> **A grain starts as uid 0 with an EMPTY capability set.** The
> manifest's `caps:` list is everything you get, granted for the
> privilege-drop dance and nothing else. In particular there is no
> `CAP_DAC_OVERRIDE`: your root **cannot read or write inside a
> `0700` directory owned by the uid you dropped to on the previous
> boot.** `CAP_CHOWN` (if granted) still works — chown doesn't need
> read access — which is exactly the asymmetry that makes these bugs
> so easy to write.

The three laws that fall out, each learned the hard way:

1. **Create-if-absent, never recreate.** An unconditional `ln -sfn`,
   `cp`, `mkdir`+`chmod`, or config rewrite that succeeds on boot 1
   will EACCES on boot 4 once the target dir is owned by the dropped
   uid. Guard every state mutation:
   `[ "$(readlink "$p")" = "$want" ] || ln -sfn "$want" "$p"`
   (the mealie `.secret` fix, `apps/mealie/start.sh`).
2. **Probe as the uid that owns the thing.** A root-side
   `[ -s "$PGDATA/PG_VERSION" ]` can't even stat inside `0700`
   uid-999 pgdata, concludes "no cluster", and the initdb it triggers
   refuses on the non-empty dir — a wake boot-loop. Run existence
   probes *after* the ownership normalization, *as the service uid*
   (the miniflux fix: `pg_run test -s ...`,
   `apps/miniflux/start.sh`).
3. **Normalize ownership every boot, then drop.** Template clones
   land root-owned; hibernated state lands service-uid-owned. Chmod
   while you still own it (`CAP_CHOWN` doesn't grant chmod), then
   `chown -R` to the service uid, then drop via
   `setpriv --reuid` (gVisor virtualizes the setuid; grant
   `CAP_SETUID`/`CAP_SETGID`/`CAP_CHOWN` in the manifest). If your
   supervisor shell later signals that cross-uid process, it needs
   `CAP_KILL` too — even `kill -0` (mealie found this live).

Corollary: **secrets the app mints must not land in `state/`** if the
grain is templated — the seal would ship one signing key to every
clone. Point them into a `run/` subdir via a symlink planted in state
(the template then carries only the dangling link; each clone mints
its own). Worked example and full rules: `grain-templates.md`.

## 3. Readiness

- The gate is `registerGrain` (bridge grains) or `http.sock` (grains
  with no capnp surface). Register **last** — after migrations, after
  the upstream app answers, after the bridge can actually serve a
  session. A grain that registers early makes the platform proxy
  requests into a half-booted app.
- Set `ready_secs` with a cold-cache margin. Measured live: a mealie
  template *wake* under gVisor took ~35s warm and **~125s** on a
  cold-cache host. The supervisor now treats a missed gate as an
  alert, not a verdict (the grain is still promoted when registration
  arrives late), but everything queued on readiness — powerbox
  replay, HTTP wake — stalls until then. Budget 2–4× your warm
  number.
- Hibernation (`hibernate.idle_secs`) is not opt-in polish; the shell
  wakes grains on HTTP and the broker wakes them on capability use,
  so your grain **will** cycle through boot 5 in normal use. If you
  only test boots 1–3, you shipped untested code to every idle
  instance.

## 4. Identity: pick one of four auth models

The shell owns login; a grain never sees a password or the shell
session cookie. Per-request identity arrives as proxy-injected
headers (`X-Darude-User-Id`, `X-Darude-Username`,
`X-Darude-Display-Name`, `X-Darude-Permissions`, stripped from any
inbound request). What varies is how much the app can consume:

| Model | When | Example |
| --- | --- | --- |
| **Native forward-auth** | app has a trusted-header mode | grist (`GRIST_FORWARD_AUTH_HEADER`) |
| **Trust patch** | app is built from source anyway; you want real per-user attribution | memos, miniflux (one middleware trusting `X-Darude-Username`) |
| **Provisioning sso shim** | upstream binary unpatched, cookie/token auth, but the app has a user-admin API | mealie (`mealie-sso` auto-creates a per-accessor user over REST, injects its Bearer + stamps the SPA cookie) |
| **Public mode** | the grain boundary *is* the auth; one grain = one library | photoprism, hedgedoc |

Two hard-won notes on the public/single-account models:

- If the web UI can't enforce a read-only grant, **gate HTTP at the
  proxy** with the route's `require:` (photoprism: `require: [write]`
  — a `read` grant keeps the cap surface, which the bridge *does*
  enforce, and is refused the UI it can't be held to). Never ship a
  "view" share that's secretly writable.
- Avatars: embed `/_darude/avatar/{user-id}.webp` — the proxy serves
  it; your grain never handles the bytes.

## 5. The bridge: sessions, schemas, rights

The capnp bridge is what makes your grain a *tool* and not just a
website. Serve it with `darude_runtime::sessions::serve_sessions`
(or `serve_grain` with a `GrainProfile` if you declare runtime
slots): it dials `$DARUDE_PLATFORM_SOCKET` and registers — that
register call is your readiness signal — and per session your factory
gets a `SessionContext` (principal, rights, the slot-delivered
`requires`) and returns `SessionProvides`
(`platformd-rs/crates/apps/memos-bridge` is the worked example).

- **Ship your schema in the announce.**
  `SessionProvides::add_with_schema(name, cap, TYPE_ID, CGR_BYTES)`
  with the compiled CGR bytes `include_bytes!`d from your build.rs
  output. Right after registration the runtime runs your factory once
  (platform context) and `GrainCtl.announce`s each named provide —
  this is how the platform *learns* `yourapp.v1` at runtime: the
  powerbox can't offer, the agent can't introspect, and
  `docs/tool-calling-conventions.md` can't lower an interface the
  claims table never saw. No claim ⇒ `POST /api/powerbox/offer` fails
  with `source grain <id> does not export interface yourapp.v1, and
  has not announced serving it`.
- **Your factory runs immediately at registration, against a virgin
  app** — the announce pass above, and an eager `initSession` can
  arrive the instant readiness lands. If your session-open path
  depends on the app being "used once" — hedgedoc's fixed note only
  exists after the first HTTP visit, and its auto-create answers with
  a cookie-less 302 — those first runs fail, and with them the schema
  claim above. Make session-open self-sufficient on a fresh instance
  (retry through the app's lazy-init, or do the init in start.sh).
- **Enforce rights in the bridge.** `ctx.rights` carries the grant's
  rights verbatim; the read/write split is *yours* to enforce
  (`deny_if_readonly` in the mealie/hedgedoc bridges is the
  pattern). The manifest's `rights:` comment should say exactly
  what each right unlocks — the launch dialog and share UI render
  from it.
- **Sessions are ephemeral; grants are durable.** capnp references
  die on restart/hibernate; the grant *rows* are the truth, and your
  next `registerGrain` gets the current slot snapshot re-minted from
  them (waking your grain first if it has to). Anything you must
  re-deliver across wakes rides that reconciliation — never
  grain-side state. For "call me when something changes"
  across hibernation, implement `watch` per
  `platformd-rs/docs/durable-held-caps.md`, plus an idempotent
  `changesSince(cursor)` drain.
- **Recreate keys are a compatibility surface.** Any cap your grain
  vends may be eagerly probed for its recreate key by the platform the
  moment it crosses the membrane (docs/membrane-completion.md): your
  `Recreatable.key()` answer — the objectId your
  `restorable.restore()` rebuilds from — is recorded durably and will
  be presented back after restarts, hibernation, and package upgrades.
  Make keys stable *names* (`pad:default`, `watch:<inbox>`), never
  memory addresses or session-relative handles, and keep
  `restore(key)` working across versions (version the key format if
  its shape changes). Not implementing `Recreatable` just leaves the
  cap ephemeral — the right answer for genuinely session-bound
  objects (sinks, cursors).
- Method-design conventions that keep the LLM lowering sane (flat
  requests, `updateMask` for partial updates, paging, schema-comment
  style — the comments ARE the tool descriptions the model reads, and
  the FIRST paragraph of each block is the one the model pays for in
  every prompt: keep it a 1–2 sentence caller-facing summary, detail
  below; the build warns past 250 chars):
  `docs/tool-calling-conventions.md`.
- **Links you return for a person are absolute.** A path like
  `/doc/abc` means nothing outside your grain: an agent that puts it in
  a chat reply gets it resolved against the *chat's* host. Join it to
  your public origin with `darude_runtime::links::grain_url(path)`
  (built on `DARUDE_GRAIN_URL`). Links that live inside your own
  content — a page embedding its attachment — stay relative, so they
  keep working there; say which a field is in its schema comment.

## 6. Egress

`requires.net.egress` is the only way out; everything else is an
empty netns.

- Your process reaches the network **only** through the injected
  `HTTPS_PROXY` (a platform forward proxy on a bind-mounted UDS).
  Most stacks honor it (Go, Python httpx, Node undici); verify yours
  does, or it gets `ENETUNREACH`.
- **UDP rides the same socket.** The bridge also serves a SOCKS5
  proxy — `$DARUDE_SOCKS_PROXY` (socks5h: the proxy resolves, your
  grain still does no DNS) — whose UDP ASSOCIATE relays datagrams
  through the platform proxy's `ASSOCIATE` verb: DHT, UDP trackers,
  STUN. Same allowlist and SSRF filter; recording is per distinct
  host per association. One deliberate divergence: any-host UDP
  permits *public* bare-IP destinations (swarm protocols address
  peers by IP:port), where TCP CONNECT keeps refusing literals unless
  allowlisted. IPv4 only for now, and inbound is reply-routing only —
  your grain is never a listening peer. Configure the app explicitly
  (it is deliberately not in `ALL_PROXY` — HTTP clients that honor
  that var often can't speak SOCKS).
- Pin the allowlist when you can (`egress: [api.openai.com]`);
  `egress: true` still rides the proxy (SSRF/metadata targets
  blocked, every connection a `net.egress` audit row). Allowlist
  entries can be scoped per transport with a `tcp:` / `udp:` prefix
  (`udp:tracker.example.org`); bare entries cover both.
- The bridge's `egress-bridge: warning: could not bring up lo` log
  line is benign under gVisor — loopback works regardless.
- **Synchronous first-fetch is a UX trap**: miniflux fetches a feed
  inside the subscribe call, so "add feed" fails outright on a
  no-egress host. Decide what your grain does when its first
  outbound call fails, and make the error say *why* (the audit row
  will).
- Dev environments behind TLS-intercepting proxies (sandboxed CI)
  reach hosts but fail cert verification. Don't weaken production
  TLS for them; if the app has a per-object escape hatch (miniflux's
  per-feed `allow_self_signed_certificates`), use it as an explicit
  fallback only.

## 7. Packaging, catalog, host deps

- `fetch.sh` owns the whole artifact: fetch/build upstream, apply
  `patches/` (pin them absolutely — a relative glob under the
  checkout silently applies *nothing*), build the bridge (musl if it
  rides inside a glibc-less image), pack `img.tar`, and seal
  `template/` via `platformd build-state-template` (needs the
  release platformd binary; the debug one works when invoked by
  hand).
- **The catalog pins content at install.** Rebuilding `img.tar` (or
  the manifest) does nothing to an already-installed package — the
  boot-time seed skips known `source_url`s. Dev loop: wipe
  (`dev-setup.sh -y`) or `POST /api/apps {"appDir": ...}` to install
  a fresh package row. Budget for this in demo/deploy scripts.
- A digest change also drops the package off any privileged-tier
  grant (`isolation-tiers.md`) — by design. Re-grant after rebuild.
- A grain sees *only* its image: bundle every binary it runs
  (`pack-app-image.sh --busybox` gives you `sh`/`test`/coreutils; add
  `bash`, `setpriv`, service binaries explicitly). `--bin` also copies
  the ldd closure, which is how a shared library dep gets in.
- **Declare host build deps loudly** and add them to
  `scripts/setup-ubuntu.sh`: they're needed at *pack* time now rather
  than at run time, but they're still needed. PhotoPrism hard-requires
  `libvips42` — its ldd closure carries it into the image, so a build
  host without it produces a grain that won't start. That lived in
  nobody's docs until a fresh box hit it.

## 8. The ship checklist

Boot matrix — all five, not just the first:

- [ ] Cold first boot (no template) reaches ready inside `ready_secs`.
- [ ] `platformd build-state-template apps/<x>` seals; a **clone**
      boots from it in seconds.
- [ ] `stop` → `restart` reaches ready (state now owned by your
      service uid — this is the boot that catches Laws 1–3).
- [ ] Hibernate (`idle_secs` elapse) → HTTP wake works; → capability
      wake works (call a tool against the sleeping grain).
- [ ] Restart the *platform*: the grain's offered caps replay into
      their targets on wake (check the chat's toolbox).

Capability surface:

- [ ] `POST /api/powerbox/offer` into a basic-chat succeeds right
      after first ready (proves the registration-time announce claimed
      the schema on a virgin instance).
- [ ] The offered tools appear in the chat's `/api/tools` and a
      scripted `!tool` turn (llm-fake) dispatches one end-to-end.
- [ ] A `read`-rights offer refuses every mutating method with a
      polite, model-readable error.
- [ ] Sever the cap mid-session: the next call fails cleanly, no
      grain crash.

Identity + sharing:

- [ ] Two users share the grain; writes attribute correctly (or the
      single-account model is documented in the manifest comment).
- [ ] A read-only *web* share can't mutate — or the route declares
      `require:` and the README says why.
- [ ] Share link (incl. anonymous if you allow it) redeems, and
      severing the link locks the visitor out on their next request.

Ops honesty:

- [ ] Host deps are in `setup-ubuntu.sh`; image deps are in the
      image.
- [ ] Secrets minted by the app live outside the sealed template.
- [ ] `ready_secs` has cold-cache margin (2–4× warm).
- [ ] The manifest comments say what each right unlocks and what the
      egress list is for — they are user-facing copy, not notes.

If all of that holds, the grain is boring — which is the goal. The
membrane makes every grain's caps auditable and severable for free;
the author's whole job is surviving the five boots and telling the
truth in the manifest.
