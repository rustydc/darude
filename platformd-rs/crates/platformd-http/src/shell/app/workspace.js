// Home, grain management and the launchable app library.
import { html, useState, useLayoutEffect, useRef } from "@app/preact.js";
import { useApp } from "@app/ctx.js";
import { short, send, post, getJson } from "@app/api.js";
import { AppIcon, AsyncButton, LogPanel, Icon, Search, Empty, useModal, useLoader } from "@app/ui.js";

function roleOf(inst, me) {
  if (inst.owner_id === me.id) return "owner";
  if (inst.owner_id == null) return me.is_admin ? "platform" : "shared";
  return "shared";
}

// Navigate-to-download: the endpoint answers with Content-Disposition:
// attachment, so the browser saves the stream without leaving the page.
function downloadFile(url, filename = "") {
  const a = document.createElement("a");
  a.href = url;
  a.download = filename;
  document.body.appendChild(a);
  a.click();
  a.remove();
}

// Pick a package .tgz and POST it as the raw request body to the
// app-upload endpoint (admin; self-contained image packages only —
// the server rejects anything else). Resolves when the round-trip
// finishes so AsyncButton's busy state tracks the actual upload.
// With a `url`, publishes a new version of an existing app instead.
function uploadPackage(url = "/api/apps/upload") {
  return new Promise((resolve) => {
    const input = document.createElement("input");
    input.type = "file";
    input.accept = ".tgz,.gz,.tar,application/gzip";
    input.addEventListener("cancel", () => resolve());
    input.onchange = async () => {
      const f = input.files && input.files[0];
      if (!f) return resolve();
      try {
        const r = await fetch(url, { method: "POST", body: f });
        if (!r.ok) {
          let msg = `HTTP ${r.status}`;
          try {
            msg = (await r.json()).error || msg;
          } catch {}
          alert(`upload failed: ${msg}`);
        }
      } catch (e) {
        alert(`upload failed: ${e}`);
      }
      resolve();
    };
    input.click();
  });
}

// Keep credentials out of URLs, browser storage, and app state. For age
// backups the first stanza tells us which credential to ask for.
function BackupDialog({ grain, restoring, close }) {
  const ref = useModal();
  const app = useApp();
  const [kind, setKind] = useState(restoring ? "" : "passphrase");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const path = "/api/instances/" + grain.id;
  const title = restoring ? "Restore backup" : "Back up data";

  async function inspect(input) {
    setKind("");
    setError("");
    const file = input.files[0];
    if (!file) return;
    try {
      const bytes = new Uint8Array(await file.slice(0, 64).arrayBuffer());
      if (input.files[0] !== file) return;
      const header = new TextDecoder().decode(bytes);
      if (header.startsWith("age-encryption.org/v1\n-> scrypt ")) setKind("passphrase");
      else if (header.startsWith("age-encryption.org/v1\n-> X25519 ")) setKind("identity");
      else if (bytes[0] === 31 && bytes[1] === 139) setKind("legacy");
      else setError("Choose a Darude .grain.age or .grain.tgz file.");
    } catch { setError("Couldn’t read this file."); }
  }

  async function submit(event) {
    event.preventDefault();
    if (busy || !kind) return;
    const fields = event.currentTarget.elements;
    const secret = fields.credential?.value;
    if (fields.repeat && fields.repeat.value !== secret) {
      setError("Passphrases don’t match.");
      return;
    }
    setBusy(true);
    setError("");
    try {
      let response;
      if (restoring) {
        let body = fields.archive.files[0];
        if (kind !== "legacy") {
          const parts = new FormData();
          parts.append(kind, secret);
          parts.append("backup", body);
          body = parts;
        }
        response = await fetch(path + "/restore", { method: "POST", body });
      } else {
        response = await fetch(path + "/backup" + (fields.bundle.checked ? "?package=1" : ""), {
          method: "POST", headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ [kind]: secret }),
        });
      }
      if (!response.ok) {
        const data = await response.json().catch(() => ({}));
        setError(data.error || "Couldn’t complete the request. Please try again.");
        return;
      }
      if (!restoring) {
        const filename = response.headers.get("Content-Disposition")?.match(/filename="([^"]+)"/)?.[1];
        const url = URL.createObjectURL(await response.blob());
        downloadFile(url, filename || "backup.grain.age");
        setTimeout(() => URL.revokeObjectURL(url), 60000);
      } else {
        app.refresh();
        app.notify("Restored “" + grain.name + "”.");
      }
      close();
    } catch {
      setError("Couldn’t finish the transfer. Check your connection and try again.");
    } finally { setBusy(false); }
  }

  return html`<dialog ref=${ref} aria-label=${title} onClose=${close} onCancel=${e => busy && e.preventDefault()}>
    <form class="body" onSubmit=${submit} autocomplete="off">
      <h3>${title}</h3>
      ${restoring ? html`
        <p class="status">This replaces all data in “${grain.name}”. The server keeps one previous copy until the next restore.</p>
        <label for="backup-file">Backup file</label>
        <input id="backup-file" type="file" name="archive" disabled=${busy} required
          accept=".age,.tgz,.gz,application/gzip" onChange=${e => inspect(e.currentTarget)} />` : html`
        <p class="status">“${grain.name}” will pause briefly. Keep the passphrase or secret key somewhere safe. Darude can’t recover it.</p>
        <label for="backup-method">Encrypt with</label>
        <select id="backup-method" value=${kind} disabled=${busy}
          onChange=${e => { setKind(e.currentTarget.value); setError(""); }}>
          <option value="passphrase">Passphrase</option>
          <option value="recipient">age public key</option>
        </select>`}
      ${kind === "legacy" && html`<p class="status">This is an older, unencrypted backup.</p>`}
      ${kind && kind !== "legacy" && html`<div key=${kind}>
        <label for="backup-key">${kind === "identity" ? "age secret key" : kind === "recipient"
          ? "age public key" : restoring ? "Passphrase" : "Passphrase (at least 12 characters)"}</label>
        <input name="credential" id="backup-key" disabled=${busy} required spellcheck="false"
          type=${kind === "recipient" ? "text" : "password"} autocomplete="off"
          placeholder=${kind === "identity" ? "AGE-SECRET-KEY-…" : kind === "recipient" ? "age1…" : ""}
          minlength=${!restoring && kind === "passphrase" ? 12 : undefined} maxlength="512" />
        ${!restoring && kind === "passphrase" && html`
          <label for="backup-confirm">Confirm passphrase</label>
          <input id="backup-confirm" name="repeat" type="password" autocomplete="off" disabled=${busy} required />`}
        ${kind === "identity" && html`<p class="status">Darude uses this key on the server for this restore. To keep it offline, decrypt locally with age and upload the .tgz file.</p>`}
      </div>`}
      ${!restoring && html`<label><input type="checkbox" name="bundle" disabled=${busy} /> Include the app package</label>`}
      ${error && html`<p class="err" role="alert">${error}</p>`}
      <div class="row">
        <button type="button" disabled=${busy} onClick=${close}>Cancel</button>
        <button class=${restoring ? "danger" : "primary"} disabled=${busy || !kind}>
          ${restoring ? busy ? "Restoring…" : "Replace data" : busy ? "Encrypting…" : "Download encrypted backup"}</button>
      </div>
    </form>
  </dialog>`;
}

