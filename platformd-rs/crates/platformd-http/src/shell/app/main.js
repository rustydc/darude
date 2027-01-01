// Shell entry point: the App component wires together routing, the
// sidebar, the top bar, the framed-grain view and the dashboard tabs,
// then mounts into #app. State that the whole shell shares (current user,
// navigation, the share dialog, the refresh tick) lives here and is
// handed to the tabs through AppCtx.
import { html, render, useState, useEffect, useRef } from "@app/preact.js";
import {
  loadMe,
  loadInstances,
  applyInstances,
  loadUsers,
  getJson,
  post,
  send,
  del,
  confirmDeleteInstance,
  uploadAvatar,
  removeAvatar,
  installSessionGuard,
  liveEvents,
} from "@app/api.js";
import { useInterval, useLoader, Avatar, AppIcon, Icon, LogPanel, NameDialog, Feedback } from "@app/ui.js";
import { AppCtx, useApp } from "@app/ctx.js";
import { ProfileDialog } from "@app/agents.js";
import { Notifications } from "@app/notifications.js";
import { ShareDialog } from "@app/dashboard.js";
import { Nav, Page, Switcher, parsePath, routeToPath, pageFor } from "@app/nav.js";
import { GrainDetails, visibleGrains } from "@app/workspace.js";

// PWA: the service worker makes the shell installable and receives Web
// Push. Registration is idempotent; failure just means no push.
if ("serviceWorker" in navigator) {
  navigator.serviceWorker.register("/sw.js").catch((e) => console.warn("sw register:", e));
}

// Platform-served interfaces the platform grants at launch; never a
// slot the launcher fills (mirrors rpc::PLATFORM_SYNTH server-side; a
// platformd-http test fails if the two drift).
const PLATFORM_SYNTH = [
  "spawn.v1",
  "schedule.v1",
  "saver.v1",
  "delegate.v1",
  "self.v1",
  "deliver.v1",
  "shelf.v1",
  "factory.v1",
  "powerbox_request.v1",
  "publish.v1",
  "user-notify.v1",
];

// Fallback poll only — the /api/events SSE stream is what actually
// drives updates (grain states pushed, apps/membrane bumps). This
// interval is the safety net for a dropped stream racing its
// reconnect, or an event kind nothing emits yet.
const REFRESH_MS = 30000;

// --- client-side routing ----------------------------------------------
// The shell is a single page served at /shell/. We mirror the current
// view into the path (/shell/grain/<id> for a framed grain, /shell/<tab>
// for a dashboard tab) so reload and deep links land on the same view.
// The server serves index.html for any /shell/* path.

// mode: "push" (default) | "replace" | "none"
function setUrl(route, mode) {
  if (mode === "none") return;
  const path = routeToPath(route);
  if (mode === "replace") {
    history.replaceState({}, "", path);
    return;
  }
  if (path !== location.pathname) history.pushState({}, "", path);
}

// --- App --------------------------------------------------------------

