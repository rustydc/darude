// The dashboard tab views (everything that renders inside #tabviews) plus
// the share and new-user dialogs. The console tab lives in its own module
// (console.js) because of its recursive schema-form machinery.
import { html, Fragment, useState, useEffect, useRef } from "@app/preact.js";
import {
  caches,
  nameFor,
  short,
  fmtTs,
  getJson,
  post,
  del,
  loadInstances,
  confirmDeleteInstance,
  loadCaps,
  loadUsers,
  loadAgents,
  uploadAgentAvatar,
  removeAgentAvatar,
} from "@app/api.js";
import { Pill, Chain, descendantsOf, useLoader, AsyncButton, Avatar, AppIcon, LogPanel } from "@app/ui.js";
import { useApp } from "@app/ctx.js";

// --- instances: "my apps" ---------------------------------------------

function roleOf(inst, me) {
  if (inst.owner_id === me.id) return "owner";
  if (inst.owner_id == null) return me.is_admin ? "platform" : "shared";
  return "shared";
}

// Navigate-to-download: the endpoint answers with Content-Disposition:
// attachment, so the browser saves the stream without leaving the page.
function downloadFile(url) {
  const a = document.createElement("a");
  a.href = url;
  a.download = "";
  document.body.appendChild(a);
  a.click();
  a.remove();
}

// Pick a package .tgz and POST it as the raw request body to the
// app-upload endpoint (admin; self-contained image packages only —
// the server rejects anything else). Resolves when the round-trip
// finishes so AsyncButton's busy state tracks the actual upload.
function uploadPackage() {
  return new Promise((resolve) => {
    const input = document.createElement("input");
    input.type = "file";
    input.accept = ".tgz,.gz,.tar,application/gzip";
    input.addEventListener("cancel", () => resolve());
    input.onchange = async () => {
      const f = input.files && input.files[0];
      if (!f) return resolve();
      try {
        const r = await fetch("/api/apps/upload", { method: "POST", body: f });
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

// Pick a .grain.tgz and POST it as the raw request body (same
// no-multipart convention as the app-upload endpoint). Resolves when
// the restore round-trip finishes (or the picker is cancelled) so
// AsyncButton's busy state tracks the actual work.
function restoreGrain(inst) {
  return new Promise((resolve) => {
    const input = document.createElement("input");
    input.type = "file";
    input.accept = ".tgz,.gz,.tar,application/gzip";
    input.addEventListener("cancel", () => resolve());
    input.onchange = async () => {
      const f = input.files && input.files[0];
      if (!f) return resolve();
      if (
        !confirm(
          `Replace ALL data in "${inst.name}" with this backup?\n\n` +
            "The grain is stopped for the swap and restarted after. " +
            "Its previous state is kept server-side as a one-slot undo " +
            "(state.pre-restore) until the next restore.",
        )
      )
        return resolve();
      try {
        const r = await fetch(`/api/instances/${inst.id}/restore`, {
          method: "POST",
          body: f,
        });
        if (!r.ok) {
          let msg = `HTTP ${r.status}`;
          try {
            msg = (await r.json()).error || msg;
          } catch {}
          alert(`restore failed: ${msg}`);
        }
      } catch (e) {
        alert(`restore failed: ${e}`);
      }
      resolve();
    };
    input.click();
  });
}

// The prompt-mode egress consent queue: a grain of yours (in prompt
// mode) asked to reach a host it has never been approved for; the
// proxy parked the connection as pending. Approve to add the host to
// the grain's effective allowlist, or block to answer no — either way
// the decision applies to the grain's next connection. Renders
// nothing while the queue is empty. Same live-update pattern as the
// powerbox ConsentRequests card (SSE "egress" pokes).
function EgressApprovals() {
  const [pending, setPending] = useState([]);
  const [busy, setBusy] = useState("");

  async function reload() {
    try {
      const r = await getJson("/api/egress/pending");
      setPending(r.pending || []);
    } catch {
      /* keep last */
    }
  }
  useEffect(() => {
    reload();
    const es = new EventSource("/api/events");
    es.addEventListener("egress", reload);
    return () => es.close();
  }, []);

  if (!pending.length) return null;

  async function decide(p, approve) {
    const key = p.instanceId + "|" + p.host;
    setBusy(key);
    try {
      const r = await post(`/api/egress/${approve ? "approve" : "block"}`, {
        instanceId: p.instanceId,
        host: p.host,
      });
      if (!r.ok) alert(r.data.error || "decision failed");
      await reload();
    } finally {
      setBusy("");
    }
  }

  return html`<div class="consent-requests">
    <h2>egress approvals (${pending.length})</h2>
    <p class="status">
      A grain of yours is in prompt mode and wants to reach a new host.
      Approving adds the host to that grain's allowed domains; blocking
      refuses it. Either applies to the grain's next connection.
    </p>
    ${pending.map((p) => {
      const key = p.instanceId + "|" + p.host;
      return html`<div class="consent-card" key=${key}>
        <div class="consent-head">
          <${AppIcon} instanceId=${p.instanceId} />
          <strong> ${p.instanceName || short(p.instanceId)}</strong>
          wants to reach <code>${p.host}</code>
        </div>
        <div class="consent-actions">
          <button disabled=${busy === key} onClick=${() => decide(p, true)}>allow</button>
          <button disabled=${busy === key} onClick=${() => decide(p, false)}>block</button>
        </div>
      </div>`;
    })}
  </div>`;
}

// Every grain the user can reach, with its lifecycle actions. This is
// the only place a grain with no HTTP route can be deleted: the top
// bar's delete acts on the *framed* grain, and a routeless helper (a
// package's router/provider/tool siblings) can never be framed — before
// this button they could only pile up.
export function InstancesTab() {
  const app = useApp();
  const me = app.me;
  const { data, reload } = useLoader(() => loadInstances(), [app.tick]);
  const rows = (data || []).filter((x) => !x.deleted);
  // Which grain's log panel is expanded under its row (one at a time).
  const [logsFor, setLogsFor] = useState(null);
  return html`<section>
    <${EgressApprovals} />
    <h2>my apps</h2>
    <table>
      <thead><tr>
        <th>name</th><th>status</th><th>role</th><th>id</th><th>open</th><th></th>
      </tr></thead>
      <tbody>
        ${rows.map((i) => {
          const role = roleOf(i, me);
          const canManage = role === "owner" || me.is_admin;
          return html`<${Fragment} key=${i.id}><tr>
            <td>${i.name}</td>
            <td><${Pill} kind=${i.status} /></td>
            <td><${Pill} kind=${role} /></td>
            <td><code class="id">${short(i.id)}</code></td>
            <td>
              ${i.route_url
                ? html`<a
                    href=${i.route_url}
                    onClick=${(e) => {
                      if (e.metaKey || e.ctrlKey || e.shiftKey || e.button !== 0) return;
                      e.preventDefault();
                      app.openGrain(i);
                    }}
                  >open</a>`
                : html`<a
                    href=${`/shell/grain/${i.id}`}
                    title="This grain has no web UI — opening it shows its live log"
                    onClick=${(e) => {
                      if (e.metaKey || e.ctrlKey || e.shiftKey || e.button !== 0) return;
                      e.preventDefault();
                      app.openGrain(i);
                    }}
                  >open</a>`}
            </td>
            <td>
              <div class="row-actions">
                ${canManage && i.route_path
                  ? html`<button onClick=${() => app.openShare(i.id, i.name)}>share</button>`
                  : null}
                ${canManage
                  ? html`<${AsyncButton}
                      busy="restarting…"
                      onClick=${async () => {
                        await post(`/api/instances/${i.id}/restart`);
                        reload();
                      }}
                    >restart<//>`
                  : null}
                ${canManage
                  ? html`<button
                      title="Download this grain's state as a .grain.tgz backup (the grain is briefly hibernated so the archive is a clean shutdown)"
                      onClick=${() => downloadFile(`/api/instances/${i.id}/backup`)}
                    >backup</button>`
                  : null}
                ${canManage
                  ? html`<${AsyncButton}
                      busy="restoring…"
                      title="Replace this grain's state with an uploaded .grain.tgz backup"
                      onClick=${async () => {
                        await restoreGrain(i);
                        reload();
                      }}
                    >restore<//>`
                  : null}
                ${canManage
                  ? html`<button
                      title="Download the app package this grain runs as a .app.tgz (separate from the state backup; image packages re-install via upload app)"
                      onClick=${() => downloadFile(`/api/instances/${i.id}/package`)}
                    >download app</button>`
                  : null}
                ${canManage
                  ? html`<button
                      class=${logsFor === i.id ? "active" : ""}
                      title="Tail this grain's log (stdout/stderr + supervisor lifecycle markers)"
                      onClick=${() => setLogsFor(logsFor === i.id ? null : i.id)}
                    >logs</button>`
                  : null}
                ${canManage
                  ? html`<button
                      class="danger"
                      title="Permanently delete this grain, its capabilities and its data — along with any grains nested under it"
                      onClick=${async () => {
                        if (!(await confirmDeleteInstance(i, rows))) return;
                        if (app.refresh) await app.refresh();
                        reload();
                      }}
                    >delete</button>`
                  : null}
              </div>
            </td>
          </tr>
          ${logsFor === i.id
            ? html`<tr class="log-row"><td colSpan="6"><${LogPanel} id=${i.id} /></td></tr>`
            : null}<//>`;
        })}
      </tbody>
    </table>
  </section>`;
}

// --- installed apps ----------------------------------------------------

// Interfaces the platform auto-binds in launch_instance; surfaced in the
// requires column so the user sees what's prompted vs. filled in.
const AUTO_BIND_INTERFACES = new Set(["llm.chat.v1"]);

function requiresLabel(requires) {
  const entries = Object.entries(requires || {});
  if (entries.length === 0) return html`—`;
  return entries.map(([logical, r], idx) => {
    let text;
    if (r.interface) {
      const auto = AUTO_BIND_INTERFACES.has(r.interface) ? " (auto)" : "";
      text = `${logical}: ${r.interface}${auto}`;
    } else if (r.egress !== undefined) {
      text = `${logical}: egress=${r.egress}`;
    } else {
      text = `${logical}: ?`;
    }
    return html`<${Fragment} key=${logical}>${idx > 0 ? html`<br />` : null}${text}<//>`;
  });
}