// Personal labels and order come from the shelf. Use live instance rows
// for status, routes and management, including new arrivals before a shelf event.
export function visibleGrains(grains, shelf, hiddenOnly = false) {
  const byId = new Map(grains.map(i => [i.id, i]));
  const visible = [];
  for (const entry of shelf) {
    if (entry.kind !== "grain") continue;
    const grain = byId.get(entry.refId);
    if (!grain) continue;
    byId.delete(entry.refId);
    if (!!entry.hidden === hiddenOnly) visible.push({
      ...grain, name: entry.label || grain.name, originalName: grain.name, entryId: entry.entryId,
    });
  }
  return hiddenOnly ? visible : [...visible, ...byId.values()];
}

// Each app has a stable contour pattern, independent of grain name or
// position. The lines are decorative and never encode status.
function Contours({ seed }) {
  let n = 0;
  for (const ch of seed) n = (n * 31 + ch.charCodeAt(0)) >>> 0;
  const h = n % 27;
  return html`<svg class="contours" viewBox="0 0 170 92" aria-hidden="true"
    fill="none" stroke="currentColor" stroke-width="1" style=${{ color: `var(--ink${n % 5})` }}>
    ${Array.from({ length: 14 }, (_, i) => html`
      <path d=${`M${4 + i * 3} 98 C57 ${35 + h + i * 4} 114 ${97 - h + i} 176 ${5 + i * 5}`} />`)}
  </svg>`;
}