function App() {
  const [me, setMe] = useState(null);
  const [route, setRoute] = useState({ type: "tab", tab: "" });
  const [currentGrain, setCurrentGrain] = useState(null);
  const [grains, setGrains] = useState([]); // all live grains for the sidebar forest
  const [apps, setApps] = useState([]); // installed packages (dashboard tabs)
  const [shelf, setShelf] = useState([]); // /api/shelf entries: home order, labels, hidden, factories
  const [namedShelves, setNamedShelves] = useState([]); // /api/shelves: curated, shareable collections
  const [shelfManage, setShelfManage] = useState(null); // shelf id whose manage dialog is open
  const [volumes, setVolumes] = useState([]); // /api/volumes: named file trees, owned or shared
  const [volumeManage, setVolumeManage] = useState(null); // volume id whose manage dialog is open
  const [switching, setSwitching] = useState(false);
  const [notificationGrain, openNotifications] = useState(null);
  const [detailsId, setDetailsId] = useState(null);
  const [profileId, editProfile] = useState(null);
  const [agentId, selectAgent] = useState(null);
  const [editor, editName] = useState(null);
  const [notice, setNotice] = useState(null);
  const noticeId = useRef(0);
  const homeView = useRef({ filter: "All", scroll: 0, helpers: false });
  function notify(message, undo) {
    setNotice({ id: ++noticeId.current, message, undo });
  }
  const [listError, setListError] = useState("");
  const [loaded, setLoaded] = useState(false);
  const [failed, setFailed] = useState(false);
  // The access page and inbox share these queues. A failed read
  // must never render as an empty inbox.
  const requests = useLoader(() => me && getJson("/api/powerbox/requests"), [me?.id]);
  const domains = useLoader(() => me && getJson("/api/egress/pending"), [me?.id]);
  const submissions = useLoader(() => me && getJson("/api/publish/requests"), [me?.id]);
  const pending = (requests.data?.requests?.length || 0) + (domains.data?.pending?.length || 0)
    + (submissions.data?.requests?.length || 0);
  const inboxError = !!(requests.error || domains.error || submissions.error);
  const [tick, setTick] = useState(0);
  const [share, setShare] = useState(null);
  const [launchDialog, setLaunchDialog] = useState(null); // {packageId, app, slots} | null
  // Optimistic "starting" placeholders, one per in-flight launch. The
  // launch request blocks while any state templates build (the build
  // runs an invisible grain), so no real row exists yet — these give
  // the sidebar something to show until the grain arrives.
  const [launching, setLaunching] = useState([]);
  // Mobile: whether the sidebar drawer is open (no effect on
  // desktop, where the sidebar is static and #nav-btn is hidden).
  const [navOpen, setNavOpen] = useState(false);

  const grainsRef = useRef([]);
  grainsRef.current = grains;
  const pausedRef = useRef(false); // gates auto-refresh during inline edits/menus/dialogs
  const lastTabRef = useRef("");

  function setPaused(b) {
    pausedRef.current = b;
  }

  // Load independent collections concurrently. Retain the last good
  // value for any endpoint that fails and expose a retry in the shell.
  async function refreshLists() {
    const failures = [];
    async function load(label, task) {
      try {
        await task();
      } catch {
        failures.push(label);
      }
    }
    await Promise.all([
      load("grains", async () => updateGrains(await loadInstances())),
      load("app library", async () => setApps((await getJson("/api/apps")).filter(a => !a.hidden))),
      load("launch permissions", async () => setShelf((await getJson("/api/shelf")).entries || [])),
      load("shelves", async () => setNamedShelves((await getJson("/api/shelves")).shelves || [])),
      load("volumes", async () => setVolumes((await getJson("/api/volumes")).volumes || [])),
    ]);
    setListError(failures.join(", "));
  }

  // Keep the open grain's status fresh so the boot log turns into its
  // iframe as soon as it is ready. Deletion handles navigation separately.
  function updateGrains(rows) {
    const live = rows.filter(i => !i.deleted);
    grainsRef.current = live;
    setGrains(live);
    setCurrentGrain(cur => (cur && live.find(g => g.id === cur.id)) || cur);
  }

  function navigate(r, mode = "push") {
    setNavOpen(false);
    setPaused(false);
    setSwitching(false);
    setDetailsId(null);
    editProfile(null);
    setShare(null);
    editName(null);
    setNotice(null);
    if (r.type === "tab" && r.tab) homeView.current = { filter: "All", scroll: 0, helpers: false };
    setRoute(r);
    setUrl(r, mode);
  }

  // Any live grain opens, routed or not — a grain with no HTTP route
  // gets its log as the view (GrainView), which is also how it reaches
  // the top bar's rename/restart/stop/delete.
  function openGrain(inst, mode = "push") {
    if (!inst) return;
    // A card may carry a personal label. Management must use the real name.
    setCurrentGrain(grainsRef.current.find(g => g.id === inst.id) || inst);
    navigate({ type: "grain", id: inst.id }, mode);
    // Viewing the grain acknowledges its notifications on THIS device
    // (zero-cost local close; cross-device retraction is the grain's
    // dismiss() call).
    closeLocalNotifications((n) => n.data && n.data.url === `/shell/grain/${inst.id}`);
  }

  function goTab(tab, mode = "push") {
    setCurrentGrain(null);
    navigate({ type: "tab", tab }, mode);
    if (tab === "access") closeLocalNotifications((n) => n.tag === "powerbox" || n.tag === "egress");
  }

  function goHome() {
    goTab(lastTabRef.current);
  }

  // Render whatever the path says (first load + back/forward).
  async function applyRoute(r, mode) {
    if (r.type === "grain") {
      let inst = grainsRef.current.find((x) => x.id === r.id);
      if (!inst) {
        try {
          const arr = await loadInstances();
          inst = arr.find((x) => x.id === r.id && !x.deleted);
        } catch {
          /* fall through */
        }
      }
      if (inst) openGrain(inst, mode);
      else goTab("", mode);
      return;
    }
    goTab(r.tab, mode);
  }

  function openShare(id, name) {
    setPaused(true);
    setShare({ id, name });
  }
  function closeShare() {
    setPaused(false);
    setShare(null);
  }

  // Unbound singular requires of a package: interface-typed, not
  // `many:`, no sibling `from:` wiring, not platform-synthesized. These
  // are the slots the launcher must fill with a grain — the same set
  // the server would reject the launch for if left empty.
  function unboundRequires(app) {
    const req = (app && app.requires) || {};
    return Object.entries(req)
      .filter(
        ([, r]) =>
          r &&
          r.interface &&
          !r.many &&
          !(r.from && r.from.length) &&
          !PLATFORM_SYNTH.includes(r.interface),
      )
      .map(([logical, r]) => ({ logical, interface: r.interface }));
  }

  async function doLaunch(packageId, bindings) {
    const f = shelf.find((e) => e.kind === "factory" && e.refId === packageId);
    const app = apps.find((a) => a.id === packageId);
    const ph = {
      id: packageId, key: `launching:${packageId}:${Date.now()}`,
      name: f?.label || app?.name || packageId,
    };
    setLaunching((l) => [...l, ph]);
    try {
      const r = await post(`/api/apps/${packageId}/launch`, {});
      if (!r.ok) {
        alert(r.data.error || "launch failed");
        return;
      }
      // Launch-time wiring is gone: the dialog's picks become
      // ordinary POST-LAUNCH powerbox offers, slot-targeted by name —
      // the same door any later rewire uses. The rows are durable;
      // the grain picks them up at registration.
      if (bindings) {
        for (const [slot, source] of Object.entries(bindings)) {
          const o = await post("/api/powerbox/offer", {
            target: r.data.instanceId,
            source,
            slot,
          });
          if (!o.ok) alert(`wiring ${slot}: ${o.data.error || "offer failed"}`);
        }
      }
      await refreshLists();
      const inst = grainsRef.current.find((i) => i.id === r.data.instanceId);
      if (inst) openGrain(inst);
      else goTab("");
    } catch (err) {
      alert("Couldn’t complete launch. " + err.message);
      await refreshLists();
    } finally {
      setLaunching((l) => l.filter((p) => p.key !== ph.key));
    }
  }

  async function launch(packageId) {
    const app = apps.find((a) => a.id === packageId);
    const slots = unboundRequires(app);
    // Nothing to ask (no unbound slots): launch straight away.
    // Otherwise open the dialog to pick a grain for each slot (the
    // pre-launch half of the powerbox). App configuration (keys,
    // connections) happens in the grain's own web UI after launch.
    if (slots.length === 0) {
      await doLaunch(packageId, null);
    } else {
      setLaunchDialog({ packageId, app, slots });
    }
  }

  async function rename(inst, name) {
    const r = await post(`/api/instances/${inst.id}/rename`, { name });
    if (!r.ok) {
      alert(r.data.error || "rename failed");
      return false;
    }
    if (currentGrain && currentGrain.id === inst.id) setCurrentGrain({ ...currentGrain, name });
    await refreshLists();
    return true;
  }

  function createCollection(volume) {
    editName({
      title: volume ? "New volume" : "New shelf",
      hint: volume ? "Store files here and choose which grains can use them."
        : "Group grains together. You can share the shelf later.",
      label: volume ? "Volume name" : "Shelf name", submit: "Create",
      save: name => post(volume ? "/api/volumes" : "/api/shelves", { name }),
    });
  }

  // Adding a grain to a shelf shares it with every holder — say so
  // before the row lands, not after.
  async function addToShelf(s, inst) {
    const others = (s.shares || []).length;
    const warn = others
      ? ` The ${others === 1 ? "person" : `${others} people`} this shelf is shared with will gain access to it.`
      : " Anyone this shelf is shared with will gain access to it.";
    if (!confirm(`Add "${inst.name}" to shelf "${s.name}"?${warn}`)) return;
    const r = await post(`/api/shelves/${s.id}/items`, { instanceId: inst.id });
    if (!r.ok) {
      alert(r.data.error || "add failed");
      return;
    }
    await refreshLists();
  }

  // Grain actions take the instance explicitly so both the topbar menu
  // (the framed grain) and the sidebar context menu (any row) share
  // one implementation.
  async function grainActionFor(inst, path, method = "POST") {
    if (!inst) return;
    const r = await send(method, `/api/instances/${inst.id}${path}`);
    if (!r.ok) alert(r.data.error || "Action failed");
    await refreshLists();
  }
  const grainAction = (path, method) => grainActionFor(currentGrain, path, method);

  async function deleteGrainFor(inst) {
    if (!inst) return;
    if (!(await confirmDeleteInstance(inst, grainsRef.current))) return;
    if (currentGrain && currentGrain.id === inst.id) goHome();
    await refreshLists();
  }
  const deleteGrain = () => deleteGrainFor(currentGrain);

  function promptRename(inst) {
    const grain = grainsRef.current.find(g => g.id === inst.id) || inst;
    editName({
      title: "Rename grain", label: "Grain name", initial: grain.name,
      hint: "Changes the name for everyone. Personal labels stay the same.",
      save: name => post(`/api/instances/${grain.id}/rename`, { name }),
    });
  }

  // Bootstrap: identity, admin user map, sidebar, then the initial route.
  useEffect(() => {
    (async () => {
      const m = await loadMe();
      if (!m) return;
      if (m.is_admin) {
        try {
          await loadUsers();
        } catch {
          /* ignore */
        }
      }
      setMe(m);
      await refreshLists();
      await applyRoute(parsePath(m), "replace");
      setLoaded(true);
    })().catch(() => setFailed(true));
  }, []);

  // Track the last dashboard tab so "home" returns where you left off.
  useEffect(() => {
    if (route.type === "tab") lastTabRef.current = route.tab;
  }, [route]);

  // Live updates: one SSE stream for the whole shell. `instances`
  // events carry the full per-user payload (no refetch — apply
  // straight into the sidebar/current-grain state, same cache path as
  // loadInstances); `apps` refetches the catalog; `membrane` bumps the
  // tick (throttled) so whichever tab is open reloads its own data.
  // EventSource reconnects itself, and each reconnect re-sends the
  // full instances payload, so a dropped stream self-heals. Paused
  // (open dialog/menu) skips applying, same as the fallback tick — the
  // fallback interval catches up after.
  useEffect(() => {
    if (!me) return;
    let bumpTimer = null;
    let lastBump = 0;
    const bump = () => {
      if (pausedRef.current) return;
      const wait = Math.max(0, lastBump + 2000 - Date.now());
      clearTimeout(bumpTimer);
      bumpTimer = setTimeout(() => {
        lastBump = Date.now();
        setTick((t) => t + 1);
      }, wait);
    };
    const close = liveEvents("/api/events", {
      instances: (e) => {
        if (pausedRef.current) return;
        try {
          updateGrains(applyInstances(JSON.parse(e.data)));
        } catch {
          /* malformed frame; the fallback poll covers */
        }
        bump();
      },
      apps: () => {
        if (!pausedRef.current) refreshLists();
      },
      shelf: () => {
        if (!pausedRef.current) refreshLists();
      },
      volume: () => {
        if (!pausedRef.current) refreshLists();
      },
      powerbox: () => { requests.reload(); submissions.reload(); },
      egress: () => { domains.reload(); bump(); },
      membrane: bump,
    });
    return () => {
      clearTimeout(bumpTimer);
      close();
    };
    // eslint-disable-next-line
  }, [me && me.id]);

  // Browser back/forward: re-render the path without pushing a new entry.
  useEffect(() => {
    if (!me) return;
    const onpop = () => applyRoute(parsePath(me), "none");
    window.addEventListener("popstate", onpop);
    return () => window.removeEventListener("popstate", onpop);
  }, [me?.id]);

  // Fallback auto-refresh (see REFRESH_MS): reload the sidebar and bump
  // the tick the tabs watch. Paused during inline edits, open menus and
  // dialogs so they aren't yanked away. The console/powerbox tabs
  // ignore tick (interactive forms).
  useInterval(() => {
    if (!me || pausedRef.current) return;
    requests.reload();
    submissions.reload();
    domains.reload();
    refreshLists();
    setTick((t) => t + 1);
  }, REFRESH_MS);

  const page = me && route.type === "tab" ? pageFor(route.tab, me) : null;
  useEffect(() => {
    document.title = (page?.label || currentGrain?.name || "Shell") + " · Darude";
  }, [page, currentGrain?.name]);
  useEffect(() => {
    function onKey(e) {
      if (e.key === "Escape" && !document.querySelector("dialog[open]")) setNavOpen(false);
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        if (!document.querySelector("dialog[open]")) {
          setNavOpen(false);
          setSwitching(true);
        }
      }
    }
    const desktop = matchMedia("(min-width: 781px)");
    const resetDrawer = () => setNavOpen(false);
    desktop.addEventListener("change", resetDrawer);
    window.addEventListener("keydown", onKey);
    return () => {
      desktop.removeEventListener("change", resetDrawer);
      window.removeEventListener("keydown", onKey);
    };
  }, []);
  if (failed) return html`<div class="loading" role="alert">
    Couldn’t open Darude. <button onClick=${() => location.reload()}>Try again</button>
  </div>`;
  if (!me || !loaded) return html`<div class="loading" role="status">Opening Darude…</div>`;

  const details = grains.find(i => i.id === detailsId);
  const profile = grains.find(i => i.id === profileId && i.embodied && (me.is_admin || i.owner_id === me.id));
  const ctx = {
    me, tick, page, goTab, openGrain: i => openGrain(i), openShare, launch, setPaused,
    refresh: refreshLists, grains, apps, shelf, namedShelves, launching,
    visible: visibleGrains(grains, shelf), requests, submissions, domains, pending, inboxError,
    inspect: setDetailsId, promptRename, addToShelf, grainActionFor, deleteGrainFor,
    editName, notify, openNotifications, homeView, editProfile, agentId, selectAgent,
    manageAgent: id => { selectAgent(id); goTab("agents"); },
    switchTo: () => setSwitching(true),
  };

  // The backdrop dismisses the mobile drawer without navigating.
  const closeNav = () => setNavOpen(false);

  return html`<${AppCtx.Provider} value=${ctx}>
    <div id="layout">
      <${Sidebar}
        me=${me}
        open=${navOpen}
        grains=${grains}
        launching=${launching}
        namedShelves=${namedShelves}
        currentId=${route.type === "grain" ? route.id : null}
        onOpen=${(i) => openGrain(i)}
        onRename=${rename}
        onHome=${() => goTab("")}
        onCreateShelf=${() => createCollection(false)}
        onManageShelf=${(s) => {
          setPaused(true);
          setShelfManage(s.id);
        }}
        volumes=${volumes}
        onCreateVolume=${() => createCollection(true)}
        onManageVolume=${(v) => {
          setPaused(true);
          setVolumeManage(v.id);
        }}
        onShareGrain=${(i) => openShare(i.id, i.name)}
        onAddToShelf=${addToShelf}
        onPromptRename=${promptRename}
        onGrainAction=${grainActionFor}
        onDeleteGrain=${deleteGrainFor}
        setPaused=${setPaused}
      />
      ${navOpen ? html`<div id="nav-backdrop" onClick=${closeNav} />` : null}
      <main inert=${navOpen}>
        <${Topbar}
          me=${me}
          onMe=${setMe}
          onNav=${() => setNavOpen((o) => !o)}
          grain=${route.type === "grain" ? currentGrain : null}
          shelves=${namedShelves}
          onHome=${goHome}
          onRename=${rename}
          onShare=${() => currentGrain && openShare(currentGrain.id, currentGrain.name)}
          onAddToShelf=${addToShelf}
          onRestart=${() => grainAction("/restart")}
          onStop=${() => grainAction("/stop")}
          onDelete=${deleteGrain}
          setPaused=${setPaused}
        />
        ${listError && html`<div class="load-error" role="alert">Couldn’t refresh ${listError}.
          <button onClick=${refreshLists}>Retry</button>
        </div>`}
        ${route.type === "grain" && currentGrain
          ? html`<section id="tab-grain"><${GrainView} inst=${currentGrain} me=${me} /></section>`
          : html`<${Page} />`}
      </main>
    </div>
    ${switching && html`<${Switcher} close=${() => setSwitching(false)} />`}
    ${notificationGrain !== null && html`<${Notifications} current=${notificationGrain} close=${() => openNotifications(null)} />`}
    ${details && html`<${GrainDetails} key=${details.id} grain=${details} close=${() => setDetailsId(null)} />`}
    ${profile && html`<${ProfileDialog} key=${profile.id} grain=${profile} close=${() => editProfile(null)} />`}
    ${editor && html`<${NameDialog} ...${editor} close=${() => editName(null)}
      save=${async name => {
        const r = await editor.save(name);
        if (r.ok) await refreshLists();
        return r;
      }} />`}
    ${notice && html`<${Feedback} key=${notice.id} notice=${notice}
      close=${() => setNotice(current => current === notice ? null : current)} />`}
    ${share && html`<${ShareDialog}
      key=${share.id}
      instanceId=${share.id}
      instanceName=${share.name}
      roles=${(grains.find((g) => g.id === share.id)?.permissions || []).filter((p) => p !== "owner")}
      onClose=${closeShare}
      onShared=${() => {
        refreshLists();
        setTick((t) => t + 1);
      }}
    />`}
    <${LaunchDialog}
      dialog=${launchDialog}
      grains=${grains}
      onClose=${() => setLaunchDialog(null)}
      onLaunch=${(bindings) => {
        const pkg = launchDialog.packageId;
        setLaunchDialog(null);
        doLaunch(pkg, bindings);
      }}
    />
    <${ShelfDialog}
      shelf=${namedShelves.find((s) => s.id === shelfManage) || null}
      grains=${grains}
      onClose=${() => {
        setPaused(false);
        setShelfManage(null);
      }}
      onChanged=${refreshLists}
    />
    <${VolumeDialog}
      volume=${volumes.find((v) => v.id === volumeManage) || null}
      grains=${grains}
      onClose=${() => {
        setPaused(false);
        setVolumeManage(null);
      }}
      onChanged=${refreshLists}
    />
  <//>`;
}