export function AppsTab() {
  const app = useApp();
  const me = app.me;
  const { data } = useLoader(() => getJson("/api/apps"), [app.tick]);
  const apps = (data || []).filter((a) => !a.hidden);
  return html`<section>
    <h2>installed apps</h2>
    <p class="status">
      Each row is an installed package. <code>launch</code> creates a new
      instance owned by you with a default title (rename it from the sidebar
      or top bar). The same one-click launch is on each app's <code>+</code>
      in the sidebar.
    </p>
    ${me.is_admin
      ? html`<p>
          <${AsyncButton}
            busy="uploading…"
            title="Install a self-contained image package from a .app.tgz (as produced by download, or a grain backup's bundled package.app.tgz)"
            onClick=${uploadPackage}
          >upload app<//>
        </p>`
      : null}
    <table>
      <thead><tr>
        <th>name</th><th>id</th><th>provides</th><th>requires</th><th></th>
      </tr></thead>
      <tbody>
        ${apps.map(
          (a) => html`<tr key=${a.id}>
            <td><span class="user-cell"><${AppIcon} packageId=${a.id} /> ${a.name || a.app_id}</span></td>
            <td><code class="id">${short(a.id)}</code></td>
            <td>${(a.provides || []).join(", ") || "—"}</td>
            <td>${requiresLabel(a.requires)}</td>
            <td>
              <div class="row-actions">
                <${AsyncButton} busy="launching…" onClick=${() => app.launch(a.id)}>launch<//>
                ${me.is_admin
                  ? html`<button
                      title="Download the installed package as a .app.tgz (round-trips through upload app)"
                      onClick=${() => downloadFile(`/api/apps/${a.id}/download`)}
                    >download</button>`
                  : null}
              </div>
            </td>
          </tr>`,
        )}
      </tbody>
    </table>
  </section>`;
}

// --- capabilities (the membrane) --------------------------------------

export function CapabilitiesTab() {
  const app = useApp();
  const [subtreeRoot, setSubtreeRoot] = useState(null);
  // Names first (for subject/object resolution), then the cap graph.
  const { data, reload } = useLoader(async () => {
    if (!caches.instanceNames.size) await loadInstances();
    // Agents feed the name cache so user/agent subjects resolve.
    await loadAgents().catch(() => {});
    return loadCaps();
  }, [app.tick]);

  let rows = data || [];
  const rootValid = subtreeRoot && caches.capsById.has(subtreeRoot);
  if (rootValid) {
    const set = descendantsOf(subtreeRoot);
    rows = rows.filter((c) => set.has(c.id));
  }
  const rootCap = rootValid ? caches.capsById.get(subtreeRoot) : null;

  return html`<section>
    <h2>capabilities (the membrane)</h2>
    <p class="status">
      Each row is a durable bootstrap grant. Live caretakers are minted per
      session. Sever to revoke; the next call fails with CapabilityRevoked.
      Descendants are severed transitively.
    </p>
    ${rootCap
      ? html`<div class="filter-banner">
          filtering to subtree of <span class="mono"><${Chain} cap=${rootCap} /></span>
          <button onClick=${() => setSubtreeRoot(null)}>show all</button>
        </div>`
      : null}
    <table>
      <thead><tr>
        <th>subject</th><th>→</th><th>object</th><th>grant</th>
        <th>tag chain</th><th>rights</th><th>status</th><th></th>
      </tr></thead>
      <tbody>
        ${(() => {
          // Group rows for legibility: a grain-subject row groups under
          // its app (so a cluster's wiring reads together); a
          // principal-subject row (a user's root/owner caps, shares,
          // an agent's authority) groups under the principal.
          const groupOf = (c) =>
            caches.instanceApps.get(c.subject_id) || nameFor(c.subject_id);
          const sorted = [...rows].sort((a, b) => groupOf(a).localeCompare(groupOf(b)));
          const out = [];
          let lastApp = null;
          for (const c of sorted) {
            const a = groupOf(c);
            if (a !== lastApp) {
              lastApp = a;
              out.push(html`<tr class="cap-group-head" key=${"h:" + a}><td colspan="8">${a}</td></tr>`);
            }
            const hasDescendants = [...caches.capsById.values()].some((x) => x.parent_id === c.id);
            out.push(html`<tr key=${c.id}>
              <td><${Chain} cap=${c} /></td>
              <td>→</td>
              <td>${c.logical === "user-root"
                ? html`<span class="status">(account root)</span>`
                : nameFor(c.object_id)}</td>
              <td>${c.logical ?? html`<span class="status">share</span>`}</td>
              <td>${c.display_tag
                ? html`<span class="tag">${c.display_tag}</span>`
                : html`<span class="status">—</span>`}</td>
              <td>${c.rights_json}</td>
              <td>${c.revoked_at
                ? html`<${Pill} kind="revoked" />`
                : c.severed
                  ? html`<${Pill} kind="revoked">severed<//>`
                  : html`<${Pill} kind="alive" />`}</td>
              <td>
                <div class="row-actions">
                  ${hasDescendants
                    ? html`<button onClick=${() => setSubtreeRoot(c.id)}>subtree</button>`
                    : null}
                  ${c.revoked_at || c.severed
                    ? null
                    : html`<button
                        class="danger"
                        onClick=${async () => {
                          const warn =
                            c.logical === "user-root"
                              ? "Sever this account root? That SUSPENDS the principal: everything they own, and everything delegated beneath it, dies transitively. This cannot be undone."
                              : c.logical === "owner"
                                ? "Sever this ownership? The owner loses the grain, and every share/introduction they chained beneath it dies transitively."
                                : "Sever this capability? Subsequent calls throw CapabilityRevoked. Descendants minted via delegation also stop working.";
                          if (!confirm(warn)) return;
                          const r = await post(`/api/capabilities/${c.id}/sever`);
                          if (!r.ok) alert(r.data.error || "error");
                          reload();
                        }}
                      >sever</button>`}
                </div>
              </td>
            </tr>`);
          }
          return out;
        })()}
      </tbody>
    </table>
  </section>`;
}

// --- audit log ---------------------------------------------------------

export function AuditTab() {
  const app = useApp();
  const { data, reload } = useLoader(async () => {
    // Need caps (attribution chains) and instance names alongside the log.
    const [audit] = await Promise.all([
      getJson("/api/audit?limit=200"),
      loadCaps(),
      caches.instanceNames.size ? Promise.resolve() : loadInstances(),
    ]);
    return audit;
  }, [app.tick]);
  const rows = data || [];
  return html`<section>
    <h2>audit log <button onClick=${reload}>refresh</button></h2>
    <table>
      <thead><tr>
        <th>ts</th><th>attribution chain</th><th>iface</th><th>op</th>
        <th>status</th><th>×</th><th>error</th>
      </tr></thead>
      <tbody>
        ${rows.map((e, idx) => {
          const cap = caches.capsById.get(e.caretaker_id);
          return html`<tr key=${idx}>
            <td class="mono">${e.count > 1 && e.last_ts != null
              ? `${fmtTs(e.ts)} – ${fmtTs(e.last_ts)}`
              : fmtTs(e.ts)}</td>
            <td>${cap
              ? html`<${Chain} cap=${cap} />`
              : html`<span class="chain"><span class="subj">${caches.instanceNames.get(e.subject_id) ?? short(e.subject_id)}</span></span>`}</td>
            <td>${e.interface ?? ""}</td>
            <td>${e.operation}</td>
            <td class=${e.status === "ok" ? "ok" : "err"}>${e.status}</td>
            <td class="mono">${e.count > 1 ? e.count : ""}</td>
            <td class="err">${e.error ?? ""}</td>
          </tr>`;
        })}
      </tbody>
    </table>
  </section>`;
}

// --- share links -------------------------------------------------------

export function ShareLinksTab() {
  const app = useApp();
  const { data, reload } = useLoader(async () => {
    if (caches.capsById.size === 0) await loadCaps();
    if (caches.instanceNames.size === 0) await loadInstances();
    return getJson("/api/share-links");
  }, [app.tick]);
  const rows = data || [];
  return html`<section>
    <h2>share links</h2>
    <p class="status">
      Links you've created. Revoking a link severs the parent capability —
      every redemption descended from it dies transitively, audited as such.
    </p>
    <table>
      <thead><tr>
        <th>chain</th><th>instance</th><th>rights</th><th>uses</th>
        <th>status</th><th>url</th><th></th>
      </tr></thead>
      <tbody>
        ${rows.map((t) => {
          const cap = caches.capsById.get(t.capability_id);
          const url = location.origin + "/shared/" + t.token;
          const uses = t.max_uses != null ? `${t.uses} / ${t.max_uses}` : `${t.uses}`;
          return html`<tr key=${t.token}>
            <td>${cap ? html`<${Chain} cap=${cap} />` : "?"}</td>
            <td>${nameFor(t.instance_id)}</td>
            <td>${t.rights_json}</td>
            <td>${uses}</td>
            <td><${Pill} kind=${t.status === "ok" ? "alive" : "revoked"}>${t.status}<//></td>
            <td><code class="mono" style="font-size:11px">${url}</code></td>
            <td>${t.status === "ok"
              ? html`<button
                  class="danger"
                  onClick=${async () => {
                    if (!confirm("Revoke this link? Every user who redeemed it loses access. (The parent capability is severed; transitive sever takes the redemptions down.)")) return;
                    const r = await del("/api/share-links/" + t.token);
                    if (!r.ok) alert(r.data.error || "error");
                    reload();
                  }}
                >revoke</button>`
              : null}</td>
          </tr>`;
        })}
      </tbody>
    </table>
  </section>`;
}