function Grain({ grain }) {
  const { me, openGrain, inspect, apps, grains } = useApp();
  const pkg = apps.find(a => a.app_id === grain.app_id);
  const parent = grains.find(i => i.id === grain.parent_id);
  const label = parent?.name || pkg?.name || grain.app_id;
  const shared = grain.owner_id !== me.id;
  return html`<article class="grain">
    <${Contours} seed=${grain.app_id || grain.id} />
    <a class="grain-open" href=${"/shell/grain/" + encodeURIComponent(grain.id)}
      title=${grain.name + " · " + short(grain.id)}
      onClick=${e => {
        if (e.metaKey || e.ctrlKey || e.shiftKey || e.altKey || e.button !== 0) return;
        e.preventDefault();
        openGrain(grain);
      }}>
      <${AppIcon} instanceId=${grain.id} size=${40} />
      <span class="grain-info">
        <strong>${grain.name}</strong>
        <span class="metadata">
          <span class="state"><span class=${"dot " + grain.status}></span>${grain.status}</span>
          ${grain.update_available && html`<span>Update available</span>`}
          ${shared && html`<span>${roleOf(grain, me) === "platform" ? "Platform" : "Shared"}</span>`}
          ${label && label !== grain.name && html`<span>${label}</span>`}
        </span>
      </span>
    </a>
    <button class="icon-btn grain-more" aria-label=${"Manage " + grain.name} title="Grain details"
      onClick=${() => inspect(grain.id)}><${Icon} name="more" /></button>
  </article>`;
}

function shelfSummary(shelf) {
  const n = shelf.items.length;
  const owner = shelf.role !== "owner" && shelf.ownerHandle;
  return html`<span class="metadata">
    <span>${n} ${n === 1 ? "grain" : "grains"}</span>
    ${owner ? html`<span title=${"Shared by @" + owner}><span class="shared-by">Shared by </span>@${owner}</span>` :
      (shelf.role !== "owner" || shelf.shares?.length > 0) && html`<span>Shared</span>`}
  </span>`;
}

function Folder({ shelf }) {
  const { goTab, manageShelf } = useApp();
  const path = "shelf/" + shelf.id;
  return html`<article class="grain folder">
    <a class="grain-open" href=${"/shell/" + path} title=${shelf.name}
      onClick=${e => {
        if (e.metaKey || e.ctrlKey || e.shiftKey || e.altKey || e.button !== 0) return;
        e.preventDefault();
        goTab(path);
      }}>
      <svg width="40" height="40" viewBox="0 0 40 40" aria-hidden="true">
        <path fill="#285ad4" d="M2 10Q2 5 7 5H14Q16 5 18 7L21 10H33Q38 10 38 15V29Q38 34 33 34H7Q2 34 2 29Z"/>
        <rect x="6" y="13" width="28" height="14" rx="3" fill="#f2f7ff"/>
        <path fill="#78a9ff" d="M1 20Q1 16 5 16H35Q39 16 39 20L38 30Q37 35 32 35H8Q3 35 2 30Z"/>
      </svg>
      <span class="grain-info"><strong>${shelf.name}</strong>${shelfSummary(shelf)}</span>
    </a>
    <button class="icon-btn grain-more" aria-label=${"Manage shelf " + shelf.name} title="Manage shelf"
      onClick=${() => manageShelf(shelf)}><${Icon} name="more" /></button>
  </article>`;
}

function GrainList({ rows, folders = [], layout }) {
  return html`<div class=${"grains " + layout}>
    ${folders.map(s => html`<${Folder} key=${"s:" + s.id} shelf=${s} />`)}
    ${rows.map(g => html`<${Grain} key=${g.id} grain=${g} />`)}
  </div>`;
}

// Keep a separate scroll position for the root and each shelf when opening a grain.
function useHomeLayout() {
  const { page, homeView } = useApp();
  const { scroll } = homeView.current;
  const section = useRef(null);
  useLayoutEffect(() => {
    const pane = section.current.closest("#tabviews");
    pane.scrollTop = scroll.get(page.path) || 0;
    const remember = () => scroll.set(page.path, pane.scrollTop);
    pane.addEventListener("scroll", remember);
    return () => pane.removeEventListener("scroll", remember);
  }, [page.path, scroll]);
  const [layout, setLayout] = useState(() => {
    try { return localStorage.getItem("darude.layout") === "list" ? "list" : "grid"; }
    catch { return "grid"; }
  });
  return { section, layout, setLayout };
}

function LayoutToggle({ layout, setLayout }) {
  return html`<div class="view-toggle" role="group" aria-label="Layout">
    ${["grid", "list"].map(v => html`<button class="icon-btn" title=${v + " view"}
      aria-label=${v + " view"} aria-pressed=${layout === v} onClick=${() => {
        setLayout(v);
        try { localStorage.setItem("darude.layout", v); } catch { /* optional */ }
      }}><${Icon} name=${v === "grid" ? "apps" : "list"} size=${16} /></button>`)}
  </div>`;
}