// Pre-launch dialog: for each unbound singular require, pick one of
// your grains that provides the interface (the launch-time face of the
// powerbox — a cap wired before boot). App configuration (keys,
// connections) is the grain's own web UI, after launch.
function LaunchDialog({ dialog, grains, onClose, onLaunch }) {
  const ref = useRef(null);
  const [picks, setPicks] = useState({});
  useEffect(() => {
    const d = ref.current;
    if (!d) return;
    if (dialog && !d.open) {
      setPicks({});
      d.showModal();
    } else if (!dialog && d.open) {
      d.close();
    }
  }, [dialog && dialog.packageId]);
  const candidatesFor = (iface) =>
    (grains || []).filter((g) => !g.deleted && (g.provides || []).includes(iface));
  const slots = (dialog && dialog.slots) || [];
  const ready = slots.every((s) => picks[s.logical]);
  return html`<dialog ref=${ref} onClose=${onClose}><div class="body">
    <h3>launch ${dialog ? (dialog.app ? dialog.app.name : dialog.packageId) : ""}</h3>
    ${slots.length
      ? html`<p class="status">This app needs a capability for each slot below. Pick one of your grains that provides it.</p>`
      : null}
    ${slots.map((s) => {
      const cands = candidatesFor(s.interface);
      return html`<div key=${s.logical}>
        <label>${s.logical} <span class="status">(${s.interface})</span></label>
        ${cands.length
          ? html`<select
              value=${picks[s.logical] || ""}
              onChange=${(e) => setPicks({ ...picks, [s.logical]: e.target.value })}>
              <option value="">choose a grain…</option>
              ${cands.map((g) => html`<option key=${g.id} value=${g.id}>${g.name}</option>`)}
            </select>`
          : html`<div class="status">no grain of yours provides ${s.interface} — launch one first</div>`}
      </div>`;
    })}
    <div class="row">
      <button onClick=${onClose}>Cancel</button>
      <button class="primary" disabled=${!ready} onClick=${() => onLaunch(picks)}>Launch</button>
    </div>
  </div></dialog>`;
}

// --- sidebar ----------------------------------------------------------

// Strip a redundant "<root> (" prefix so a grain reads "model" under the
// "Agent" header instead of "Agent (model)". The prefix is the
// app's root (primary) grain name, passed down the tree.
function shortGrainName(name, appName) {
  if (appName && name && name.startsWith(appName + " (") && name.endsWith(")")) {
    return name.slice(appName.length + 2, -1);
  }
  return name;
}

// Build the app forest from instance parent_id links: roots (no visible
// parent) are top-level apps; descendants nest under them. `shelfIdx`
// (entryId -> index in /api/shelf order) pins root order: shelved
// order first, name as the tiebreak for anything unpinned.
function buildForest(grains, shelfIdx) {
  const byId = new Map(grains.map((i) => [i.id, i]));
  const childrenOf = new Map();
  const roots = [];
  for (const i of grains) {
    if (i.parent_id && byId.has(i.parent_id)) {
      if (!childrenOf.has(i.parent_id)) childrenOf.set(i.parent_id, []);
      childrenOf.get(i.parent_id).push(i);
    } else {
      roots.push(i);
    }
  }
  const byName = (a, b) => (a.name || "").localeCompare(b.name || "");
  const idx = (i) => {
    const n = shelfIdx && shelfIdx.get("g:" + i.id);
    return n === undefined ? Infinity : n;
  };
  roots.sort((a, b) => idx(a) - idx(b) || byName(a, b));
  for (const kids of childrenOf.values()) kids.sort(byName);
  // Disambiguate roots that share a name (multiple launches of one app).
  const nameCounts = {};
  for (const r of roots) {
    const n = r.name || r.app_id;
    nameCounts[n] = (nameCounts[n] || 0) + 1;
  }
  return { childrenOf, roots, nameCounts };
}

function Sidebar({ me, open, grains, launching, namedShelves, currentId, onOpen, onRename, onHome, onCreateShelf, onManageShelf, volumes, onCreateVolume, onManageVolume, onShareGrain, onAddToShelf, onPromptRename, onGrainAction, onDeleteGrain, setPaused }) {
  const { visible, shelf, inspect } = useApp();
  const drawer = useRef(null);
  useEffect(() => {
    if (!open) return;
    const trigger = document.getElementById("nav-btn");
    drawer.current.querySelector(".sidebar-logo").focus();
    return () => trigger?.focus();
  }, [open]);
  const shelfIdx = new Map(shelf.map((e, n) => [e.entryId, n]));
  const { childrenOf, roots, nameCounts } = buildForest(visible, shelfIdx);
  const pending = launching || [];
  // Right-click context menu on any grain row: {inst, x, y} | null.
  // Paused while open so the refresh tick doesn't yank it away.
  const [ctxMenu, setCtxMenu] = useState(null);
  function openCtx(e, inst) {
    e.preventDefault();
    e.stopPropagation();
    setPaused(true);
    setCtxMenu({ inst, x: e.clientX, y: e.clientY });
  }
  function closeCtx() {
    setPaused(false);
    setCtxMenu(null);
  }
  return html`<aside ref=${drawer} id="sidebar" class=${open ? "open" : ""}>
    <button class="sidebar-logo" onClick=${onHome}>
      <svg width="30" height="30" viewBox="0 0 32 32" aria-hidden="true">
        <path fill="currentColor" d="M4 2H14a14 14 0 1 1 0 28H4l5-8h5a6 6 0 1 0 0-12H4Z"/>
        <path fill="currentColor" opacity=".55" d="M4 13h10l-10 15z" />
      </svg>Darude
    </button>
    <div class="sidebar-scroll">
      <${Nav} />
      <div class="sidebar-head">Shelves
        <button class="icon-btn" aria-label="New shelf" title="New shelf" onClick=${onCreateShelf}><${Icon} name="plus" /></button>
      </div>
      ${namedShelves.map(
        s => html`<${ShelfSection} key=${s.id} shelf=${s} grains=${grains}
          currentId=${currentId} onOpen=${onOpen} onCtx=${openCtx} onManage=${onManageShelf} />`)}
      ${!namedShelves.length && html`<button class="sidebar-empty" onClick=${onCreateShelf}>
        <${Icon} name="stack" size=${16} />Create a shelf</button>`}
      <${VolumesSection} volumes=${volumes} onManage=${onManageVolume} onCreate=${onCreateVolume} />
      ${(roots.length || pending.length) > 0 && html`<details class="tree" open=${!!currentId || pending.length > 0}>
      <summary>Grain tree <${Icon} name="down" size=${14} /></summary>
      <ul id="grain-list">
        ${roots.length === 0 && pending.length === 0
          ? html`<li class="empty">no running grains</li>`
          : [
              ...roots.map(
                (i) => html`<${AppNode}
                  key=${i.id}
                  node=${i}
                  depth=${0}
                  appName=${i.name}
                  childrenOf=${childrenOf}
                  nameCounts=${nameCounts}
                  me=${me}
                  currentId=${currentId}
                  onOpen=${onOpen}
                  onRename=${onRename}
                  onCtx=${openCtx}
                  setPaused=${setPaused}
                />`,
              ),
              ...pending.map(
                (p) => html`<li key=${p.key}>
                  <a class="infra" title=${p.name + " — starting…"}>
                    <span class="caret"></span>
                    <span class="dot starting"></span>
                    <span class="grain-name">${p.name}</span>
                    <span class="grain-hint">starting…</span>
                  </a>
                </li>`,
              ),
            ]}
      </ul>
      </details>`}
    </div>
    <${Nav} utility />
    <${GrainMenu}
      menu=${ctxMenu}
      inspect=${inspect}
      me=${me}
      shelves=${namedShelves}
      onClose=${closeCtx}
      onOpen=${onOpen}
      onShare=${onShareGrain}
      onAddToShelf=${onAddToShelf}
      onRename=${onPromptRename}
      onAction=${onGrainAction}
      onDelete=${onDeleteGrain}
    />
  </aside>`;
}