// --- powerbox: hand caps between grains -------------------------------

export function PowerboxTab() {
  // No auto-refresh dep: this is an interactive form, not a live view.
  const { data } = useLoader(() => getJson("/api/instances"), []);
  const arr = data || [];
  // A grain is a valid target if it can receive caps on either channel:
  // the opaque accept_cap.v1 stash, or a typed `many:` requires slot.
  const targets = arr.filter(
    (i) => (i.provides || []).includes("accept_cap.v1") || (i.slots || []).length > 0,
  );
  const sources = [];
  for (const i of arr) {
    const provides = i.provides || [];
    const ordered = [
      ...provides.filter((p) => p !== "accept_cap.v1"),
      ...provides.filter((p) => p === "accept_cap.v1"),
    ];
    for (const iface of ordered) {
      const rights = (i.provides_rights && i.provides_rights[iface]) || [];
      sources.push({ value: `${i.id}|${iface}`, label: `${i.name} (${short(i.id)}) — ${iface}`, rights });
    }
  }

  const [target, setTarget] = useState("");
  const [source, setSource] = useState("");
  const [label, setLabel] = useState("");
  const [rights, setRights] = useState([]);
  const [slot, setSlot] = useState(""); // "" = tool channel, else slot logical
  const [result, setResult] = useState("");

  // The rights declared by the currently-selected source interface.
  const selectedSource = sources.find((s) => s.value === source);
  const availRights = selectedSource ? selectedSource.rights : [];

  // Destination routes on the selected target for the selected source
  // interface: every `many:` slot whose interface matches and whose
  // required rights the current grant covers, plus the tool channel
  // when the target stashes opaque caps.
  const selectedTarget = targets.find((i) => i.id === target);
  const sourceIface = source ? source.split("|")[1] : "";
  const slotRoutes = ((selectedTarget && selectedTarget.slots) || []).filter(
    (s) => s.interface === sourceIface && (s.rights || []).every((r) => rights.includes(r)),
  );
  const hasToolRoute =
    !!selectedTarget && (selectedTarget.provides || []).includes("accept_cap.v1");

  // Default the selects to the first option once data arrives.
  useEffect(() => {
    if (targets.length && !target) setTarget(targets[0].id);
    if (sources.length && !source) setSource(sources[0].value);
  }, [arr.length]);

  // When the source changes, default to granting all of its rights (the
  // "share everything" default); the user can uncheck to narrow.
  useEffect(() => {
    setRights(selectedSource ? selectedSource.rights.slice() : []);
  }, [source]);

  // Keep the destination valid as target/source/rights change: prefer a
  // matching typed slot, fall back to the tool channel.
  useEffect(() => {
    if (slot && slotRoutes.some((s) => s.logical === slot)) return;
    if (!slot && hasToolRoute) return;
    setSlot(slotRoutes.length ? slotRoutes[0].logical : "");
  }, [target, source, rights.join(","), slotRoutes.length]);

  const toggleRight = (r, on) =>
    setRights(on ? [...rights, r] : rights.filter((x) => x !== r));

  let hint = "";
  if (targets.length === 0 && sources.length === 0) hint = "no acceptCap targets and no offerable sources yet";
  else if (targets.length === 0) hint = "no grains expose accept_cap.v1 yet — install / boot one first";
  else if (sources.length === 0) hint = "no grains advertise an offerable interface";

  async function offer() {
    if (!target || !source) {
      setResult("pick a target and source first");
      return;
    }
    if (!hasToolRoute && !slotRoutes.length) {
      setResult("this target has no channel for that interface — pick another");
      return;
    }
    const [src, iface] = source.split("|");
    setResult("...");
    // Always explicit: a slot logical, or "" for the tool channel —
    // the UI never leans on server-side auto-routing.
    const body = { target, source: src, interface: iface, rights, slot };
    if (label.trim()) body.label = label.trim();
    const r = await fetch("/api/powerbox/offer", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(body),
    });
    if (r.ok) {
      const rdesc = rights.length ? ` [${rights.join(", ")}]` : " [read-only]";
      const dest = slot ? ` into slot \`${slot}\`` : "";
      setResult(`offered ${short(src)}'s ${iface}${rdesc} → ${short(target)}${dest}` + (label.trim() ? ` as "${label.trim()}"` : ""));
      setLabel("");
    } else {
      setResult(`failed: ${await r.text()}`);
    }
  }

  return html`<section>
    <${ConsentRequests} sources=${sources} />
    <h2>powerbox — hand caps between grains</h2>
    <p class="status">
      Pick a target (a grain that advertises <code>accept_cap.v1</code> — e.g.
      a chat grain — or one with an open typed requires slot, like the LLM
      router's <code>providers</code>) and a source (any grain you can use).
      The platform introduces the chosen interface to the target: into a
      typed slot it becomes part of the grain's wiring (a router upstream);
      into the accept channel it's stashed as an opaque cap (the basic-chat
      exposes those as LLM tools on the next message).
    </p>
    <div class="powerbox-form">
      <label>target (the grain that accepts the cap)</label>
      <select value=${target} onChange=${(e) => setTarget(e.target.value)}>
        ${targets.map((i) => html`<option key=${i.id} value=${i.id}>${i.name} (${short(i.id)})</option>`)}
      </select>
      <label>source (the grain whose cap you're handing over)</label>
      <select value=${source} onChange=${(e) => setSource(e.target.value)}>
        ${sources.map((s) => html`<option key=${s.value} value=${s.value}>${s.label}</option>`)}
      </select>
      ${availRights.length
        ? html`<label>rights to grant <span class="status">(this interface's rights — uncheck to narrow)</span></label>
            <div class="powerbox-rights">
              ${availRights.map(
                (r) => html`<label class="checkbox" key=${r}>
                  <input
                    type="checkbox"
                    checked=${rights.includes(r)}
                    onChange=${(e) => toggleRight(r, e.target.checked)} />
                  ${r}
                </label>`,
              )}
            </div>`
        : html`<div class="status">this interface declares no rights — offered as-is</div>`}
      ${slotRoutes.length
        ? html`<label>deliver as <span class="status">(typed binding vs opaque tool)</span></label>
            <div class="powerbox-rights">
              ${slotRoutes.map(
                (s) => html`<label class="checkbox" key=${s.logical}>
                  <input
                    type="radio"
                    name="pb-dest"
                    checked=${slot === s.logical}
                    onChange=${() => setSlot(s.logical)} />
                  bind into <code>${s.logical}</code> (${s.interface})
                </label>`,
              )}
              ${hasToolRoute
                ? html`<label class="checkbox">
                    <input
                      type="radio"
                      name="pb-dest"
                      checked=${slot === ""}
                      onChange=${() => setSlot("")} />
                    add as a tool (accept_cap.v1)
                  </label>`
                : null}
            </div>`
        : null}
      <label>label <span class="status">(optional — appears as the LLM's tool-name prefix)</span></label>
      <input value=${label} onInput=${(e) => setLabel(e.target.value)} placeholder="e.g. lunch plans" />
      <button onClick=${offer}>offer</button>
      <div class="status" style="margin-top:8px">${hint || result}</div>
    </div>
  </section>`;
}