export function Shelf() {
  const { currentShelf: folder, goTab, manageShelf, grains } = useApp();
  const { section, layout, setLayout } = useHomeLayout();
  const byId = new Map(grains.map(g => [g.id, g]));
  // Named shelves have their own order and labels, independent of personal
  // visibility. Use the same live items as the sidebar, including services.
  const rows = (folder?.items || []).map(item => ({
    ...(byId.get(item.instanceId) || {
      id: item.instanceId, status: item.status || "stopped",
      route_url: item.routeUrl, route_path: item.routePath,
    }),
    name: item.label,
  }));
  return html`<section ref=${section}>
    <button class="shelf-up" onClick=${() => goTab("")}><${Icon} name="back" size=${16} />My grains</button>
    ${folder ? html`
      <div class="heading">
        <h1>${folder.name}</h1>
        <button onClick=${() => manageShelf(folder)}><${Icon} name="more" />Manage shelf</button>
      </div>
      <div class="toolbar">
        ${shelfSummary(folder)}
        <${LayoutToggle} layout=${layout} setLayout=${setLayout} />
      </div>
      ${rows.length ? html`<${GrainList} rows=${rows} layout=${layout} />` :
        html`<${Empty} icon="folder" title="This shelf is empty">
          ${["edit", "owner"].includes(folder.role) && html`<p>Open a grain’s details in My grains to add it to this shelf.</p>`}
        <//>`}
    ` : html`<${Empty} icon="folder" title="Shelf unavailable">
      <p>The shelf may have been removed or your access may have changed.</p>
    <//>`}
  </section>`;
}

export function Home() {
  const { me, goTab, visible, grains, shelf, namedShelves, pending, inboxError, launching, homeView } = useApp();
  const view = homeView.current;
  const [filter, setFilter] = useState(view.filter);
  const [arranging, setArranging] = useState(false);
  const { section, layout, setLayout } = useHomeLayout();
  const hidden = grains.length - visible.length;
  const empty = !grains.length && !namedShelves.length;
  // Group only the root. Grain ownership can differ from shelf ownership,
  // so Mine and Shared still include grains from all of the user's shelves.
  const folders = filter === "All" ? namedShelves : [];
  const filed = new Set(folders.flatMap(s => s.items.map(item => item.instanceId)));
  const rows = filter === "Hidden" ? visibleGrains(grains, shelf, true)
    : filter === "All" ? visible.filter(g => !filed.has(g.id))
    : visible.filter(g => filter === "Mine" ? g.owner_id === me.id : g.owner_id !== me.id);
  const primary = rows.filter(g => g.route_url);
  const hasCards = folders.length + primary.length > 0;
  const helpers = rows.filter(g => !g.route_url);
  const movable = primary.filter(g => g.entryId);
  function chooseFilter(next) {
    view.filter = next;
    setFilter(next);
  }

  return html`<section ref=${section}>
    <div class="heading"><h1>My grains</h1>
      ${!empty && html`<button class="primary" onClick=${() => goTab("library")}><${Icon} name="plus" />New grain</button>`}
    </div>
    ${(pending > 0 || inboxError) && html`<button class="notice" onClick=${() => goTab("access")}>
      <${Icon} name=${inboxError ? "warning" : "inbox"} size=${20} />
      <span>${inboxError ? "Couldn’t check all access requests. Open Access to retry."
        : `${pending} access request${pending === 1 ? "" : "s"} waiting for review`}</span>
      <${Icon} name="right" />
    </button>`}
    ${launching.map(p => html`<p role="status" key=${p.key}>Starting ${p.name}…</p>`)}
    ${empty ? html`<${Welcome} />` : html`
      <div class="toolbar">
        <div class="filters" role="group" aria-label="Filter grains">
          ${["All", "Mine", "Shared", ...(hidden || filter === "Hidden" ? ["Hidden"] : [])].map(f =>
            html`<button aria-pressed=${f === filter} onClick=${() => chooseFilter(f)}>${f}</button>`)}
        </div>
        <div class="display-options">
        ${filter === "All" && movable.length > 1 && html`<button class="arrange-btn"
          title="Arrange grains" aria-label="Arrange grains" onClick=${() => setArranging(true)}>
          <${Icon} name="arrange" size=${16} /><span>Arrange</span>
        </button>`}
        <${LayoutToggle} layout=${layout} setLayout=${setLayout} />
        </div>
      </div>
      ${arranging && html`<${Arrange} grains=${movable} close=${() => setArranging(false)} />`}
      ${!rows.length && !folders.length && html`<${Empty} icon="stack" title=${filter === "Shared" ? "No grains shared with you" : "No grains in this view"}>
        ${hidden > 0 && filter !== "Hidden" && html`<button onClick=${() => chooseFilter("Hidden")}>View hidden grains</button>`}
      <//>`}
      ${hasCards && html`<${GrainList} folders=${folders} rows=${primary} layout=${layout} />`}
      ${helpers.length > 0 && html`<details class="helpers" open=${!hasCards || view.helpers}
        onToggle=${e => { if (hasCards) view.helpers = e.currentTarget.open; }}>
        <summary>Background services <span>${helpers.length}</span><${Icon} name="down" size=${16} /></summary>
        <${GrainList} rows=${helpers} layout="list" />
      </details>`}
    `}
  </section>`;
}

// Only reorder routed grains shown at the root. Shelved and hidden grains,
// helpers and app factories keep their slots in the personal order.
function Arrange({ grains, close }) {
  const { shelf, refresh, notify } = useApp();
  const dialog = useModal();
  const list = useRef(null);
  const [original] = useState(grains);
  const [order, setOrder] = useState(original);
  const [drag, setDrag] = useState(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [announcement, announce] = useState("");
  const stale = original.length !== grains.length || original.some((g, i) => g.entryId !== grains[i].entryId);
  const changed = order.some((g, i) => g !== original[i]);
  function move(grain, to, control) {
    const from = order.indexOf(grain);
    if (from === to || to < 0 || to >= order.length || busy) return;
    const next = order.slice();
    next.splice(from, 1);
    next.splice(to, 0, grain);
    setOrder(next);
    announce(`${grain.name}, position ${to + 1} of ${order.length}`);
    if (control) requestAnimationFrame(() => {
      control.focus({ preventScroll: true });
      control.closest("li")?.scrollIntoView({ block: "nearest" });
    });
  }
  function dragTo(e) {
    if (!drag || e.pointerId !== drag.pointer) return;
    const el = list.current;
    const rect = el.getBoundingClientRect();
    if (e.clientY < rect.top + 24) el.scrollTop -= 12;
    if (e.clientY > rect.bottom - 24) el.scrollTop += 12;
    const y = e.clientY - rect.top + el.scrollTop;
    move(drag.grain, Math.max(0, Math.min(order.length - 1, Math.floor(y / el.firstElementChild.offsetHeight))));
  }
  async function save() {
    if (stale || busy || !changed) return;
    setBusy(true);
    setError("");
    const ids = new Set(order.map(g => g.entryId));
    let slot = 0;
    const entryIds = shelf.map(e => ids.has(e.entryId) ? order[slot++].entryId : e.entryId);
    try {
      const r = await post("/api/shelf/reorder", { entryIds });
      if (!r.ok) return setError(r.data.error || "Couldn’t save the order. Try again.");
      await refresh();
      close();
      notify("Grain order saved.");
    } catch {
      setError("Couldn’t reach Darude. Check your connection and try again.");
    } finally { setBusy(false); }
  }
  return html`<dialog class="arrange-dialog" aria-label="Arrange grains" ref=${dialog}
    onCancel=${e => busy && e.preventDefault()} onClose=${close}>
    <div class="body">
      <h3>Arrange grains</h3>
      <p class="status">Drag the handles or use the arrows to change the order on your home screen.</p>
      <ol ref=${list} onPointerMove=${dragTo} onLostPointerCapture=${() => setDrag(null)}>
        ${order.map((g, i) => html`<li key=${g.id} class=${drag?.grain === g ? "moving" : ""}>
          <span class="grip" aria-hidden="true" onPointerDown=${e => {
            if (!e.isPrimary || e.button !== 0 || busy) return;
            list.current.setPointerCapture(e.pointerId);
            setDrag({ grain: g, pointer: e.pointerId });
          }}><${Icon} name="grip" /></span>
          <${AppIcon} instanceId=${g.id} size=${26} />
          <span class="grain-name" title=${g.name}>${g.name}</span>
          ${[-1, 1].map(delta => html`<button class="icon-btn" disabled=${busy}
            aria-label=${"Move " + g.name + (delta < 0 ? " up" : " down")}
            aria-disabled=${i + delta < 0 || i + delta >= order.length}
            onClick=${e => move(g, i + delta, e.currentTarget)}>
            <${Icon} name=${delta < 0 ? "up" : "moveDown"} size=${16} />
          </button>`)}
        </li>`)}
      </ol>
      <span class="sr-only" role="status">${announcement}</span>
      ${!busy && (stale || error) && html`<p role="alert" class="err">
        ${stale ? "Your grains changed. Close and reopen Arrange to see the new list." : error}
      </p>`}
      <div class="row">
        <button disabled=${busy} onClick=${close}>Cancel</button>
        <button class="primary" disabled=${!changed || busy || stale} onClick=${save}>
          ${busy ? "Saving…" : "Save order"}</button>
      </div>
    </div>
  </dialog>`;
}

function Welcome() {
  const { me, goTab, shelf } = useApp();
  const canLaunch = shelf.some(e => e.kind === "factory" && !e.hidden);
  return html`<div class="welcome">
    <svg viewBox="0 0 500 240" preserveAspectRatio="xMaxYMax slice" aria-hidden="true">
      <circle cx="364" cy="100" r="44" fill="#ffcb79"/>
      <path d="M15 240Q130 195 210 154T360 136T500 96V240Z" fill="#9bbfff"/>
      <path d="M0 240Q90 165 190 178T384 145T500 126V240Z" fill="#648ff7"/>
      <path d="M90 240Q210 177 330 185T500 140V240Z" fill="#3c65ce"/>
      <path d="M190 240Q280 227 362 200T500 186V240Z" fill="#203fa0"/>
    </svg>
    <div><h2>${canLaunch ? "Start your first grain" : "Your workspace is ready"}</h2>
      <p>${canLaunch ? "A grain is your own copy of an app. Pick one to get started, then share it with people or agents."
        : me.is_admin ? "Upload an app package to the library to create your first grain."
        : "Ask someone to share a grain with you or give you access to an app."}</p>
      <button class="primary" onClick=${() => goTab("library")}>Explore app library <${Icon} name="right" size=${16} /></button>
    </div>
  </div>`;
}

// Which version of its app a grain runs, and the way to another one.
function GrainVersion({ grain, me }) {
  const app = useApp();
  const path = "/api/instances/" + grain.id;
  const { data, reload } = useLoader(() => getJson(path + "/release"), [app.tick, grain.id]);
  const [error, setError] = useState("");
  if (!data?.current) return null;
  const { current, available, rollback } = data;
  // Two builds can carry one version number; the digest tells them apart.
  const named = r => `${r.version} (${r.digest.replace(/^sha256:/, "").slice(0, 7)})`;
  async function run(action, body, done) {
    setError("");
    try {
      const r = await post(path + action, body);
      if (r.ok) app.notify(done);
      else setError(r.data.error || "That didn’t work.");
    } catch { setError("Couldn’t reach Darude. Check your connection and try again."); }
    await Promise.all([reload(), app.refresh()]);
  }
  const update = () => run("/update",
    { releaseId: available.releaseId, acceptAccess: available.addedAccess },
    `Updated “${grain.name}”.`);
  async function undo() {
    const when = new Date(rollback.updatedAt).toLocaleString();
    if (!confirm(`Go back to version ${rollback.version}?\n\n` +
      `This also returns the data in “${grain.name}” to how it was before the update on ${when}. ` +
      "Anything added since then will no longer appear.")) return;
    await run("/rollback", {}, `Undid the update to “${grain.name}”.`);
  }
  return html`<h2>Version</h2>
    <p class="status">Running ${named(current)}.${" "}
      ${!available ? "This is the latest version."
        : available.automatic ? `Version ${named(available)} will be used the next time this grain starts.`
        : `Version ${named(available)} is available.`}</p>
    ${available?.addedAccess.length > 0 && html`<p class="status">The update also asks for new access:</p>
      <ul>${available.addedAccess.map(a => html`<li key=${a}>${a}</li>`)}</ul>`}
    ${available?.losesHostKernel && html`<p class="status">An admin approved the running version to use the host
      kernel. That doesn’t cover the new one, so it will run in the standard sandbox until approved.</p>`}
    ${available?.lastError && html`<p class="err">The last try didn’t work, so nothing changed.</p>
      <pre>${available.lastError}</pre>`}
    ${error && html`<p class="err" role="alert">The update didn’t go through.</p><pre>${error}</pre>`}
    <div class="row-actions">
      ${available && html`<${AsyncButton} busy="Updating…" onClick=${update}>
        ${available.addedAccess.length ? "Allow and update" : available.lastError ? "Try again" : "Update"}<//>`}
      ${rollback && html`<${AsyncButton} busy="Undoing…" onClick=${undo}>Undo last update<//>`}
      ${me.is_admin && !data.updatesItself && html`<${AsyncButton} busy="Uploading…" onClick=${async () => {
        await uploadPackage(`/api/apps/${data.packageId}/releases`);
        await Promise.all([reload(), app.refresh()]);
      }}>Upload new version<//>`}
    </div>
    ${available && html`<p class="status">Updating pauses the grain briefly. If the new version doesn’t start,
      the current one is put back with its data.</p>`}`;
}

function Devices({ grain }) {
  const path = "/api/instances/" + grain.id + "/devices";
  const { data, reload } = useLoader(() => getJson(path), [path]);
  const [error, setError] = useState("");
  const [label, setLabel] = useState("");
  const [issued, setIssued] = useState(null);
  async function create() {
    const r = await post(path, { label });
    if (!r.ok) return setError(r.data.error || "Couldn’t update devices.");
    setError("");
    setIssued(r.data);
    setLabel("");
    reload();
  }
  async function revoke(device) {
    const r = await send("DELETE", path + "/" + device.id);
    if (!r.ok) return setError(r.data.error || "Couldn’t update devices.");
    setError("");
    if (issued?.id === device.id) setIssued(null);
    reload();
  }
  return html`<section>
    <h2>Device passwords</h2>
    <p class="status">Each password grants your current access to this grain. Use a separate password for each device.</p>
    ${error && html`<p role="alert" class="err">${error}</p>`}
    ${issued ? html`<p role="status">Copy this password now. It’s only shown once.</p>
      <label>Server URL<input readonly value=${grain.route_url + "_darude/client/"} onClick=${e => e.target.select()} /></label>
      <label>Username<input readonly value=${issued.username} /></label>
      <label>Device password<input readonly value=${issued.password} onClick=${e => e.target.select()} /></label>
      <button onClick=${() => setIssued(null)}>Done</button>`
      : html`<div class="row-actions"><input aria-label="Device name" maxlength="64" placeholder="Device name"
        value=${label} onInput=${e => setLabel(e.target.value)} />
        <${AsyncButton} disabled=${!label.trim()} onClick=${create}>Create password<//></div>`}
    ${(data || []).map(d => html`<div class="row-actions" key=${d.id}>${d.label}
      <${AsyncButton} onClick=${() => revoke(d)}>Revoke<//></div>`)}
  </section>`;
}

export function GrainDetails({ grain, close }) {
  const app = useApp();
  const { me, openShare, openGrain, namedShelves, shelf, editName, notify } = app;
  const dialog = useModal();
  const [devices, setDevices] = useState(false);
  const [backup, setBackup] = useState("");
  const [logs, setLogs] = useState(false);
  const [error, setError] = useState("");
  const manage = me.is_admin || grain.owner_id === me.id;
  const entry = shelf.find(e => e.entryId === "g:" + grain.id);
  const addable = namedShelves.filter(s => ["owner", "edit"].includes(s.role)
    && !(s.items || []).some(it => it.instanceId === grain.id));
  const path = "/api/instances/" + grain.id;
  const label = entry?.label || grain.name;
  const patch = changes => send("PATCH", "/api/shelf/" + encodeURIComponent(entry.entryId), changes);
  function personalize() {
    editName({
      title: "Edit personal label", label: "Personal label", initial: label, reset: label !== grain.name,
      hint: `This changes the label on your shelf. The grain’s name stays “${grain.name}”.`,
      save: value => patch({ label: value === grain.name ? "" : value }),
    });
  }
  async function toggleHidden() {
    setError("");
    try {
      const r = await patch({ hidden: !entry.hidden });
      if (!r.ok) return setError(r.data.error || "Couldn’t update your shelf.");
      await app.refresh();
      close();
      notify(entry.hidden ? `Restored “${label}” to home.` : `Hid “${label}” from home.`, async () => {
        const result = await patch({ hidden: !!entry.hidden });
        if (!result.ok) throw new Error();
        await app.refresh();
      });
    } catch { setError("Couldn’t reach Darude. Check your connection and try again."); }
  }
  return html`<dialog class="wide grain-details" ref=${dialog} onClose=${close} aria-label="Grain details">
    <div class="body">
      <div class="heading">
        <${AppIcon} instanceId=${grain.id} size=${38} />
        <div class="detail-name">
          <div class="label-row"><h3>${label}</h3>
            ${entry && html`<button class="icon-btn" title="Edit personal label" aria-label="Edit personal label"
              onClick=${personalize}><${Icon} name="edit" size=${15} /></button>`}
          </div>
          ${label !== grain.name && html`<small>Original name · ${grain.name}</small>`}
          <span class="metadata"><span class="state"><span class=${"dot " + grain.status}></span>${grain.status}</span>
            <span>${roleOf(grain, me)}</span><code title=${grain.id}>${short(grain.id)}</code></span>
        </div>
        <button class="icon-btn" autofocus onClick=${close} aria-label="Close"><${Icon} name="close" /></button>
      </div>
      <div class="row-actions">
        <button class="primary" onClick=${() => { close(); openGrain(grain); }}>${grain.route_url ? "Open" : "View service"}</button>
        ${!me.is_anonymous && grain.route_url && html`<button onClick=${() => { close(); openShare(grain.id, grain.name); }}>Share & access</button>`}
        ${grain.device_access && grain.route_url && !me.is_anonymous && html`<button aria-expanded=${devices} onClick=${() => setDevices(!devices)}>Device passwords</button>`}
        ${grain.can_notify && html`<button onClick=${() => { close(); app.openNotifications(grain.id); }}>Notifications</button>`}
        ${manage && grain.embodied && html`<button onClick=${() => app.editProfile(grain.id)}>Instructions & notes</button>`}
        ${manage && html`<button onClick=${() => app.promptRename(grain)}>Rename</button>`}
        ${entry && html`<${AsyncButton} onClick=${toggleHidden} busy="Saving…">${entry.hidden ? "Show on home" : "Hide from home"}<//>`}
      </div>
      ${error && html`<p class="err" role="alert">${error}</p>`}
      ${devices && html`<${Devices} grain=${grain} />`}
      ${addable.length > 0 && html`<h2>Add to shelf</h2><div class="row-actions">
        ${addable.map(s => html`<button key=${s.id} onClick=${() => app.addToShelf(s, grain)}>${s.name}</button>`)}
      </div>`}
      ${manage && html`<h2>Service</h2>
        <div class="row-actions">
          <button aria-expanded=${logs} onClick=${() => setLogs(!logs)}>${logs ? "Hide logs" : "View logs"}</button>
          <${AsyncButton} onClick=${() => app.grainActionFor(grain, "/restart")}>Restart<//>
          <${AsyncButton} onClick=${() => app.grainActionFor(grain, "/stop")}>Stop<//>
        </div>
        ${logs && html`<${LogPanel} id=${grain.id} />`}
        <${GrainVersion} grain=${grain} me=${me} />
        <h2>Data & package</h2>
        <p class="status">Backups are encrypted with a passphrase or an age public key.</p>
        <div class="row-actions">
          <button onClick=${() => setBackup("export")}>Back up data</button>
          <button onClick=${() => setBackup("restore")}>Restore backup</button>
          ${backup && html`<${BackupDialog} grain=${grain} restoring=${backup === "restore"} close=${() => setBackup("")} />`}
          <button onClick=${() => downloadFile(path + "/package")}>Download app</button>
        </div>
        <div class="danger-zone"><button class="danger" onClick=${() => app.deleteGrainFor(grain)}>Delete grain</button></div>
      `}
    </div>
  </dialog>`;
}

export function Library() {
  const { apps, shelf, me, launch, refresh, launching } = useApp();
  const [text, setText] = useState("");
  const query = text.trim().toLowerCase();
  const packages = new Map(apps.map(a => [a.id, a]));
  // /api/apps is the installed inventory. Only the factories projected
  // into this user's shelf authorize launch.
  const rows = shelf.filter(e => e.kind === "factory" && !e.hidden && packages.has(e.refId))
    .map(e => ({ ...packages.get(e.refId), label: e.label }))
    .filter(a => [a.label, a.name, a.app_id, ...(a.provides || [])].join(" ").toLowerCase().includes(query));
  return html`<section>
    <div class="heading"><h1>App library</h1>
      ${me.is_admin && html`<${AsyncButton} busy="Uploading…" onClick=${async () => { await uploadPackage(); await refresh(); }}>
        <${Icon} name="upload" size=${16} />Upload app<//>`}
    </div>
    <p class="intro">Launch an app to create a new grain with its own data and permissions.</p>
    <div class="toolbar"><${Search} label="Search available apps" value=${text} onChange=${setText} /></div>
    ${!rows.length && html`<${Empty} icon="apps" title=${query ? "No matching apps" : "No apps available"}>
      ${query ? html`<button onClick=${() => setText("")}>Clear search</button>`
        : me.is_admin ? "Upload a .app.tgz package to get started." : "Ask an administrator for access to an app."}
    <//>`}
    <div class="catalog">${rows.map(a => html`<article class="package" key=${a.id}>
      <div class="package-title">
        <${AppIcon} packageId=${a.id} size=${40} />
        <div><strong>${a.label || a.name}</strong>
          <div class="status">${a.app_id}${a.version ? " · " + a.version : ""}</div></div>
        <${AsyncButton} class="launch" busy="Starting…" disabled=${launching.some(p => p.id === a.id)}
          onClick=${() => launch(a.id)}>Launch<//>
      </div>
      <details><summary>Package details <${Icon} name="down" size=${14} /></summary>
        <dl>
          <dt>Package</dt><dd><code>${a.id}</code></dd>
          <dt>Provides</dt><dd>${(a.provides || []).join(", ") || "None"}</dd>
          <dt>Requires</dt>
          <dd>${Object.entries(a.requires || {}).map(([key, req]) =>
            html`<div>${key} · ${req.interface || (req.egress ? "Network enabled" : "Network disabled")}</div>`)}
            ${!Object.keys(a.requires || {}).length && "None"}</dd>
        </dl>
        ${me.is_admin && html`<button onClick=${() => downloadFile(`/api/apps/${a.id}/download`)}>Download app</button>`}
      </details>
    </article>`)}</div>
  </section>`;
}