// A subdomain is one install identity. The native browser prompt must be
// triggered there, at top level, never on the shell that embeds the frame.
function installGrain(grain) {
  window.open(new URL("/_darude/install", grain.route_url).href, "_blank", "noopener");
}

function ShelfWidgets({ shelf }) {
  const url = `/api/shelves/${shelf.id}/widgets`;
  const [devices, setDevices] = useState([]);
  const [label, setLabel] = useState("Android phone");
  const [pair, setPair] = useState(null);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState("");
  const [expanded, setExpanded] = useState(false);
  const pairingLink = pair && location.origin + "/#widget=" + pair.code;

  useEffect(() => {
    if (!expanded) return;
    let active = true;
    async function reload() {
      try {
        const list = await getJson(url);
        if (!active) return;
        setDevices(list);
        if (pair) {
          const row = list.find(d => d.id === pair.id);
          if (!row?.pending) {
            setPair(null);
            setMessage(row ? "Connected. Add a Darude widget from your Android home screen." : "Pairing ended. Create a new link to try again.");
          }
        }
      } catch {
        if (active) setMessage("Couldn’t refresh Android devices.");
      }
    }
    reload();
    const timer = pair && setInterval(reload, 4000);
    return () => { active = false; clearInterval(timer); };
  }, [url, expanded, pair]);

  async function change(id) {
    setBusy(true);
    setMessage("");
    try {
      const r = id ? await del(url + "/" + id) : await post(url, { label });
      if (!r.ok) return setMessage(r.data.error || "Couldn’t update this widget.");
      if (id) {
        setDevices(rows => rows.filter(d => d.id !== id));
        if (pair?.id === id) setPair(null);
      } else setPair(r.data);
    } catch { setMessage("Couldn’t reach Darude. Try again."); }
    finally { setBusy(false); }
  }

  async function copy() {
    try { await navigator.clipboard.writeText(pairingLink); setMessage("Copied. Paste the link into Darude Shelves."); }
    catch { setMessage("Select the link below and copy it."); }
  }

  return html`<details class="widget-pair" onToggle=${e => setExpanded(e.currentTarget.open)}>
    <summary>Android home screen</summary>
    <p class="status">Connect the Darude Shelves app to sync this shelf’s name, labels, icons and links. Opening a grain still requires access in your browser.</p>
    ${location.protocol !== "https:" ? html`<p class="status">Use HTTPS to pair an Android device.</p>` : pair ? html`
      <p class="status">This link works once and expires in five minutes. Keep it private.</p>
      <div class="widget-actions">
        <a href=${"intent://pair?link=" + encodeURIComponent(pairingLink) + "#Intent;scheme=darudeshelves;package=io.darude.shelves;end"}>Open Darude Shelves</a>
        <button onClick=${copy}>Copy pairing link</button>
      </div>
      <input readonly aria-label="One-time pairing link" value=${pairingLink} onClick=${e => e.target.select()} />
    ` : html`<div class="widget-actions">
      <input aria-label="Device name" maxlength="50" value=${label} onInput=${e => setLabel(e.currentTarget.value)} />
      <button class="primary" disabled=${busy || !label.trim()} onClick=${() => change()}>Pair device</button>
    </div>`}
    ${message && html`<p role="status" class="status">${message}</p>`}
    ${devices.map(d => html`<div key=${d.id} class="widget-actions">
      <span>${d.label} ${d.pending && html`<small>Pending</small>`}</span>
      <button disabled=${busy} onClick=${() => change(d.id)}>${d.pending ? "Cancel link" : "Disconnect"}</button>
    </div>`)}
  </details>`;
}

// Right-click menu for a sidebar grain row — the topbar hamburger's
// actions, reachable without framing the grain first. Fixed-position
// at the pointer, clamped to the viewport; dismissed by outside
// click, Escape, or picking an action.
function GrainMenu({ menu, inspect, me, shelves, onClose, onOpen, onShare, onAddToShelf, onRename, onAction, onDelete }) {
  useEffect(() => {
    if (!menu) return;
    const ondoc = () => onClose();
    const onkey = (e) => {
      if (e.key === "Escape") onClose();
    };
    document.addEventListener("click", ondoc);
    document.addEventListener("contextmenu", ondoc);
    document.addEventListener("keydown", onkey);
    return () => {
      document.removeEventListener("click", ondoc);
      document.removeEventListener("contextmenu", ondoc);
      document.removeEventListener("keydown", onkey);
    };
  }, [menu]);
  if (!menu) return null;
  const { inst } = menu;
  const canManage = inst.owner_id === me.id || me.is_admin;
  const routed = !!inst.route_url;
  const addable = (shelves || []).filter(
    (s) =>
      (s.role === "owner" || s.role === "edit") &&
      !(s.items || []).some((it) => it.instanceId === inst.id),
  );
  // Clamp so the menu never overflows the viewport (~180px wide; height
  // grows with the shelf list, so leave generous slack at the bottom).
  const x = Math.min(menu.x, window.innerWidth - 190);
  const y = Math.min(menu.y, window.innerHeight - (140 + addable.length * 30));
  const run = (fn) => {
    onClose();
    fn();
  };
  return html`<div
    class="grain-menu ctx-menu"
    style=${`left:${x}px;top:${Math.max(y, 8)}px`}
    onClick=${(e) => e.stopPropagation()}
  >
    <button onClick=${() => run(() => onOpen(inst))}>Open</button>
    ${routed
      ? html`<button onClick=${() => run(() => window.open(inst.route_url, "_blank", "noopener"))}>
          open in new tab ↗
        </button>`
      : null}
    ${routed && html`<button onClick=${() => run(() => installGrain(inst))}>Install on device</button>`}
    ${!me.is_anonymous && routed
      ? html`<button onClick=${() => run(() => onShare(inst))}>Share</button>`
      : null}
    <button onClick=${() => run(() => inspect(inst.id))}>Grain details</button>
    ${addable.map(
      (s) => html`<button key=${s.id} onClick=${() => run(() => onAddToShelf(s, inst))}>
        add to “${s.name}”
      </button>`,
    )}
    ${canManage
      ? html`
          <button onClick=${() => run(() => onRename(inst))}>Rename</button>
          <button onClick=${() => run(() => onAction(inst, "/restart"))}>Restart</button>
          <button onClick=${() => run(() => onAction(inst, "/stop"))}>Stop</button>
          <button class="danger" onClick=${() => run(() => onDelete(inst))}>Delete</button>
        `
      : null}
  </div>`;
}

// One named shelf in the sidebar: a collapsible section of labeled
// items. Items open like any grain — a shelf-shared grain is in the
// holder's instances list (the shelf leg of the access walk), so the
// row from `grains` supplies live status; the item supplies the label
// (edge names: the shelf's label, not "the" grain name).
function ShelfSection({ shelf, grains, currentId, onOpen, onCtx, onManage }) {
  const [open, setOpen] = useState(true);
  const items = shelf.items || [];
  return html`<div class="shelf-section">
    <div class="shelf-head">
      <button class="shelf-label" aria-expanded=${open} onClick=${() => setOpen(!open)}>
        <${Icon} name="stack" size=${16} />
        <span class="shelf-name" title=${shelf.name}>${shelf.name}</span>
        ${shelf.role !== "owner" && shelf.ownerHandle && html`<small>@${shelf.ownerHandle}</small>`}
        <${Icon} name="down" size=${14} />
      </button>
      <button class="icon-btn" aria-label=${"Manage " + shelf.name} title="Manage shelf" onClick=${() => onManage(shelf)}>
        <${Icon} name="more" />
      </button>
    </div>
    ${open
      ? html`<ul class="shelf-items">
          ${items.length === 0
            ? html`<li class="empty">Add grains from My grains.</li>`
            : items.map((it) => {
                const inst = grains.find((g) => g.id === it.instanceId);
                const status = (inst && inst.status) || it.status || "stopped";
                const rowInst = inst || {
                  id: it.instanceId,
                  name: it.label,
                  route_url: it.routeUrl,
                  route_path: it.routePath,
                  status,
                };
                return html`<li key=${it.id}>
                  <a
                    class=${it.instanceId === currentId ? "active" : ""}
                    href=${"/shell/grain/" + it.instanceId}
                    title=${it.label}
                    onClick=${(e) => {
                      e.preventDefault();
                      onOpen(rowInst);
                    }}
                    onContextMenu=${(e) => onCtx && onCtx(e, rowInst)}
                  >
                    <span class="caret"></span>
                    <span class=${"dot " + status}></span>
                    <${AppIcon} instanceId=${it.instanceId} size=${14} />
                    <span class="grain-name">${it.label}</span>
                  </a>
                </li>`;
              })}
        </ul>`
      : null}
  </div>`;
}