// The consent queue: grains asking for a capability they were never
// wired with (powerbox_request.v1). The owner picks a source grain that
// provides the requested interface and approves — which runs the exact
// same offer as the manual form below — or denies. `sources` is the
// PowerboxTab's already-built list of {value:"id|iface", label, rights}.
function ConsentRequests({ sources }) {
  const [reqs, setReqs] = useState([]);
  const [busy, setBusy] = useState("");
  const [msg, setMsg] = useState("");

  async function reload() {
    try {
      const r = await getJson("/api/powerbox/requests");
      setReqs(r.requests || []);
    } catch {
      /* keep last */
    }
  }
  useEffect(() => {
    reload();
    const es = new EventSource("/api/events");
    es.addEventListener("powerbox", reload);
    return () => es.close();
  }, []);

  if (!reqs.length) return null;

  async function decide(req, sourceValue) {
    setBusy(req.id);
    setMsg("");
    try {
      if (sourceValue === "__deny__") {
        const r = await fetch(`/api/powerbox/requests/${req.id}/deny`, { method: "POST" });
        setMsg(r.ok ? `denied ${req.label}` : `failed: ${await r.text()}`);
      } else {
        const src = sourceValue.split("|")[0];
        const r = await fetch(`/api/powerbox/requests/${req.id}/approve`, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ source: src }),
        });
        setMsg(r.ok ? `approved ${req.label}` : `failed: ${await r.text()}`);
      }
      await reload();
    } finally {
      setBusy("");
    }
  }

  return html`<div class="consent-requests">
    <h2>pending requests (${reqs.length})</h2>
    <p class="status">
      A grain is asking for a capability it wasn't wired with. Pick a grain of
      yours that provides the interface to grant it — that runs the same offer
      as the form below, chained under your own access — or deny.
    </p>
    ${reqs.map((req) => {
      // Sources that actually provide the requested interface.
      const options = sources.filter((s) => s.value.split("|")[1] === req.interface);
      return html`<div class="consent-card" key=${req.id}>
        <div class="consent-head">
          <${AppIcon} instanceId=${req.instanceId} />
          <strong> ${req.instanceName || short(req.instanceId)}</strong>
          wants <code>${req.interface}</code>
          ${req.slot ? html` for slot <code>${req.slot}</code>` : null}
          as <em>${req.label}</em>
        </div>
        ${req.reason ? html`<div class="consent-reason">“${req.reason}”</div>` : null}
        <div class="consent-actions">
          ${options.length
            ? html`<select
                disabled=${busy === req.id}
                onChange=${(e) => e.target.value && decide(req, e.target.value)}>
                <option value="">grant from…</option>
                ${options.map(
                  (s) => html`<option key=${s.value} value=${s.value}>${s.label}</option>`,
                )}
              </select>`
            : html`<span class="status">you own no grain providing ${req.interface}</span>`}
          <button
            class="danger"
            disabled=${busy === req.id}
            onClick=${() => decide(req, "__deny__")}>deny</button>
        </div>
      </div>`;
    })}
    ${msg ? html`<div class="status">${msg}</div>` : null}
  </div>`;
}

// --- agents (service accounts) -----------------------------------------

// An agent's live authority: every unrevoked cap where it is the
// subject, plus its root cap (rendered separately). This is the whole
// point of interior rooting — the list is complete by construction.
function agentAuthority(agentId) {
  return [...caches.capsById.values()].filter(
    (c) => c.subject_id === agentId && !c.revoked_at && c.logical !== "user-root",
  );
}