// Manage dialog for one named shelf: rename (owner), relabel/remove
// items (edit), share by handle (view/edit), revoke shares (owner),
// delete (owner). The share form is loud about what edit means —
// adding a grain to a shared shelf grants it to every holder.
function ShelfDialog({ shelf, grains, onClose, onChanged }) {
  const ref = useRef(null);
  const [shareHandle, setShareHandle] = useState("");
  const [shareEdit, setShareEdit] = useState(false);
  const [shareGrain, setShareGrain] = useState("");
  const [grainEdit, setGrainEdit] = useState(false);
  const [msg, setMsg] = useState("");
  useEffect(() => {
    const d = ref.current;
    if (!d) return;
    if (shelf && !d.open) {
      setShareHandle("");
      setShareEdit(false);
      setShareGrain("");
      setGrainEdit(false);
      setMsg("");
      d.showModal();
    } else if (!shelf && d.open) {
      d.close();
    }
  }, [shelf && shelf.id]);
  const isOwner = shelf && shelf.role === "owner";
  const canEdit = shelf && (shelf.role === "owner" || shelf.role === "edit");

  async function run(p, failMsg) {
    const r = await p;
    if (!r.ok) {
      alert((r.data && r.data.error) || failMsg);
      return false;
    }
    onChanged && onChanged();
    return true;
  }

  async function renameShelf() {
    const name = prompt("Shelf name:", shelf.name);
    if (!name || !name.trim() || name.trim() === shelf.name) return;
    await run(send("PATCH", `/api/shelves/${shelf.id}`, { name: name.trim() }), "rename failed");
  }
  async function deleteShelf() {
    const n = (shelf.shares || []).length;
    if (
      !confirm(
        `Delete shelf "${shelf.name}"?` +
          (n ? ` The ${n === 1 ? "person" : `${n} people`} it is shared with lose access to its grains.` : ""),
      )
    )
      return;
    if (await run(del(`/api/shelves/${shelf.id}`), "delete failed")) onClose();
  }
  async function relabel(it) {
    const label = prompt("Label on this shelf:", it.label);
    if (!label || !label.trim() || label.trim() === it.label) return;
    await run(
      send("PATCH", `/api/shelves/${shelf.id}/items/${it.id}`, { label: label.trim() }),
      "relabel failed",
    );
  }
  async function removeItem(it) {
    if (!confirm(`Remove "${it.label}" from this shelf? Everyone holding the shelf loses access to it.`))
      return;
    await run(del(`/api/shelves/${shelf.id}/items/${it.id}`), "remove failed");
  }
  async function share() {
    if (!shareHandle.trim()) return;
    const rights = shareEdit ? ["view", "edit"] : ["view"];
    if (
      shareEdit &&
      !confirm(
        `Give @${shareHandle.trim()} edit on "${shelf.name}"? Editors can add grains, which shares those grains with everyone on the shelf.`,
      )
    )
      return;
    if (
      await run(
        post(`/api/shelves/${shelf.id}/share`, { handle: shareHandle.trim(), rights }),
        "share failed",
      )
    ) {
      setMsg(`shared with @${shareHandle.trim()}`);
      setShareHandle("");
      setShareEdit(false);
    }
  }
  async function shareWithGrain() {
    if (!shareGrain) return;
    const g = (grains || []).find((x) => x.id === shareGrain);
    const rights = grainEdit ? ["view", "edit"] : ["view"];
    if (
      !confirm(
        `Share "${shelf.name}" with the grain "${(g && g.name) || shareGrain}"? ` +
          `Its agent can then open every grain on this shelf` +
          (grainEdit ? `, and add grains — which shares them with everyone on the shelf` : ``) +
          `.`,
      )
    )
      return;
    if (
      await run(
        post(`/api/shelves/${shelf.id}/share`, { instanceId: shareGrain, rights }),
        "share failed",
      )
    ) {
      setMsg(`shared with ${(g && g.name) || shareGrain}`);
      setShareGrain("");
      setGrainEdit(false);
    }
  }
  async function revoke(s) {
    const who = s.handle ? `@${s.handle}` : `grain "${s.instanceName || s.userId}"`;
    if (!confirm(`Revoke ${who}'s access to this shelf?`)) return;
    await run(del(`/api/shelves/${shelf.id}/shares/${s.capId}`), "revoke failed");
  }

  return html`<dialog ref=${ref} onClose=${onClose}><div class="body">
    ${shelf
      ? html`
          <h3>
            ${shelf.name}
            ${isOwner ? html` <button class="shelf-inline" onClick=${renameShelf}>Rename</button>` : null}
          </h3>
          <p class="status">
            ${shelf.role === "owner"
              ? "Your shelf. Grains on it are shared with everyone you share the shelf with."
              : `Shared by @${shelf.ownerHandle || "?"} — you can ${
                  canEdit ? "open, add and remove grains" : "open its grains"
                }.`}
          </p>
          <${ShelfWidgets} key=${shelf.id} shelf=${shelf} />
          <h4>grains</h4>
          ${(shelf.items || []).length === 0
            ? html`<p class="status">Empty. Open a grain and use its ☰ menu → “add to shelf”.</p>`
            : html`<ul class="shelf-dlg-items">
                ${shelf.items.map(
                  (it) => html`<li key=${it.id}>
                    <span class="shelf-dlg-label" title=${it.instanceName || it.instanceId}>${it.label}</span>
                    <span class="status">${(it.rights || []).join(", ") || "no rights"}</span>
                    ${canEdit
                      ? html`
                          <button class="shelf-inline" onClick=${() => relabel(it)}>relabel</button>
                          <button class="shelf-inline danger" onClick=${() => removeItem(it)}>remove</button>
                        `
                      : null}
                  </li>`,
                )}
              </ul>`}
          ${isOwner
            ? html`
                <h4>sharing</h4>
                ${(shelf.shares || []).length
                  ? html`<ul class="shelf-dlg-items">
                      ${shelf.shares.map(
                        (s) => html`<li key=${s.capId}>
                          <span class="shelf-dlg-label">
                            ${s.handle ? `@${s.handle}` : `⚙ ${s.instanceName || s.userId}`}
                          </span>
                          <span class="status">${(s.rights || []).join(", ")}</span>
                          <button class="shelf-inline danger" onClick=${() => revoke(s)}>revoke</button>
                        </li>`,
                      )}
                    </ul>`
                  : html`<p class="status">Not shared with anyone yet.</p>`}
                <div class="row">
                  <input
                    placeholder="handle"
                    value=${shareHandle}
                    onInput=${(e) => setShareHandle(e.target.value)}
                  />
                  <label class="shelf-editcb">
                    <input
                      type="checkbox"
                      checked=${shareEdit}
                      onChange=${(e) => setShareEdit(e.target.checked)}
                    />
                    can edit
                  </label>
                  <button class="primary" onClick=${share}>Share</button>
                </div>
                <div class="row">
                  <select value=${shareGrain} onChange=${(e) => setShareGrain(e.target.value)}>
                    <option value="">share with a grain (its agent)…</option>
                    ${(grains || [])
                      .filter((g) => !g.deleted)
                      .map((g) => html`<option key=${g.id} value=${g.id}>${g.name}</option>`)}
                  </select>
                  <label class="shelf-editcb">
                    <input
                      type="checkbox"
                      checked=${grainEdit}
                      onChange=${(e) => setGrainEdit(e.target.checked)}
                    />
                    can edit
                  </label>
                  <button class="primary" disabled=${!shareGrain} onClick=${shareWithGrain}>Share</button>
                </div>
                ${msg ? html`<p class="status">${msg}</p>` : null}
              `
            : null}
          <div class="row">
            ${isOwner ? html`<button class="danger" onClick=${deleteShelf}>delete shelf</button>` : null}
            <button onClick=${onClose}>close</button>
          </div>
        `
      : null}
  </div></dialog>`;
}

function fmtBytes(n) {
  if (n == null) return "";
  if (n < 1024) return `${n} B`;
  const units = ["KiB", "MiB", "GiB", "TiB"];
  let v = n / 1024;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  return `${v >= 10 ? Math.round(v) : v.toFixed(1)} ${units[i]}`;
}

// Sidebar section for volumes (docs/fs-caps.md): named, shareable
// file trees. A row opens the manage dialog — the file browser,
// sharing and quota all live there; there's no grain to frame.
function VolumesSection({ volumes, onManage, onCreate }) {
  return html`<div class="shelf-section">
    <div class="sidebar-head">Volumes
      <button class="icon-btn" title="New volume" aria-label="New volume" onClick=${onCreate}><${Icon} name="plus" /></button>
    </div>
    ${!volumes.length && html`<button class="sidebar-empty" onClick=${onCreate}>
      <${Icon} name="folder" size=${16} />Create a volume</button>`}
    ${volumes.map(v => html`<button key=${v.id} class="shelf-label" title=${v.name} onClick=${() => onManage(v)}>
      <${Icon} name="folder" size=${16} />
      <span class="shelf-name">${v.name}</span>
      ${v.role !== "owner" && v.ownerHandle && html`<small>@${v.ownerHandle}</small>`}
      ${v.role === "read" && html`<small>Read only</small>`}
    </button>`)}
  </div>`;
}

// Manage dialog for one volume: the file browser (list / navigate /
// upload / download / mkdir / delete, rights-gated server-side),
// quota, sharing (to a user, or to a grain — optionally binding a
// manifest mount slot), and delete. Mount-slot changes apply on the
// grain's next restart (docs/fs-caps.md, revocation semantics).
function VolumeDialog({ volume, grains, onClose, onChanged }) {
  const ref = useRef(null);
  const fileRef = useRef(null);
  const [path, setPath] = useState("");
  const [entries, setEntries] = useState([]);
  const [fsErr, setFsErr] = useState("");
  const [shareHandle, setShareHandle] = useState("");
  const [shareWrite, setShareWrite] = useState(false);
  const [shareGrain, setShareGrain] = useState("");
  const [grainWrite, setGrainWrite] = useState(false);
  const [grainSlot, setGrainSlot] = useState("");
  const [msg, setMsg] = useState("");

  useEffect(() => {
    const d = ref.current;
    if (!d) return;
    if (volume && !d.open) {
      setPath("");
      setEntries([]);
      setFsErr("");
      setShareHandle("");
      setShareWrite(false);
      setShareGrain("");
      setGrainWrite(false);
      setGrainSlot("");
      setMsg("");
      d.showModal();
    } else if (!volume && d.open) {
      d.close();
    }
  }, [volume && volume.id]);

  const isOwner = volume && volume.role === "owner";
  const canWrite = volume && (volume.role === "owner" || volume.role === "write");

  async function loadDir(p) {
    if (!volume) return;
    try {
      const r = await getJson(`/api/volumes/${volume.id}/fs?path=${encodeURIComponent(p)}`);
      const es = r.entries || [];
      // Directories first, then files, both name-sorted (the server
      // sorts by name only).
      es.sort((a, b) => (a.kind === "dir") === (b.kind === "dir") ? a.name.localeCompare(b.name) : a.kind === "dir" ? -1 : 1);
      setEntries(es);
      setFsErr("");
    } catch (e) {
      setEntries([]);
      setFsErr(String((e && e.message) || e));
    }
  }
  useEffect(() => {
    if (volume) loadDir(path);
    // eslint-disable-next-line
  }, [volume && volume.id, path]);

  async function run(p, failMsg) {
    const r = await p;
    if (!r.ok) {
      alert((r.data && r.data.error) || failMsg);
      return false;
    }
    onChanged && onChanged();
    return true;
  }

  const join = (a, b) => (a ? `${a}/${b}` : b);

  async function renameVolume() {
    const name = prompt("Volume name:", volume.name);
    if (!name || !name.trim() || name.trim() === volume.name) return;
    await run(send("PATCH", `/api/volumes/${volume.id}`, { name: name.trim() }), "rename failed");
  }
  async function setQuota() {
    const cur = volume.quotaBytes ? (volume.quotaBytes / 1024 ** 3).toString() : "";
    const g = prompt("Quota in GiB (empty or 0 = none):", cur);
    if (g === null) return;
    const n = parseFloat(g);
    const bytes = !g.trim() || !(n > 0) ? 0 : Math.round(n * 1024 ** 3);
    await run(send("PATCH", `/api/volumes/${volume.id}`, { quotaBytes: bytes }), "quota failed");
  }
  async function deleteVolume() {
    if (
      !confirm(
        `Delete volume "${volume.name}"? Its files are removed permanently and every share is revoked.`,
      )
    )
      return;
    if (await run(del(`/api/volumes/${volume.id}`), "delete failed")) onClose();
  }
  async function mkdir() {
    const name = prompt("New folder name:");
    if (!name || !name.trim()) return;
    const r = await post(`/api/volumes/${volume.id}/fs/mkdir`, { path: join(path, name.trim()) });
    if (!r.ok) alert((r.data && r.data.error) || "mkdir failed");
    loadDir(path);
  }
  async function removeEntry(e) {
    const target = join(path, e.name);
    const q = e.kind === "dir" ? `Delete folder "${e.name}" and everything in it?` : `Delete "${e.name}"?`;
    if (!confirm(q)) return;
    const r = await fetch(
      `/api/volumes/${volume.id}/fs?path=${encodeURIComponent(target)}&recursive=true`,
      { method: "DELETE" },
    );
    if (!r.ok) alert("delete failed");
    loadDir(path);
  }
  async function upload(ev) {
    const files = Array.from(ev.target.files || []);
    ev.target.value = "";
    for (const f of files) {
      const target = join(path, f.name);
      const r = await fetch(`/api/volumes/${volume.id}/fs/file?path=${encodeURIComponent(target)}`, {
        method: "PUT",
        body: f,
      });
      if (!r.ok) {
        let e = "upload failed";
        try {
          e = (await r.json()).error || e;
        } catch { /* keep default */ }
        alert(`${f.name}: ${e}`);
      }
    }
    loadDir(path);
  }
  async function share() {
    if (!shareHandle.trim()) return;
    const rights = shareWrite ? ["read", "write"] : ["read"];
    if (
      await run(
        post(`/api/volumes/${volume.id}/share`, { handle: shareHandle.trim(), rights }),
        "share failed",
      )
    ) {
      setMsg(`shared with @${shareHandle.trim()}`);
      setShareHandle("");
      setShareWrite(false);
    }
  }
  async function shareWithGrain() {
    if (!shareGrain) return;
    const g = (grains || []).find((x) => x.id === shareGrain);
    const rights = grainWrite ? ["read", "write"] : ["read"];
    const slot = grainSlot.trim();
    if (
      !confirm(
        `Share "${volume.name}" with the grain "${(g && g.name) || shareGrain}"? ` +
          `The grain can then ${grainWrite ? "read and write" : "read"} the volume's files. It may share them with everyone who has access to the grain` +
          (slot
            ? `, and the volume mounts into its "${slot}" slot on the grain's next restart`
            : ``) +
          `.`,
      )
    )
      return;
    if (
      await run(
        post(`/api/volumes/${volume.id}/share`, {
          instanceId: shareGrain,
          rights,
          slot: slot || undefined,
        }),
        "share failed",
      )
    ) {
      setMsg(`shared with ${(g && g.name) || shareGrain}${slot ? ` (slot ${slot} — restart it to mount)` : ""}`);
      setShareGrain("");
      setGrainWrite(false);
      setGrainSlot("");
    }
  }
  async function revoke(s) {
    const who = s.handle ? `@${s.handle}` : `grain "${s.instanceName || s.subjectId}"`;
    if (
      !confirm(
        `Revoke ${who}'s access to this volume?` +
          (s.slot ? ` Its "${s.slot}" mount persists until the grain's next restart.` : ""),
      )
    )
      return;
    await run(del(`/api/volumes/${volume.id}/shares/${s.capId}`), "revoke failed");
  }

  const crumbs = path ? path.split("/") : [];

  return html`<dialog ref=${ref} onClose=${onClose} class="vol-dialog"><div class="body">
    ${volume
      ? html`
          <h3>
            ▤ ${volume.name}
            ${isOwner ? html` <button class="shelf-inline" onClick=${renameVolume}>Rename</button>` : null}
          </h3>
          <p class="status">
            ${volume.role === "owner"
              ? "Your volume."
              : `Shared by @${volume.ownerHandle || "?"} — ${canWrite ? "read-write" : "read-only"}.`}
            ${volume.quotaBytes
              ? ` Quota ${fmtBytes(volume.quotaBytes)}.`
              : isOwner
                ? " No quota."
                : ""}
            ${isOwner ? html` <button class="shelf-inline" onClick=${setQuota}>set quota</button>` : null}
          </p>
          <h4>files</h4>
          <div class="vol-crumbs">
            <a onClick=${() => setPath("")}>${volume.name}</a>
            ${crumbs.map(
              (c, i) =>
                html`<span key=${i}><span> / </span><a onClick=${() => setPath(crumbs.slice(0, i + 1).join("/"))}>${c}</a></span>`,
            )}
            <span class="vol-crumb-actions">
              ${canWrite
                ? html`
                    <button class="shelf-inline" onClick=${() => fileRef.current && fileRef.current.click()}>upload</button>
                    <button class="shelf-inline" onClick=${mkdir}>new folder</button>
                  `
                : null}
            </span>
          </div>
          <input type="file" multiple hidden ref=${fileRef} onChange=${upload} />
          ${fsErr
            ? html`<p class="status">${fsErr}</p>`
            : html`<ul class="shelf-dlg-items vol-files">
                ${entries.length === 0
                  ? html`<li class="empty">empty</li>`
                  : entries.map(
                      (e) => html`<li key=${e.name}>
                        ${e.kind === "dir"
                          ? html`<a class="shelf-dlg-label vol-name" onClick=${() => setPath(join(path, e.name))}>▸ ${e.name}/</a>`
                          : html`<a
                              class="shelf-dlg-label vol-name"
                              href=${`/api/volumes/${volume.id}/fs/file?path=${encodeURIComponent(join(path, e.name))}`}
                              download=${e.name}
                              title="download"
                            >${e.name}</a>`}
                        <span class="status vol-size">${e.kind === "dir" ? "" : fmtBytes(e.sizeBytes)}</span>
                        ${canWrite
                          ? html`<button class="shelf-inline danger" onClick=${() => removeEntry(e)}>Delete</button>`
                          : null}
                      </li>`,
                    )}
              </ul>`}
          ${isOwner
            ? html`
                <h4>sharing</h4>
                ${(volume.shares || []).length
                  ? html`<ul class="shelf-dlg-items">
                      ${volume.shares.map(
                        (s) => html`<li key=${s.capId}>
                          <span class="shelf-dlg-label">
                            ${s.handle ? `@${s.handle}` : `⚙ ${s.instanceName || s.subjectId}`}
                          </span>
                          <span class="status">
                            ${(s.rights || []).join(", ")}${s.slot ? ` → ${s.slot}` : ""}
                          </span>
                          <button class="shelf-inline danger" onClick=${() => revoke(s)}>revoke</button>
                        </li>`,
                      )}
                    </ul>`
                  : html`<p class="status">Not shared with anyone yet.</p>`}
                <div class="row">
                  <input
                    placeholder="handle"
                    value=${shareHandle}
                    onInput=${(e) => setShareHandle(e.target.value)}
                  />
                  <label class="shelf-editcb">
                    <input
                      type="checkbox"
                      checked=${shareWrite}
                      onChange=${(e) => setShareWrite(e.target.checked)}
                    />
                    can write
                  </label>
                  <button class="primary" onClick=${share}>Share</button>
                </div>
                <div class="row">
                  <select value=${shareGrain} onChange=${(e) => setShareGrain(e.target.value)}>
                    <option value="">share with a grain…</option>
                    ${(grains || [])
                      .filter((g) => !g.deleted)
                      .map((g) => html`<option key=${g.id} value=${g.id}>${g.name}</option>`)}
                  </select>
                  <label class="shelf-editcb">
                    <input
                      type="checkbox"
                      checked=${grainWrite}
                      onChange=${(e) => setGrainWrite(e.target.checked)}
                    />
                    can write
                  </label>
                  <input
                    class="vol-slot"
                    placeholder="mount slot (optional)"
                    title="a manifest requires slot with mount:; the volume bind-mounts there on the grain's next restart"
                    value=${grainSlot}
                    onInput=${(e) => setGrainSlot(e.target.value)}
                  />
                  <button class="primary" disabled=${!shareGrain} onClick=${shareWithGrain}>Share</button>
                </div>
                ${msg ? html`<p class="status">${msg}</p>` : null}
              `
            : null}
          <div class="row">
            ${isOwner ? html`<button class="danger" onClick=${deleteVolume}>delete volume</button>` : null}
            <button onClick=${onClose}>close</button>
          </div>
        `
      : null}
  </div></dialog>`;
}