function AgentRow({ agent, me, instances, onChanged }) {
  const [open, setOpen] = useState(false);
  const [bindTo, setBindTo] = useState("");
  const held = agentAuthority(agent.id);
  const bound = agent.bound || [];
  const ownerLabel = agent.owner_id === me.id ? "you" : nameFor(agent.owner_id);
  // Grains that could embody this agent: accept caps, live, and not
  // already bound to it.
  const boundIds = new Set(bound.map((b) => b.instance_id));
  const candidates = (instances || []).filter(
    (i) => !i.deleted && (i.provides || []).includes("accept_cap.v1") && !boundIds.has(i.id),
  );
  // The agent's face: its owner (or an admin) can set it — agents can't
  // log in, so there's no /api/me path for them. Click the avatar to
  // pick an image; the file input stays hidden.
  const canEditAvatar = me.is_admin || agent.owner_id === me.id;
  const avatarInput = useRef(null);
  async function onPickAgentAvatar(e) {
    const file = e.target.files && e.target.files[0];
    e.target.value = "";
    if (!file) return;
    const r = await uploadAgentAvatar(agent.id, file);
    if (!r.ok) { alert(r.error || "avatar upload failed"); return; }
    onChanged();
  }
  return html`<${Fragment}>
    <tr key=${agent.id}>
      <td><span class="user-cell">
        ${canEditAvatar
          ? html`<button
                class="avatar-btn"
                title="change @${agent.handle}'s avatar…"
                onClick=${() => avatarInput.current && avatarInput.current.click()}
              ><${Avatar} user=${agent} /></button>
              <input
                ref=${avatarInput}
                type="file"
                accept="image/png,image/jpeg,image/webp,image/gif"
                style="display:none"
                onChange=${onPickAgentAvatar}
              />`
          : html`<${Avatar} user=${agent} />`}
        ${" "}${agent.display_name}</span></td>
      <td>@${agent.handle}</td>
      <td>${ownerLabel}</td>
      <td>${bound.length === 0
        ? html`<span class="status">—</span>`
        : bound.map((b, i) => html`<${Fragment} key=${b.instance_id}>${i > 0 ? html`<br />` : null}${nameFor(b.instance_id)}<//>`)}</td>
      <td>${agent.suspended
        ? html`<${Pill} kind="revoked">suspended<//>`
        : html`<${Pill} kind="alive">active<//>`}</td>
      <td>
        <div class="row-actions">
          <button onClick=${() => setOpen(!open)}>
            authority${held.length ? ` (${held.length})` : " (0)"}
          </button>
          ${canEditAvatar && agent.avatar_updated_at
            ? html`<${AsyncButton}
                busy="removing…"
                onClick=${async () => {
                  const r = await removeAgentAvatar(agent.id);
                  if (!r.ok) alert(r.error || "error");
                  onChanged();
                }}
              >remove avatar<//>`
            : null}
          ${agent.suspended
            ? null
            : html`<${AsyncButton}
                class="danger"
                busy="suspending…"
                onClick=${async () => {
                  if (!confirm(`Suspend @${agent.handle}? Its root cap and every capability it holds are severed — everything it can reach, and everything it delegated onward, dies transitively. This cannot be undone.`)) return;
                  const r = await post(`/api/service-accounts/${agent.id}/suspend`);
                  if (!r.ok) alert(r.data.error || "error");
                  onChanged();
                }}
              >suspend<//>`}
        </div>
      </td>
    </tr>
    ${open
      ? html`<tr class="subrow" key=${agent.id + ":auth"}>
          <td colspan="6">
            <label>acts as (bound grains)</label>
            ${bound.length === 0 && !agent.suspended
              ? html`<p class="status">not embodied — bind a grain and it acts as @${agent.handle}: caps shared with the agent are delivered to it, attributed to the agent.</p>`
              : null}
            ${bound.length
              ? html`<table class="inner">
                  <tbody>
                    ${bound.map((b) => html`<tr key=${b.instance_id}>
                      <td>${nameFor(b.instance_id)}</td>
                      <td style="text-align:right">
                        <button
                          class="danger"
                          onClick=${async () => {
                            if (!confirm(`Unbind ${nameFor(b.instance_id)} from @${agent.handle}? Every cap delivered to it through the agent is severed — it keeps only its own bindings.`)) return;
                            const r = await post(`/api/service-accounts/${agent.id}/unbind`, { instanceId: b.instance_id });
                            if (!r.ok) alert(r.data.error || "error");
                            onChanged();
                          }}
                        >unbind</button>
                      </td>
                    </tr>`)}
                  </tbody>
                </table>`
              : null}
            ${!agent.suspended && candidates.length
              ? html`<div class="offer-row">
                  <select value=${bindTo} onChange=${(e) => setBindTo(e.target.value)}>
                    <option value="">bind a grain…</option>
                    ${candidates.map((i) => html`<option key=${i.id} value=${i.id}>${i.name}</option>`)}
                  </select>
                  <${AsyncButton}
                    busy="binding…"
                    onClick=${async () => {
                      if (!bindTo) return;
                      const r = await post(`/api/service-accounts/${agent.id}/bind`, { instanceId: bindTo });
                      if (!r.ok) alert(r.data.error || "error");
                      else if (r.data.errors && r.data.errors.length) alert("bound, but some deliveries failed:\\n" + r.data.errors.join("\\n"));
                      setBindTo("");
                      onChanged();
                    }}
                  >bind<//>
                </div>`
              : null}
            <label>authority (caps the agent holds)</label>
            ${held.length === 0
              ? html`<span class="status">holds nothing yet — share a grain with @${agent.handle} (instances tab → share → to user or agent)</span>`
              : html`<table class="inner">
                  <thead><tr><th>grain</th><th>granted by</th><th>rights</th><th>tag</th><th></th></tr></thead>
                  <tbody>
                    ${held.map((c) => {
                      const parent = c.parent_id ? caches.capsById.get(c.parent_id) : null;
                      return html`<tr key=${c.id}>
                        <td>${nameFor(c.object_id)}</td>
                        <td>${parent ? nameFor(parent.subject_id) : html`<span class="status">—</span>`}</td>
                        <td class="mono">${c.rights_json}</td>
                        <td>${c.display_tag
                          ? html`<span class="tag">${c.display_tag}</span>`
                          : html`<span class="status">—</span>`}</td>
                        <td>
                          <button
                            class="danger"
                            onClick=${async () => {
                              if (!confirm(`Sever @${agent.handle}'s access to ${nameFor(c.object_id)}? Anything it delegated beneath this dies too.`)) return;
                              const r = await post(`/api/capabilities/${c.id}/sever`);
                              if (!r.ok) alert(r.data.error || "error");
                              onChanged();
                            }}
                          >sever</button>
                        </td>
                      </tr>`;
                    })}
                  </tbody>
                </table>`}
          </td>
        </tr>`
      : null}
  <//>`;
}

export function AgentsTab() {
  const app = useApp();
  const me = app.me;
  const { data, reload } = useLoader(async () => {
    const instances = await loadInstances();
    await loadCaps(); // authority lists + "granted by" resolution
    const agents = await loadAgents();
    return { agents, instances };
  }, [app.tick]);
  const rows = data?.agents || [];
  const instances = data?.instances || [];
  const [dialogOpen, setDialogOpen] = useState(false);
  return html`<section>
    <h2>agents <button class="primary" onClick=${() => { app.setPaused(true); setDialogOpen(true); }}>new agent</button></h2>
    <p class="status">
      An agent is a service account: a principal you can share grains with
      by handle, exactly like a person — but it can never log in, and its
      authority is rooted <em>under yours</em>. Bind a grain and it
      <em>acts as</em> the agent: caps shared with the agent are delivered
      to it, and its calls are attributed to the agent. Everything is
      severable one cap at a time; suspending the agent cuts all of it in
      one stroke. Suspending <em>you</em> suspends it too.
    </p>
    ${rows.length === 0
      ? html`<p class="status">no agents yet — create one, then share a grain with it.</p>`
      : html`<table>
          <thead><tr>
            <th>agent</th><th>handle</th><th>owner</th><th>acts as</th><th>status</th><th></th>
          </tr></thead>
          <tbody>
            ${rows.map((a) => html`<${AgentRow} key=${a.id} agent=${a} me=${me} instances=${instances} onChanged=${reload} />`)}
          </tbody>
        </table>`}
    <${NewAgentDialog}
      open=${dialogOpen}
      onClose=${() => { app.setPaused(false); setDialogOpen(false); }}
      onCreated=${reload}
    />
  </section>`;
}

function NewAgentDialog({ open, onClose, onCreated }) {
  const ref = useDialog(open);
  const [handle, setHandle] = useState("");
  const [display, setDisplay] = useState("");

  useEffect(() => {
    if (open) {
      setHandle("");
      setDisplay("");
    }
  }, [open]);

  async function create() {
    const r = await post("/api/service-accounts", {
      handle,
      displayName: display || undefined,
    });
    if (!r.ok) {
      alert(r.data.error || "error");
      return;
    }
    onClose();
    onCreated && onCreated();
  }

  return html`<dialog ref=${ref} onClose=${onClose}><div class="body">
    <h3>create agent</h3>
    <p class="status">
      No password — agents can't log in. They act only through
      capabilities you (or others) share with them, all visible and
      severable from the agents tab.
    </p>
    <label>handle (lowercase, 2-32 chars)</label>
    <input pattern="[-a-z0-9_]{2,32}" value=${handle} onInput=${(e) => setHandle(e.target.value)} placeholder="research-agent" />
    <label>display name (optional, defaults to handle)</label>
    <input value=${display} onInput=${(e) => setDisplay(e.target.value)} placeholder="Research Agent" />
    <div class="row">
      <button onClick=${onClose}>cancel</button>
      <button class="primary" onClick=${create}>create</button>
    </div>
  </div></dialog>`;
}

// --- users (admin) -----------------------------------------------------

export function UsersTab() {
  const app = useApp();
  const { data, reload } = useLoader(() => loadUsers(), [app.tick]);
  const rows = data || [];
  const [dialogOpen, setDialogOpen] = useState(false);
  return html`<section>
    <h2>users <button class="primary" onClick=${() => setDialogOpen(true)}>new user</button></h2>
    <p class="status">
      Every principal — humans and agent service accounts alike. Agents
      are managed (created, inspected, suspended) from the agents tab.
    </p>
    <table>
      <thead><tr>
        <th>user</th><th>handle</th><th>kind</th><th>id</th><th>created</th>
      </tr></thead>
      <tbody>
        ${rows.map(
          (u) => html`<tr key=${u.id}>
            <td><span class="user-cell"><${Avatar} user=${u} /> ${u.display_name}</span></td>
            <td>${u.handle}</td>
            <td>
              ${u.kind === "agent" ? html`<${Pill} kind="agent" />` : null}
              ${u.is_admin ? html`<${Pill} kind="admin" />` : null}
              ${u.is_anonymous ? html`<${Pill} kind="shared">anon<//>` : null}
            </td>
            <td><code class="id">${short(u.id)}</code></td>
            <td class="mono">${fmtTs(u.created_at)}</td>
          </tr>`,
        )}
      </tbody>
    </table>
    <${NewUserDialog} open=${dialogOpen} onClose=${() => setDialogOpen(false)} onCreated=${reload} />
  </section>`;
}

// --- isolation tiers (admin: the host-kernel sandbox whitelist) -------

export function IsolationTab() {
  const app = useApp();
  const { data, reload } = useLoader(() => getJson("/api/admin/isolation"), [app.tick]);
  const defaultIso = data?.defaultIsolation ?? "gvisor";
  const count = data?.privilegedCount ?? 0;
  const pkgs = data?.packages || [];

  // The effective launcher for a package: an explicit grant wins; else the
  // server default (gVisor unless the host-kernel opt-out is set). Every
  // package is one OCI image, so packaging no longer affects this.
  const effective = (p) => p.grantedTier || defaultIso;

  async function grant(p, tier) {
    if (!p.contentDigest) {
      alert("package has no content digest yet (reinstall to compute one)");
      return;
    }
    const reason = prompt(`Reason for granting '${tier}' to ${p.name}?`, "");
    if (reason === null) return;
    const r = await post("/api/admin/isolation/grant", {
      contentDigest: p.contentDigest,
      tier,
      reason,
    });
    if (!r.ok) alert(r.data.error || "grant failed");
    reload();
  }
  async function revoke(p) {
    const r = await post("/api/admin/isolation/revoke", { contentDigest: p.contentDigest });
    if (!r.ok) alert(r.data.error || "revoke failed");
    reload();
  }

  return html`<section>
    <h2>isolation tiers</h2>
    <p class="status">
      Default sandbox: <code>${defaultIso}</code>${
        defaultIso === "gvisor"
          ? ""
          : " (gVisor disabled — unset DARUDE_DEFAULT_ISOLATION to restore it)"
      }. ${count} package${count === 1 ? "" : "s"} granted a privileged
      (host-kernel) tier. Grants key on a package's content digest, so an
      update re-requires approval. See docs/isolation-tiers.md.
    </p>
    <table>
      <thead><tr>
        <th>app</th><th>digest</th><th>effective tier</th><th>grant</th>
      </tr></thead>
      <tbody>
        ${pkgs.map(
          (p) => html`<tr key=${p.packageId}>
            <td>${p.name}</td>
            <td><code class="id">${p.contentDigest ? p.contentDigest.replace(/^sha256:/, "").slice(0, 10) : "—"}</code></td>
            <td>${
              p.grantedTier
                ? html`<${Pill} kind="admin" /> ${p.grantedTier}`
                : effective(p)
            }</td>
            <td>
              ${
                p.grantedTier
                  ? html`<button onClick=${() => revoke(p)}>revoke</button>`
                  : html`<button onClick=${() => grant(p, "host-kernel")}>grant host-kernel</button>`
              }
            </td>
          </tr>`,
        )}
      </tbody>
    </table>
  </section>`;
}

// --- egress (owner-scoped: modes, the domain ledger; admin: LAN grants) --

export function EgressTab() {
  const app = useApp();
  const isAdmin = !!app.me?.is_admin;
  // Owner-scoped: the API returns only the caller's grains (all of
  // them for an admin), so the same tab serves both.
  const { data, reload } = useLoader(() => getJson("/api/egress"), [app.tick]);
  const grants = data?.grants || [];
  const instances = data?.instances || [];
  const domains = data?.domains || [];
  const providers = data?.providers || [];
  const [instanceId, setInstanceId] = useState("");
  const [host, setHost] = useState("");
  const [blockInstanceId, setBlockInstanceId] = useState("");
  const [blockHost, setBlockHost] = useState("");

  async function grant() {
    if (!instanceId || !host.trim()) {
      alert("pick an instance and enter a private IP");
      return;
    }
    const reason = prompt(`Reason for letting this grain reach ${host.trim()}?`, "");
    if (reason === null) return;
    const r = await post("/api/admin/egress/grant", {
      instanceId,
      host: host.trim(),
      reason,
    });
    if (!r.ok) alert(r.data.error || "grant failed");
    else setHost("");
    reload();
  }
  async function revoke(g) {
    const r = await post("/api/admin/egress/revoke", {
      instanceId: g.instanceId,
      host: g.host,
    });
    if (!r.ok) alert(r.data.error || "revoke failed");
    reload();
  }
  async function setBlocked(d, blocked) {
    const r = await post(`/api/egress/${blocked ? "block" : "unblock"}`, {
      instanceId: d.instanceId,
      host: d.host,
    });
    if (!r.ok) alert(r.data.error || `${blocked ? "block" : "unblock"} failed`);
    reload();
  }
  async function blockNew() {
    if (!blockInstanceId || !blockHost.trim()) {
      alert("pick a grain and enter a host (exact, IP, or *.wildcard)");
      return;
    }
    const r = await post("/api/egress/block", {
      instanceId: blockInstanceId,
      host: blockHost.trim(),
    });
    if (!r.ok) alert(r.data.error || "block failed");
    else setBlockHost("");
    reload();
  }
  async function approve(d) {
    const r = await post("/api/egress/approve", {
      instanceId: d.instanceId,
      host: d.host,
    });
    if (!r.ok) alert(r.data.error || "approve failed");
    reload();
  }
  async function setMode(i, mode) {
    const r = await post("/api/egress/mode", { instanceId: i.instanceId, mode });
    if (!r.ok) alert(r.data.error || "mode change failed");
    reload();
  }
  // Scope edits. A blank box means "any host" (null); otherwise the
  // lines become the host list. Empty-but-not-blank ("[]") is a legal
  // scope that reaches nothing, which is how you park a grain without
  // severing its capability.
  function parseScope(text) {
    const t = (text ?? "").trim();
    if (t === "*" || t === "") return null; // any
    return t.split(/[\s,]+/).filter(Boolean);
  }
  function scopeText(scope) {
    return scope === null || scope === undefined ? "*" : scope.join("\n");
  }
  async function editScope(i) {
    const next = prompt(
      `Hosts ${i.name} may reach — one per line.\n` +
        `"*" means any host. Patterns like *.example.com are allowed.\n` +
        `Bounded by your own egress scope; you cannot grant more than you hold.`,
      scopeText(i.scope),
    );
    if (next === null) return;
    const r = await post("/api/egress/scope", {
      instanceId: i.instanceId,
      hosts: parseScope(next),
    });
    if (!r.ok) alert(r.data.error || "scope change failed");
    reload();
  }
  async function editRootScope() {
    const next = prompt(
      "Hosts ANY of your grains may reach — one per line.\n" +
        '"*" means any host. This is the ceiling: narrowing it narrows\n' +
        "every grain you own at once, on their next connection.",
      scopeText(data?.rootScope ?? null),
    );
    if (next === null) return;
    const r = await post("/api/egress/root-scope", { hosts: parseScope(next) });
    if (!r.ok) alert(r.data.error || "scope change failed");
    reload();
  }
  // Route a grain's egress through a provider grain, or "" for direct
  // platform egress. Either change restarts the consumer.
  async function setRoute(consumerId, providerId) {
    const r = providerId
      ? await post("/api/egress/route", { consumerId, providerId })
      : await post("/api/egress/route/clear", { consumerId });
    if (!r.ok) alert(r.data.error || "route change failed");
    reload();
  }

  // The LAN whitelist is the one admin-only power on this tab: owning
  // a grain must not become a path onto the LAN, so owners see grants
  // touching their grains (transparency) but only admins grant/revoke.
  const privateEgress =
    !isAdmin && grants.length === 0
      ? null
      : html`<h2>private egress</h2>
          <p class="status">
            The egress proxy refuses LAN/private targets no matter what an
            app's manifest allowlists — installing an app must never open the
            LAN. A grant here authorizes ONE grain to reach ONE private IP
            literal (a Home Assistant box, a NAS); only an admin can grant or
            revoke. Checked per connection: revoking cuts the next
            connection, no restart. See docs/private-egress.md.
          </p>
          ${isAdmin
            ? html`<div class="row">
                <select value=${instanceId} onChange=${(e) => setInstanceId(e.target.value)}>
                  <option value="">— egress-capable grain —</option>
                  ${instances.map(
                    (i) => html`<option key=${i.instanceId} value=${i.instanceId}>
                      ${i.name} (${i.appId})
                    </option>`,
                  )}
                </select>
                <input
                  placeholder="192.168.1.10"
                  value=${host}
                  onInput=${(e) => setHost(e.target.value)}
                />
                <button onClick=${grant}>grant</button>
              </div>`
            : null}
          <table>
            <thead><tr>
              <th>grain</th><th>host</th><th>reason</th><th>granted by</th><th></th>
            </tr></thead>
            <tbody>
              ${grants.length === 0
                ? html`<tr><td colspan="5" class="status">no private-egress grants — the LAN is shut</td></tr>`
                : grants.map(
                    (g) => html`<tr key=${g.id}>
                      <td>${g.instanceName || html`<code class="id">${g.instanceId.slice(0, 8)}</code>`}</td>
                      <td><code>${g.host}</code></td>
                      <td>${g.reason || "—"}</td>
                      <td><code class="id">${(g.grantedBy || "").slice(0, 8)}</code></td>
                      <td>${isAdmin ? html`<button onClick=${() => revoke(g)}>revoke</button>` : null}</td>
                    </tr>`,
                  )}
            </tbody>
          </table>`;

  return html`<section>
    ${privateEgress}

    <h2>egress scope</h2>
    <p class="status">
      A grain's egress is a <em>capability</em> (docs/egress-caps.md): a
      host scope, attenuated under your own egress root, severable from
      the capabilities tab like anything else. Its manifest only seeds
      the scope the first time the grain starts — after that this is the
      whole story, so a grain with no capability has no egress at all.
      Edits apply to the grain's next connection, no restart.
    </p>
    <table>
      <thead><tr><th>scope</th><th>hosts</th><th></th></tr></thead>
      <tbody>
        <tr>
          <td><strong>everything you own</strong></td>
          <td>
            ${data?.rootScope == null
              ? html`<span class="status">any host</span>`
              : data.rootScope.length === 0
                ? html`<${Pill} kind="admin">nothing<//>`
                : data.rootScope.join(", ")}
          </td>
          <td><button onClick=${editRootScope}>edit ceiling…</button></td>
        </tr>
        ${instances.map(
          (i) => html`<tr key=${i.instanceId}>
            <td>${i.name} (${i.appId})</td>
            <td>
              ${!i.hasCap
                ? html`<${Pill} kind="admin">no capability — no egress<//>`
                : i.scope == null
                  ? html`<span class="status">any host</span>`
                  : i.scope.length === 0
                    ? html`<${Pill} kind="admin">nothing<//>`
                    : i.scope.join(", ")}
            </td>
            <td>
              <button onClick=${() => editScope(i)}>
                ${i.hasCap ? "edit…" : "grant…"}
              </button>
            </td>
          </tr>`,
        )}
        ${instances.length === 0
          ? html`<tr><td colspan="3" class="status">no egress-capable grains you manage</td></tr>`
          : null}
      </tbody>
    </table>

    <h2>egress mode</h2>
    <p class="status">
      Your grains' egress, your call. auto: a grain's first contact with
      a host approves itself — the ledger below is the audit of those
      auto-approvals. prompt: a new host (one the app's manifest doesn't
      already allowlist) is refused until you approve it — a pending
      card appears on the instances tab (and a push, if subscribed).
      all: everything the policy permits proceeds with no per-host
      record — for swarm-heavy grains (torrents, P2P) whose peer lists
      would drown the ledger; blocks still cut, and denied attempts are
      still recorded. Applies to the grain's next connection.
    </p>
    <table>
      <thead><tr><th>grain</th><th>mode</th><th></th></tr></thead>
      <tbody>
        ${instances.length === 0
          ? html`<tr><td colspan="3" class="status">no egress-capable grains you manage</td></tr>`
          : instances.map(
              (i) => html`<tr key=${i.instanceId}>
                <td>${i.name} (${i.appId})</td>
                <td><${Pill} kind=${i.mode === "prompt" ? "admin" : i.mode === "all" ? "agent" : "alive"}>${i.mode}<//></td>
                <td>
                  <select value=${i.mode} onChange=${(e) => setMode(i, e.target.value)}>
                    <option value="auto">auto</option>
                    <option value="prompt">prompt</option>
                    <option value="all">all (no per-host log)</option>
                  </select>
                </td>
              </tr>`,
            )}
      </tbody>
    </table>

    <h2>egress routing</h2>
    <p class="status">
      Point a grain's egress through another grain that <em>provides</em>
      egress (a filter, a tailnet node, a VPN gateway). The consumer then
      reaches only what the provider allows, through the provider's own
      egress — attenuated, severable egress with no manifest change.
      Direct = the platform's forward proxy. Changing a route restarts the
      grain. See docs/egress-providers.md.
    </p>
    ${providers.length === 0
      ? html`<p class="status">
          no egress-provider grains — install one (e.g. <code>egress-filter</code>)
          and it appears here as a target.
        </p>`
      : html`<table>
          <thead><tr><th>grain</th><th>routed through</th></tr></thead>
          <tbody>
            ${instances.length === 0
              ? html`<tr><td colspan="2" class="status">no egress-capable grains you manage</td></tr>`
              : instances.map(
                  (i) => html`<tr key=${i.instanceId}>
                    <td>${i.name} (${i.appId})</td>
                    <td>
                      <select
                        value=${i.route || ""}
                        onChange=${(e) => setRoute(i.instanceId, e.target.value)}
                      >
                        <option value="">— direct (platform proxy) —</option>
                        ${providers
                          .filter((p) => p.instanceId !== i.instanceId)
                          .map(
                            (p) => html`<option key=${p.instanceId} value=${p.instanceId}>
                              ${p.name} (${p.appId})
                            </option>`,
                          )}
                      </select>
                    </td>
                  </tr>`,
                )}
          </tbody>
        </table>`}

    <h2>domains contacted</h2>
    <p class="status">
      Every host your grains have asked the egress proxy for — the
      approval column shows who let it through (auto, the app's
      manifest, an admin grant, or a user). Block an entry to cut that
      grain off that host on its next connection; blocks and approvals
      can also be added pre-emptively (exact host, IP literal, or
      *.wildcard).
    </p>
    <div class="row">
      <select value=${blockInstanceId} onChange=${(e) => setBlockInstanceId(e.target.value)}>
        <option value="">— egress-capable grain —</option>
        ${instances.map(
          (i) => html`<option key=${i.instanceId} value=${i.instanceId}>
            ${i.name} (${i.appId})
          </option>`,
        )}
      </select>
      <input
        placeholder="tracker.example or *.ads.example"
        value=${blockHost}
        onInput=${(e) => setBlockHost(e.target.value)}
      />
      <button onClick=${blockNew}>block</button>
    </div>
    <table>
      <thead><tr>
        <th>grain</th><th>host</th><th>ok</th><th>denied</th><th>approval</th><th>last seen</th><th></th>
      </tr></thead>
      <tbody>
        ${domains.length === 0
          ? html`<tr><td colspan="7" class="status">no egress contacts recorded yet</td></tr>`
          : domains.map(
              (d) => html`<tr key=${d.instanceId + "|" + d.host}>
                <td>${d.instanceName || html`<code class="id">${d.instanceId.slice(0, 8)}</code>`}</td>
                <td><code>${d.host}</code></td>
                <td>${d.okCount}</td>
                <td>${d.deniedCount}</td>
                <td>
                  ${d.blocked
                    ? html`<${Pill} kind="revoked">blocked<//>`
                    : d.pending
                      ? html`<${Pill} kind="admin">pending<//>`
                      : d.approved
                        ? ["auto", "manifest", "admin-grant"].includes(d.approvedBy)
                          ? d.approvedBy
                          : nameFor(d.approvedBy)
                        : "—"}
                </td>
                <td>${fmtTs(d.lastSeen)}</td>
                <td>
                  <div class="row-actions">
                    ${!d.blocked && !d.approved
                      ? html`<button onClick=${() => approve(d)}>approve</button>`
                      : null}
                    <button onClick=${() => setBlocked(d, !d.blocked)}>
                      ${d.blocked ? "unblock" : "block"}
                    </button>
                  </div>
                </td>
              </tr>`,
            )}
      </tbody>
    </table>
  </section>`;
}

// --- dialogs -----------------------------------------------------------

// Drive a native <dialog> from a boolean `open` prop. Returns the ref to
// attach. Syncs the parent via onClose when dismissed (Esc / close()).
function useDialog(open) {
  const ref = useRef(null);
  useEffect(() => {
    const d = ref.current;
    if (!d) return;
    if (open && !d.open) d.showModal();
    else if (!open && d.open) d.close();
  }, [open]);
  return ref;
}

// The grain sharing panel: quick share forms plus the live state of
// everything already shared to or wired through this grain — who has
// access (direct shares + links), what the grain holds, and what's
// been offered out of it — each row severable in place. Opened from
// the top bar and the instances tab.
export function ShareDialog({ open, instanceId, instanceName, roles = [], onClose, onShared }) {
  const ref = useDialog(open);
  const [tab, setTab] = useState("user"); // user | link | access | connections
  const [handle, setHandle] = useState("");
  const [tag, setTag] = useState("");
  // Selected roles (name -> bool). The options are the grain's own declared
  // roles (manifest `permissions:`), so each app owns its vocabulary.
  const [sel, setSel] = useState({});
  const [anon, setAnon] = useState(false);
  const [signup, setSignup] = useState(false);
  const [maxUses, setMaxUses] = useState(0);
  const [ttl, setTtl] = useState(0);
  const [linkUrl, setLinkUrl] = useState("");
  const [shareMsg, setShareMsg] = useState("");
  // access + connections data
  const [panel, setPanel] = useState({ caps: [], instances: [], links: [], agents: [] });
  // quick-offer state (connections tab)
  const [offerTarget, setOfferTarget] = useState("");
  const [offerSource, setOfferSource] = useState("");
  const [offerMsg, setOfferMsg] = useState("");

  async function refreshPanel() {
    const [caps, instances, links, agents] = await Promise.all([
      loadCaps().catch(() => []),
      loadInstances().catch(() => []),
      getJson("/api/share-links").catch(() => []),
      loadAgents().catch(() => []),
    ]);
    setPanel({ caps, instances, links, agents: agents.filter((a) => !a.suspended) });
  }

  // Reset the form and load the live sharing state each time the
  // dialog opens.
  useEffect(() => {
    if (open) {
      setTab("user");
      setHandle("");
      setTag("");
      // Default to the first declared role (apps should list roles
      // least-privileged first, e.g. forgejo [owner, read, write]).
      setSel(roles.length ? { [roles[0]]: true } : {});
      setAnon(false);
      setSignup(false);
      setMaxUses(0);
      setTtl(0);
      setLinkUrl("");
      setShareMsg("");
      setOfferTarget("");
      setOfferSource("");
      setOfferMsg("");
      refreshPanel();
    }
  }, [open, instanceId]);

  function changed() {
    refreshPanel();
    onShared && onShared();
  }

  async function sever(capId, msg) {
    if (!confirm(msg)) return;
    const r = await post(`/api/capabilities/${capId}/sever`);
    if (!r.ok) alert(r.data.error || "error");
    changed();
  }

  async function submitShare() {
    const permissions = roles.filter((r) => sel[r]);
    if (tab === "user") {
      const r = await post(`/api/instances/${instanceId}/share`, {
        handle,
        permissions,
        tag: tag || undefined,
      });
      if (!r.ok) {
        alert(r.data.error || "error");
        return;
      }
      setShareMsg(`shared with @${handle}`);
      setHandle("");
      changed();
    } else {
      const r = await post(`/api/instances/${instanceId}/share-link`, {
        permissions,
        tag: tag || undefined,
        maxUses: maxUses > 0 ? Number(maxUses) : undefined,
        expiresInMs: ttl > 0 ? Number(ttl) * 3600 * 1000 : undefined,
        allowAnonymous: anon,
        allowSignup: signup,
      });
      if (!r.ok) {
        alert(r.data.error || "error");
        return;
      }
      setLinkUrl(location.origin + r.data.url);
      changed();
    }
  }

  // --- derivations over the loaded cap graph ---------------------------
  const isGrain = (id) => caches.instanceNames.has(id);
  const linkCapIds = new Set(panel.links.map((l) => l.capability_id));
  // Principals with access: caps on this instance whose subject is a
  // user/agent. Link token caps render under their link instead.
  const accessCaps = panel.caps.filter(
    (c) =>
      c.object_id === instanceId &&
      !isGrain(c.subject_id) &&
      c.logical !== "user-root" &&
      !linkCapIds.has(c.id),
  );
  const myLinks = panel.links.filter((l) => l.instance_id === instanceId);
  // Grain connections: caps this grain holds (bindings, received
  // offers), and caps other grains hold on this one.
  const held = panel.caps.filter((c) => c.subject_id === instanceId);
  const offeredOut = panel.caps.filter(
    (c) => c.object_id === instanceId && isGrain(c.subject_id),
  );

  const meGrain = panel.instances.find((i) => i.id === instanceId);
  const offerable = (meGrain?.provides || []).some((p) => p !== "accept_cap.v1");
  const accepts = (meGrain?.provides || []).includes("accept_cap.v1");
  const offerTargets = panel.instances.filter(
    (i) => !i.deleted && i.id !== instanceId && (i.provides || []).includes("accept_cap.v1"),
  );
  const offerSources = panel.instances.filter(
    (i) => !i.deleted && i.id !== instanceId && (i.provides || []).some((p) => p !== "accept_cap.v1"),
  );

  async function quickOffer(target, source) {
    setOfferMsg("…");
    const r = await post("/api/powerbox/offer", { target, source });
    if (r.ok) {
      setOfferMsg("offered ✓");
      changed();
    } else {
      setOfferMsg(`failed: ${r.data.error || r.status}`);
    }
  }

  const aliveCount = (arr) => arr.filter((c) => !c.revoked_at).length;
  const liveLinks = myLinks.filter((l) => l.status === "ok").length;
  const statusPill = (revoked) =>
    revoked ? html`<${Pill} kind="revoked" />` : html`<${Pill} kind="alive" />`;

  return html`<dialog ref=${ref} class="wide" onClose=${onClose}><div class="body">
    <h3>share — ${instanceName}</h3>
    <div class="tabs">
      <button class=${"tab-btn" + (tab === "user" ? " active" : "")} onClick=${() => setTab("user")}>to user or agent</button>
      <button class=${"tab-btn" + (tab === "link" ? " active" : "")} onClick=${() => setTab("link")}>by URL</button>
      <button class=${"tab-btn" + (tab === "access" ? " active" : "")} onClick=${() => setTab("access")}>access (${aliveCount(accessCaps) + liveLinks})</button>
      <button class=${"tab-btn" + (tab === "connections" ? " active" : "")} onClick=${() => setTab("connections")}>connections (${aliveCount(held) + aliveCount(offeredOut)})</button>
    </div>

    ${tab === "user"
      ? html`<div>
          <label>handle to share with (a person or one of your agents)</label>
          <input pattern="[-a-z0-9_]{2,32}" value=${handle} onInput=${(e) => setHandle(e.target.value)} />
          ${panel.agents.length
            ? html`<div class="chip-row">
                <span class="status">my agents:</span>
                ${panel.agents.map(
                  (a) => html`<button
                    key=${a.id}
                    class=${"chip" + (handle === a.handle ? " active" : "")}
                    onClick=${() => setHandle(a.handle)}
                  >@${a.handle}</button>`,
                )}
              </div>`
            : null}
        </div>`
      : null}
    ${tab === "link"
      ? html`<div>
          <p class="status">Anyone with the URL gets access according to the options below. Revoke any time from the access tab; the URL — and every redemption beneath it — dies instantly.</p>
          <div class="perm-row">
            <label><input type="checkbox" checked=${anon} onChange=${(e) => setAnon(e.target.checked)} /> allow anonymous (logged-out viewers get an ephemeral session)</label>
          </div>
          <div class="perm-row">
            <label><input type="checkbox" checked=${signup} onChange=${(e) => setSignup(e.target.checked)} /> allow signup (logged-out viewers can create an account on this link)</label>
          </div>
          <label>max uses (optional, 0 = unlimited)</label>
          <input type="number" min="0" value=${maxUses} onInput=${(e) => setMaxUses(e.target.value)} />
          <label>expires in hours (optional, 0 = never)</label>
          <input type="number" min="0" value=${ttl} onInput=${(e) => setTtl(e.target.value)} />
        </div>`
      : null}

    ${tab === "user" || tab === "link"
      ? html`<${Fragment}>
          <label>permissions</label>
          <div class="perm-row">
            ${roles.length
              ? roles.map(
                  (r) => html`<label
                    ><input
                      type="checkbox"
                      checked=${!!sel[r]}
                      onChange=${(e) => setSel((s) => ({ ...s, [r]: e.target.checked }))}
                    />
                    ${r}</label
                  >`,
                )
              : html`<span class="status">this grain declares no shareable roles</span>`}
          </div>
          <label>tag (optional) — labels this delegation in the audit log and tag chains, e.g. "review", "automation"</label>
          <input value=${tag} onInput=${(e) => setTag(e.target.value)} placeholder="review" />
          ${linkUrl && tab === "link"
            ? html`<div>
                <label>link (copy and send)</label>
                <input readonly value=${linkUrl} onClick=${(e) => e.target.select()} />
              </div>`
            : null}
          ${shareMsg && tab === "user" ? html`<div class="status" style="margin-top:8px">${shareMsg}</div>` : null}
          <div class="row">
            <button onClick=${onClose}>close</button>
            <button class="primary" onClick=${submitShare}>${tab === "link" ? "create link" : "share"}</button>
          </div>
        <//>`
      : null}

    ${tab === "access"
      ? html`<div>
          <label>people & agents</label>
          ${accessCaps.length === 0
            ? html`<p class="status">no direct shares yet.</p>`
            : html`<table class="inner">
                <thead><tr><th>who</th><th>via</th><th>rights</th><th>tag</th><th>status</th><th></th></tr></thead>
                <tbody>
                  ${accessCaps.map((c) => {
                    const isOwner = c.logical === "owner";
                    const parent = c.parent_id ? caches.capsById.get(c.parent_id) : null;
                    return html`<tr key=${c.id}>
                      <td>${nameFor(c.subject_id)}${caches.agents.has(c.subject_id) ? html` <${Pill} kind="agent" />` : ""}</td>
                      <td>${isOwner
                        ? html`<${Pill} kind="owner" />`
                        : html`<span class="status">shared by ${parent ? nameFor(parent.subject_id) : "?"}</span>`}</td>
                      <td class="mono">${c.rights_json}</td>
                      <td>${c.display_tag ? html`<span class="tag">${c.display_tag}</span>` : html`<span class="status">—</span>`}</td>
                      <td>${statusPill(c.revoked_at)}</td>
                      <td>${c.revoked_at
                        ? null
                        : html`<button
                            class="danger"
                            onClick=${() =>
                              sever(
                                c.id,
                                isOwner
                                  ? `Sever ${nameFor(c.subject_id)}'s OWNERSHIP of ${instanceName}? Everything they delegated beneath it dies transitively.`
                                  : `Revoke ${nameFor(c.subject_id)}'s access to ${instanceName}? Anything they passed on beneath it dies too.`,
                              )}
                          >sever</button>`}</td>
                    </tr>`;
                  })}
                </tbody>
              </table>`}
          <label>share links</label>
          ${myLinks.length === 0
            ? html`<p class="status">no links for this grain. create one from the "by URL" tab.</p>`
            : html`<table class="inner">
                <thead><tr><th>link</th><th>rights</th><th>uses</th><th>status</th><th></th></tr></thead>
                <tbody>
                  ${myLinks.map((l) => html`<tr key=${l.token}>
                    <td><code class="mono" style="font-size:11px">/shared/${l.token.slice(0, 10)}…</code>
                      <button onClick=${() => navigator.clipboard && navigator.clipboard.writeText(location.origin + "/shared/" + l.token)}>copy</button></td>
                    <td class="mono">${l.rights_json}</td>
                    <td class="mono">${l.max_uses != null ? `${l.uses} / ${l.max_uses}` : l.uses}</td>
                    <td><${Pill} kind=${l.status === "ok" ? "alive" : "revoked"}>${l.status}<//></td>
                    <td>${l.status === "ok"
                      ? html`<button
                          class="danger"
                          onClick=${async () => {
                            if (!confirm("Revoke this link? Every redemption beneath it dies transitively.")) return;
                            const r = await del("/api/share-links/" + l.token);
                            if (!r.ok) alert(r.data.error || "error");
                            changed();
                          }}
                        >revoke</button>`
                      : null}</td>
                  </tr>`)}
                </tbody>
              </table>`}
        </div>`
      : null}

    ${tab === "connections"
      ? html`<div>
          <label>this grain holds (bindings + received offers)</label>
          ${held.length === 0
            ? html`<p class="status">holds no capabilities.</p>`
            : html`<table class="inner">
                <thead><tr><th>cap on</th><th>as</th><th>rights</th><th>status</th><th></th></tr></thead>
                <tbody>
                  ${held.map((c) => html`<tr key=${c.id}>
                    <td>${nameFor(c.object_id)}</td>
                    <td>${c.logical
                      ? html`<code>${c.logical}</code>`
                      : c.display_tag
                        ? html`<span class="tag">${c.display_tag}</span>`
                        : html`<span class="status">—</span>`}</td>
                    <td class="mono">${c.rights_json}</td>
                    <td>${statusPill(c.revoked_at)}</td>
                    <td>${c.revoked_at
                      ? null
                      : html`<button
                          class="danger"
                          onClick=${() => sever(c.id, `Sever ${instanceName}'s cap on ${nameFor(c.object_id)}? The grain's next call on it fails with CapabilityRevoked.`)}
                        >sever</button>`}</td>
                  </tr>`)}
                </tbody>
              </table>`}
          <label>offered out (other grains holding caps on this one)</label>
          ${offeredOut.length === 0
            ? html`<p class="status">no other grain holds a cap on this one.</p>`
            : html`<table class="inner">
                <thead><tr><th>held by</th><th>as</th><th>rights</th><th>status</th><th></th></tr></thead>
                <tbody>
                  ${offeredOut.map((c) => html`<tr key=${c.id}>
                    <td>${nameFor(c.subject_id)}</td>
                    <td>${c.logical
                      ? html`<code>${c.logical}</code>`
                      : c.display_tag
                        ? html`<span class="tag">${c.display_tag}</span>`
                        : html`<span class="status">—</span>`}</td>
                    <td class="mono">${c.rights_json}</td>
                    <td>${statusPill(c.revoked_at)}</td>
                    <td>${c.revoked_at
                      ? null
                      : html`<button
                          class="danger"
                          onClick=${() => sever(c.id, `Cut ${nameFor(c.subject_id)}'s cap on ${instanceName}? Its next call fails with CapabilityRevoked; anything delegated beneath dies too.`)}
                        >sever</button>`}</td>
                  </tr>`)}
                </tbody>
              </table>`}
          ${offerable && offerTargets.length
            ? html`<label>quick offer — hand this grain's interface to another grain</label>
                <div class="offer-row">
                  <select value=${offerTarget} onChange=${(e) => setOfferTarget(e.target.value)}>
                    <option value="">pick a target…</option>
                    ${offerTargets.map((i) => html`<option key=${i.id} value=${i.id}>${i.name}</option>`)}
                  </select>
                  <${AsyncButton} busy="offering…" onClick=${() => offerTarget && quickOffer(offerTarget, instanceId)}>offer<//>
                </div>`
            : null}
          ${accepts && offerSources.length
            ? html`<label>quick offer — hand another grain's interface into this one</label>
                <div class="offer-row">
                  <select value=${offerSource} onChange=${(e) => setOfferSource(e.target.value)}>
                    <option value="">pick a source…</option>
                    ${offerSources.map((i) => html`<option key=${i.id} value=${i.id}>${i.name}</option>`)}
                  </select>
                  <${AsyncButton} busy="offering…" onClick=${() => offerSource && quickOffer(instanceId, offerSource)}>offer<//>
                </div>`
            : null}
          ${offerMsg ? html`<div class="status" style="margin-top:8px">${offerMsg}</div>` : null}
          <p class="status" style="margin-top:8px">
            need to pick an interface or narrow rights? use the powerbox tab.
          </p>
        </div>`
      : null}

    ${tab === "access" || tab === "connections"
      ? html`<div class="row"><button onClick=${onClose}>close</button></div>`
      : null}
  </div></dialog>`;
}

function NewUserDialog({ open, onClose, onCreated }) {
  const ref = useDialog(open);
  const [handle, setHandle] = useState("");
  const [display, setDisplay] = useState("");
  const [pw, setPw] = useState("");
  const [admin, setAdmin] = useState(false);

  useEffect(() => {
    if (open) {
      setHandle("");
      setDisplay("");
      setPw("");
      setAdmin(false);
    }
  }, [open]);

  async function create() {
    const r = await post("/api/users", {
      handle,
      displayName: display,
      password: pw,
      isAdmin: admin,
    });
    if (!r.ok) {
      alert(r.data.error || "error");
      return;
    }
    onClose();
    onCreated && onCreated();
  }

  return html`<dialog ref=${ref} onClose=${onClose}><div class="body">
    <h3>create user</h3>
    <label>handle (lowercase, 2-32 chars)</label>
    <input pattern="[-a-z0-9_]{2,32}" value=${handle} onInput=${(e) => setHandle(e.target.value)} />
    <label>display name</label>
    <input value=${display} onInput=${(e) => setDisplay(e.target.value)} />
    <label>password (min 8)</label>
    <input type="password" value=${pw} onInput=${(e) => setPw(e.target.value)} />
    <div class="perm-row">
      <label><input type="checkbox" checked=${admin} onChange=${(e) => setAdmin(e.target.checked)} /> admin</label>
    </div>
    <div class="row">
      <button onClick=${onClose}>cancel</button>
      <button class="primary" onClick=${create}>create</button>
    </div>
  </div></dialog>`;
}