// One node in the app forest. A node with children renders as an
// expandable app header (clicking it opens the node's framable grain);
// a leaf renders as a grain row.
function AppNode(props) {
  const { node, depth, appName, childrenOf, nameCounts, me, currentId, onOpen, onRename, onCtx, setPaused } = props;
  const kids = childrenOf.get(node.id) || [];
  if (kids.length === 0) {
    return html`<${GrainRow}
      inst=${node}
      depth=${depth}
      appName=${appName}
      me=${me}
      active=${node.id === currentId}
      onOpen=${onOpen}
      onRename=${onRename}
      onCtx=${onCtx}
      setPaused=${setPaused}
    />`;
  }

  const containsActive = (n) =>
    n.id === currentId || (childrenOf.get(n.id) || []).some(containsActive);
  const [open, setOpen] = useState(() => containsActive(node));
  const canManage = node.owner_id === me.id || me.is_admin;
  const pad = `padding-left:${16 + depth * 14}px`;

  // An app is labelled by its root (primary) grain's name — the same
  // editable name as any grain, renameable inline here too.
  const [editing, setEditing] = useState(false);
  const [value, setValue] = useState(node.name);
  function begin() {
    if (!canManage) return;
    setValue(node.originalName || node.name);
    setEditing(true);
    setPaused(true);
  }
  async function finish(commit) {
    if (!editing) return;
    setEditing(false);
    setPaused(false);
    const name = value.trim();
    if (commit && name && name !== (node.originalName || node.name)) await onRename(node, name);
  }

  let label = depth > 0 ? shortGrainName(node.name, appName) : node.name;
  if ((nameCounts[node.name] || 0) > 1) label += " · " + node.id.slice(0, 4);
  const childAppName = node.name;

  if (editing) {
    return html`<li>
      <input
        class="sidebar-rename"
        style=${pad}
        maxLength="100"
        value=${value}
        autofocus
        onInput=${(e) => setValue(e.target.value)}
        onClick=${(e) => e.stopPropagation()}
        onBlur=${() => finish(true)}
        onKeyDown=${(e) => {
          e.stopPropagation();
          if (e.key === "Enter") {
            e.preventDefault();
            finish(true);
          } else if (e.key === "Escape") {
            e.preventDefault();
            finish(false);
          }
        }}
      />
    </li>`;
  }

  return html`<li>
    <div
      class=${"app-head" + (node.id === currentId ? " active" : "")}
      style=${pad}
      title=${canManage ? "double-click to rename" : label}
      onClick=${() => onOpen(node)}
      onDblClick=${(e) => { e.preventDefault(); begin(); }}
      onContextMenu=${(e) => onCtx && onCtx(e, node)}
    >
      <span class="caret" onClick=${(e) => { e.stopPropagation(); setOpen(!open); }}>${open ? "▾" : "▸"}</span>
      <span class=${"dot " + node.status}></span>
      <${AppIcon} instanceId=${node.id} size=${14} />
      <span class="app-name">${label}</span>
    </div>
    ${open
      ? html`<ul class="app-grains">
          ${kids.map(
            (k) => html`<${AppNode}
              key=${k.id}
              node=${k}
              depth=${depth + 1}
              appName=${childAppName}
              childrenOf=${childrenOf}
              nameCounts=${nameCounts}
              me=${me}
              currentId=${currentId}
              onOpen=${onOpen}
              onRename=${onRename}
              onCtx=${onCtx}
              setPaused=${setPaused}
            />`,
          )}
        </ul>`
      : null}
  </li>`;
}

function GrainRow({ inst, depth, appName, me, active, onOpen, onRename, onCtx, setPaused }) {
  const canManage = inst.owner_id === me.id || me.is_admin;
  const framable = !!inst.route_url;
  const [editing, setEditing] = useState(false);
  const [value, setValue] = useState(inst.name);
  const pad = `padding-left:${16 + (depth || 0) * 14}px`;

  function begin() {
    if (!canManage) return;
    setValue(inst.originalName || inst.name);
    setEditing(true);
    setPaused(true);
  }
  async function finish(commit) {
    if (!editing) return;
    setEditing(false);
    setPaused(false);
    const name = value.trim();
    if (commit && name && name !== (inst.originalName || inst.name)) await onRename(inst, name);
  }

  if (editing) {
    return html`<li>
      <input
        class="sidebar-rename"
        style=${pad}
        maxLength="100"
        value=${value}
        autofocus
        onInput=${(e) => setValue(e.target.value)}
        onClick=${(e) => e.stopPropagation()}
        onBlur=${() => finish(true)}
        onKeyDown=${(e) => {
          e.stopPropagation();
          if (e.key === "Enter") {
            e.preventDefault();
            finish(true);
          } else if (e.key === "Escape") {
            e.preventDefault();
            finish(false);
          }
        }}
      />
    </li>`;
  }

  const label = depth > 0 ? shortGrainName(inst.name, appName) : inst.name;
  return html`<li>
    <a
      href=${"/shell/grain/" + encodeURIComponent(inst.id)}
      class=${(active ? "active" : "") + (framable ? "" : " infra")}
      style=${pad}
      title=${canManage
        ? framable ? "double-click to rename" : inst.name + " — no web UI, opens its log (double-click to rename)"
        : inst.name}
      onClick=${(e) => {
        e.preventDefault();
        onOpen(inst);
      }}
      onDblClick=${(e) => {
        e.preventDefault();
        begin();
      }}
      onContextMenu=${(e) => onCtx && onCtx(e, inst)}
    >
      <span class="caret"></span>
      <span class=${"dot " + inst.status}></span>
      <${AppIcon} instanceId=${inst.id} size=${14} />
      <span class="grain-name">${label}</span>
    </a>
  </li>`;
}

// --- top bar ----------------------------------------------------------

function Topbar({ me, onMe, onNav, grain, shelves, onHome, onRename, onShare, onAddToShelf, onRestart, onStop, onDelete, setPaused }) {
  const { pending, inboxError, goTab, inspect, switchTo, openNotifications } = useApp();
  const canManage = grain && (grain.owner_id === me.id || me.is_admin);
  // A grain with no HTTP route (a package's router/providers/tools) now
  // opens too, showing its log. It has no tab to pop out to and nothing
  // to hand a share link to — the same reason the grain details dialog gates
  // its share button on route_path. The rest of the menu applies.
  const routed = !!(grain && grain.route_url);
  const [renaming, setRenaming] = useState(false);
  const [value, setValue] = useState("");
  const [menuOpen, setMenuOpen] = useState(false);
  const menuWrap = useRef(null);
  const [acctOpen, setAcctOpen] = useState(false);
  const acctWrap = useRef(null);
  const fileRef = useRef(null);

  // Dismiss the account menu on any outside click.
  useEffect(() => {
    if (!acctOpen) return;
    const ondoc = (e) => {
      if (acctWrap.current && !acctWrap.current.contains(e.target)) setAcctOpen(false);
    };
    document.addEventListener("click", ondoc);
    return () => document.removeEventListener("click", ondoc);
  }, [acctOpen]);

  async function onPickAvatar(e) {
    const file = e.target.files && e.target.files[0];
    e.target.value = ""; // allow re-picking the same file later
    if (!file) return;
    const res = await uploadAvatar(file);
    if (!res.ok) {
      alert(res.error || "avatar upload failed");
      return;
    }
    onMe && onMe(res.data); // refresh the cached `me` so the new image shows
  }
  async function onRemoveAvatar() {
    setAcctOpen(false);
    const res = await removeAvatar();
    if (res.ok) onMe && onMe({ ...me, avatar_updated_at: null });
  }

  // Dismiss the actions menu on any outside click.
  useEffect(() => {
    if (!menuOpen) return;
    const ondoc = (e) => {
      if (!menuWrap.current?.contains(e.target)) {
        setMenuOpen(false);
        setPaused(false);
      }
    };
    document.addEventListener("click", ondoc);
    return () => document.removeEventListener("click", ondoc);
  }, [menuOpen]);

  useEffect(() => {
    if (!acctOpen && !menuOpen) return;
    function dismiss(e) {
      if (e.key !== "Escape") return;
      setAcctOpen(false);
      if (menuOpen) runMenu(() => {});
    }
    document.addEventListener("keydown", dismiss);
    return () => document.removeEventListener("keydown", dismiss);
  }, [acctOpen, menuOpen]);

  // Leaving the grain view drops any half-open edit/menu.
  useEffect(() => {
    if (renaming || menuOpen) setPaused(false);
    setRenaming(false);
    setMenuOpen(false);
  }, [grain && grain.id]);

  function beginRename() {
    if (!canManage) return;
    setValue(grain.name);
    setRenaming(true);
    setPaused(true);
  }
  async function commitRename() {
    if (!renaming) return;
    setRenaming(false);
    setPaused(false);
    const name = value.trim();
    if (name && name !== grain.name) await onRename(grain, name);
  }
  function cancelRename() {
    setRenaming(false);
    setPaused(false);
  }

  function toggleMenu(e) {
    e.stopPropagation();
    setAcctOpen(false);
    const next = !menuOpen;
    setMenuOpen(next);
    setPaused(next);
  }
  function runMenu(fn) {
    setMenuOpen(false);
    setPaused(false);
    fn();
  }

  async function logout() {
    await fetch("/logout", { method: "POST" });
    location.href = "/login";
  }

  const who = `${me.display_name} (@${me.handle})${me.is_admin ? " · admin" : ""}`;

  return html`<header id="topbar">
    <button id="nav-btn" class="icon-btn" aria-controls="sidebar" aria-label="Toggle navigation" onClick=${onNav}><${Icon} name="menu" /></button>
    ${!grain ? html`<button class="jump" onClick=${switchTo}>
      <${Icon} name="search" /><span>Find a grain or page</span><kbd>${/Mac|iPhone|iPad/.test(navigator.platform) ? "⌘ K" : "Ctrl K"}</kbd>
    </button>` : html`<button class="icon-btn" title="Back to workspace" aria-label="Back to workspace" onClick=${onHome}><${Icon} name="back" /></button>`}
    ${grain && (renaming
      ? html`<input
          class="grain-title-input"
          value=${value}
          autofocus
          onInput=${(e) => setValue(e.target.value)}
          onBlur=${commitRename}
          onKeyDown=${(e) => {
            if (e.key === "Enter") {
              e.preventDefault();
              commitRename();
            } else if (e.key === "Escape") {
              e.preventDefault();
              cancelRename();
            }
          }}
        />`
      : html`<span
          class="grain-title"
          title=${grain ? (canManage ? "Click to rename" : "") : ""}
          style=${grain && canManage ? "cursor:pointer" : "cursor:default"}
          onClick=${() => grain && beginRename()}
        >${grain.name}</span>`)}
    <div class="right">
      ${routed
        ? html`<a class="grain-popout" href=${grain.route_url} target="_blank" rel="noopener" title="Open in new tab" aria-label="Open in new tab"><${Icon} name="external" /></a>`
        : null}
      ${canManage || routed
        ? html`<div class="grain-menu-wrap" ref=${menuWrap}>
            <button class="icon-btn" title="Grain actions" aria-label="Grain actions" aria-haspopup="true" onClick=${toggleMenu}><${Icon} name="more" /></button>
            ${menuOpen
              ? html`<div class="grain-menu">
                  ${routed && !me.is_anonymous && html`<button onClick=${() => runMenu(onShare)}>Share</button>`}
                  ${routed && html`<button onClick=${() => runMenu(() => installGrain(grain))}>Install on device</button>`}
                  ${canManage && html`
                  <button onClick=${() => runMenu(() => inspect(grain.id))}>Details & logs</button>
                  ${(shelves || [])
                    .filter((s) => (s.role === "owner" || s.role === "edit")
                      && !(s.items || []).some((it) => it.instanceId === grain.id))
                    .map(
                      (s) => html`<button key=${s.id} onClick=${() => runMenu(() => onAddToShelf(s, grain))}>
                        add to “${s.name}”
                      </button>`,
                    )}
                  <button onClick=${() => runMenu(onRestart)}>Restart</button>
                  <button onClick=${() => runMenu(onStop)}>Stop</button>
                  <button class="danger" onClick=${() => runMenu(onDelete)}>Delete</button>
                  `}
                </div>`
              : null}
          </div>`
        : null}
      <button class="icon-btn inbox" title="Access requests"
        aria-label=${inboxError ? "Access requests, count unavailable" : "Access requests, " + pending + " pending"}
        onClick=${() => goTab("access")}><${Icon} name="inbox" size=${20} />
        ${(pending > 0 || inboxError) && html`<span class="nav-badge">${inboxError ? "!" : pending}</span>`}
      </button>
      <div class="acct-wrap" ref=${acctWrap}>
        <button
          class="avatar-btn"
          title=${who} aria-label="Account menu" aria-expanded=${acctOpen}
          aria-haspopup="true"
          onClick=${(e) => {
            e.stopPropagation();
            if (menuOpen) runMenu(() => {});
            setAcctOpen((o) => !o);
          }}
        ><${Avatar} user=${me} size=${30} /><span>${me.is_anonymous ? "Guest" : me.display_name || me.handle}</span><${Icon} name="down" size=${14} /></button>
        ${acctOpen
          ? html`<div class="grain-menu acct-menu">
              ${me.is_anonymous ? html`
                <div class="acct-who">Guest access stays in this browser. Signing in replaces this guest session.</div>
                <button onClick=${() => location.assign("/login")}>Sign in</button>
              ` : html`<div class="acct-who">${who}</div>`}
              <button onClick=${() => {
                setAcctOpen(false);
                fileRef.current && fileRef.current.click();
              }}>Change avatar…</button>
              ${me.avatar_updated_at
                ? html`<button onClick=${onRemoveAvatar}>Remove avatar</button>`
                : null}
              <button onClick=${() => {
                setAcctOpen(false);
                openNotifications(grain?.can_notify ? grain.id : "");
              }}>Notifications</button>
              <button onClick=${logout}>Sign out</button>
            </div>`
          : null}
      </div>
      <input
        ref=${fileRef}
        type="file"
        accept="image/png,image/jpeg,image/webp,image/gif"
        style="display:none"
        onChange=${onPickAvatar}
      />
    </div>
  </header>`;
}

// --- framed grain -----------------------------------------------------

// Swap the main pane to an iframe of the grain. We mint the handoff token
// from the shell's first-party origin and point the iframe at the grain's
// /_handoff_redeem so no session cookie has to cross origins. Keyed by id
// upstream, so a tick refresh never reloads the frame.
// The framed-grain area. While the grain is booting (anything but
// ready), owners/admins see its live log instead of a stalled iframe —
// the slow-startup story (migrations, initdb) plays out in front of
// them, and the frame swaps in the moment a status refresh flips
// to ready. Non-managers keep the old behavior (the iframe request
// itself blocks on wake-on-call). Mounting the log view also kicks an
// explicit wake: with no iframe request in flight, nothing else would
// start a hibernated grain. Use /wake (start-if-down, no-op if already
// up) — NOT /restart, which now genuinely stops+starts and would cycle a
// grain that's merely mid-boot.
function GrainView({ inst, me }) {
  const canManage = me.is_admin || inst.owner_id === me.id;
  const framable = !!inst.route_url;
  // The shell's shared event stream normally flips `inst.status`, but the
  // boot view must not depend on it alone: if that update is missed (the
  // stream was down across a platform restart, or a menu paused it), the
  // grain would sit on its log forever. Poll its status while booting too.
  const [readyId, setReadyId] = useState(null);
  const booting = framable && inst.status !== "ready" && readyId !== inst.id && canManage;
  useEffect(() => {
    if (booting) post(`/api/instances/${inst.id}/wake`);
  }, [inst.id, booting]);
  useEffect(() => {
    if (!booting) return;
    const timer = setInterval(async () => {
      try {
        const row = (await getJson("/api/instances")).find((i) => i.id === inst.id);
        if (row && row.status === "ready") setReadyId(inst.id);
      } catch {
        /* next tick */
      }
    }, 3000);
    return () => clearInterval(timer);
  }, [inst.id, booting]);
  if (!framable) return html`<${GrainNoUiView} inst=${inst} canManage=${canManage} />`;
  if (booting) {
    return html`<div id="boot-log">
      <p class="status">
        <b>${inst.name}</b> is ${inst.status === "stopped" ? "waking up" : inst.status}… live log:
      </p>
      <${LogPanel} id=${inst.id} height=${480} />
    </div>`;
  }
  return html`<${GrainFrame} inst=${inst} />`;
}

// The view for a grain with no HTTP route — a package's router,
// providers and tool grains. There's no UI to frame, so the log is the
// view: what it's exporting and what it's doing. Deliberately no wake
// kick (unlike the booting branch above, where the frame's own request
// would have woken the grain anyway): reading a helper's log shouldn't
// restart it. The top bar's restart is right there if you want one.
function GrainNoUiView({ inst, canManage }) {
  const exports = (inst.provides || []).filter((p) => p !== "accept_cap.v1");
  return html`<div id="boot-log">
    <p class="status">
      <b>${inst.name}</b> has no web UI${exports.length
        ? html` — it is ${inst.status} and serves <code>${exports.join(", ")}</code> to the grains bound to it`
        : html` — it is ${inst.status}`}.
    </p>
    ${canManage
      ? html`<${LogPanel} id=${inst.id} height=${480} />`
      : html`<p class="status">Its log is visible to the grain's owner.</p>`}
  </div>`;
}

function GrainFrame({ inst }) {
  const [src, setSrc] = useState(null);
  useEffect(() => {
    let live = true;
    setSrc(null);
    (async () => {
      let url = inst.route_url;
      try {
        const r = await fetch("/api/grain-handoff?grain=" + encodeURIComponent(inst.route_host));
        if (r.ok) url = (await r.json()).url;
      } catch {
        /* fall back to the grain URL + in-iframe dance */
      }
      if (live) setSrc(url);
    })();
    return () => {
      live = false;
    };
  }, [inst.id]);
  // Only the Relay frame may prompt for media. The browser still requires
  // user consent, and the delegation is restricted to the frame's source.
  const media = inst.app_id === "relay" ? "camera 'src'; microphone 'src'; display-capture 'src'; autoplay 'src'; fullscreen 'src'; encrypted-media 'src'; picture-in-picture 'src'" : undefined;
  return html`<iframe id="grain-frame" title="grain" allow=${media} src=${src || undefined}></iframe>`;
}

// --- web push (client half; server half is push.rs) -------------------

// Close this device's shown notifications matching `pred` — the local
// half of acknowledgement (no push, no quota). Best-effort: no SW, no
// permission, no problem.
function closeLocalNotifications(pred) {
  if (!("serviceWorker" in navigator)) return;
  navigator.serviceWorker.ready
    .then((reg) => reg.getNotifications())
    .then((ns) => ns.filter(pred).forEach((n) => n.close()))
    .catch(() => {});
}

installSessionGuard();
render(html`<${App} />`, document.getElementById("app"));
