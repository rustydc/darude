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
  loadCaps,
  loadUsers,
  loadAgents,
  uploadAgentAvatar,
  removeAgentAvatar,
} from "@app/api.js";
import { Pill, Chain, descendantsOf, useLoader, useModal, AsyncButton, Avatar, AppIcon, Icon, Empty, Search } from "@app/ui.js";
import { useApp } from "@app/ctx.js";

// Pending capability and network requests share the shell's live
// subscriptions. Keep the two decisions and their API payloads distinct.
export function Requests() {
  const { pending, domains, requests, grains, goTab } = useApp();
  const failed = domains.error || requests.error;
  const loading = !domains.data || !requests.data;
  return html`<section>
    ${failed && html`<div class="load-error" role="alert">Some requests couldn’t be loaded.
      <button onClick=${() => { requests.reload(); domains.reload(); }}>Retry</button></div>`}
    ${!failed && !pending && (loading ? html`<p role="status">Checking for requests…</p>` : html`
      <${Empty} icon="check" title="No pending requests">
        New requests for tools and network access will appear here.
        <button onClick=${() => goTab("access/permissions")}>Review permissions</button>
      <//>`)}
    <${ConsentRequests} sources=${offerSources(grains)} />
    <${EgressApprovals} />
  </section>`;
}

// Each card owns its pending/error state, so a slow decision for one
// grain never locks the rest of the inbox or clears another selection.
function useDecision(queue) {
  const { notify } = useApp();
  const [busy, setBusy] = useState("");
  const [error, setError] = useState("");
  async function decide(action, path, body, message) {
    if (busy) return;
    setBusy(action);
    setError("");
    try {
      const r = await post(path, body);
      if (!r.ok) {
        setError(r.data.error || "Couldn’t save this decision. Try again.");
        setBusy("");
      } else {
        // Keep the card locked until the queue drops it.
        notify(message);
      }
    } catch {
      setError("Couldn’t confirm the decision. Check the request before retrying.");
      setBusy("");
    }
    queue.reload();
  }
  return { busy, error, decide };
}

function EgressApprovals() {
  const { domains } = useApp();
  const pending = domains.data?.pending || [];
  if (!pending.length) return null;
  return html`<div class="consent-requests">
    <h2>Network requests</h2>
    <p class="status">Decisions take effect on the next connection. You can change them in Network.</p>
    ${pending.map(p => html`<${NetworkRequest} key=${p.instanceId + "|" + p.host} request=${p} />`)}
  </div>`;
}

function NetworkRequest({ request }) {
  const { domains } = useApp();
  const { busy, error, decide } = useDecision(domains);
  const { instanceId, instanceName, host } = request;
  const name = instanceName || short(instanceId);
  const resolve = allow => decide(allow ? "allow" : "block",
    allow ? "/api/egress/approve" : "/api/egress/block", { instanceId, host },
    `${allow ? "Allowed" : "Blocked"} ${host} for ${name}.`);
  return html`<article class="consent-card">
    <div class="consent-head">
      <${AppIcon} instanceId=${instanceId} size=${32} />
      <div><strong>${name}</strong> wants to reach <code>${host}</code></div>
    </div>
    <div class="consent-actions">
      <button disabled=${!!busy} onClick=${() => resolve(true)} class="primary">
        ${busy === "allow" ? "Allowing…" : "Allow"}</button>
      <button disabled=${!!busy} onClick=${() => resolve(false)}>
        ${busy === "block" ? "Blocking…" : "Block"}</button>
    </div>
    ${error && html`<p class="err" role="alert">${error}</p>`}
  </article>`;
}

// --- capabilities (the membrane) --------------------------------------

function rightsLabel(value) {
  try {
    const rights = JSON.parse(value);
    if (Array.isArray(rights)) return rights.join(", ") || "—";
  } catch { /* preserve an unknown representation */ }
  return value;
}

export function CapabilitiesTab() {
  const app = useApp();
  const [query, search] = useState("");
  const [state, setState] = useState("active");
  const [subtreeRoot, setSubtreeRoot] = useState(null);
  // Names first (for subject/object resolution), then the cap graph.
  const { data, reload, error } = useLoader(async () => {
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

  const match = query.trim().toLowerCase();
  rows = rows.filter(c => {
    const active = !c.severed && !c.revoked_at;
    return (state === "all" || active === (state === "active")) &&
      [nameFor(c.subject_id), nameFor(c.object_id), c.logical, c.display_tag, c.rights_json, c.id]
        .join(" ").toLowerCase().includes(match);
  });
  const groups = new Map();
  const parents = new Set();
  for (const c of data || []) parents.add(c.parent_id);
  for (const c of rows) {
    if (!groups.has(c.subject_id)) groups.set(c.subject_id, []);
    groups.get(c.subject_id).push(c);
  }
  function viewChain(id) {
    setSubtreeRoot(id);
    search("");
    setState("all");
  }
  async function revoke(c) {
    const holder = nameFor(c.subject_id);
    const resource = nameFor(c.object_id);
    const count = [...descendantsOf(c.id)].filter(id => {
      const child = caches.capsById.get(id);
      return id !== c.id && !child.revoked_at && !child.severed;
    }).length;
    const warn = c.logical === "user-root"
      ? `Suspend ${holder}? This removes access to everything they own and everything delegated through them. This cannot be undone.`
      : c.logical === "owner"
        ? `Remove ${holder}’s ownership of ${resource}? They lose the grain and every share made through this grant stops working.`
        : `Revoke ${holder}’s access to ${resource}? Any access delegated through this grant also stops working.`;
    if (!confirm(warn + (count ? `\n\nAlso affected: ${count} active delegated grants in this view.` : ""))) return;
    const r = await post(`/api/capabilities/${c.id}/sever`);
    if (!r.ok) alert(r.data.error || "Could not revoke access.");
    reload();
  }
  return html`<section>
    <p class="intro">See who can use each resource. Revoking a grant also removes access delegated through it.</p>
    <div class="toolbar">
      <${Search} label="Find a person, agent, or grain" value=${query} onChange=${search} />
      <select aria-label="Grant status" value=${state} onChange=${e => setState(e.target.value)}>
        <option value="active">Active</option><option value="revoked">Revoked</option><option value="all">All grants</option>
      </select>
    </div>
    ${rootCap
      ? html`<div class="filter-banner">
          Grants from <span class="mono"><${Chain} cap=${rootCap} /></span>
          <button onClick=${() => setSubtreeRoot(null)}>show all</button>
        </div>`
      : null}
    ${error && html`<div role="alert">Couldn’t load permissions. <button onClick=${reload}>Retry</button></div>`}
    ${data && !rows.length && html`<${Empty} icon="access" title="No matching permissions" />`}
    ${[...groups].sort(([a], [b]) => nameFor(a).localeCompare(nameFor(b))).map(([id, grants]) =>
      html`<div class="grants" key=${id}>
        <h2>${nameFor(id)} <small>${grants.length}</small></h2>
        ${grants.map(c => {
          const revoked = c.revoked_at || c.severed;
          return html`<details key=${c.id} class="grant">
            <summary>
              <strong>${c.logical === "user-root" ? "Account access" : nameFor(c.object_id)}</strong>
              <span class="status">${c.logical || "Shared"} · ${rightsLabel(c.rights_json)}</span>
              <${Pill} kind=${revoked ? "revoked" : "alive"}>${revoked ? "Revoked" : "Active"}<//>
              <${Icon} name="down" size=${16} />
            </summary>
            <dl>
              <dt>Holder</dt><dd>${nameFor(id)}</dd>
              <dt>Access path</dt><dd><${Chain} cap=${c} /></dd>
              <dt>Grant ID</dt><dd><code>${c.id}</code></dd>
            </dl>
            <div class="row">
              ${parents.has(c.id) && html`<button onClick=${() => viewChain(c.id)}>View delegated grants</button>`}
              ${!revoked && html`<${AsyncButton} class="danger" onClick=${() => revoke(c)}>
                ${c.logical === "user-root" ? "Suspend account" : c.logical === "owner" ? "Remove ownership" : "Revoke access"}
              <//>`}
            </div>
          </details>`;
        })}
      </div>`)}
  </section>`;
}

// The audit endpoint returns the latest 200 coalesced events. Show
// the acting subject separately from the chain that authorized it.
export function AuditTab() {
  const { tick } = useApp();
  const [query, search] = useState("");
  const [failures, setFailures] = useState(false);
  const { data, reload, error } = useLoader(async () => {
    const [events] = await Promise.all([getJson("/api/audit?limit=200"), loadCaps()]);
    return events;
  }, [tick]);
  const rows = (data || []).filter(e => {
    const cap = caches.capsById.get(e.caretaker_id);
    return (!failures || e.status !== "ok") &&
      [nameFor(e.subject_id), cap && nameFor(cap.object_id), e.operation, e.interface, e.display_tag, e.error]
        .join(" ").toLowerCase().includes(query.trim().toLowerCase());
  });
  return html`<section>
    <div class="heading"><h1>Activity</h1><button onClick=${reload}>Refresh</button></div>
    <div class="toolbar">
      <${Search} label="Search the last 200 events" value=${query} onChange=${search} />
      <label class="check"><input type="checkbox" checked=${failures}
        onChange=${e => setFailures(e.target.checked)} />Errors only</label>
    </div>
    ${error && html`<p role="alert">Couldn’t load the audit log.</p>`}
    ${data && !rows.length && html`<${Empty} icon="activity" title=${data.length ? "No matching events" : "No activity yet"} />`}
    <div class="events">${rows.map(e => {
      const cap = caches.capsById.get(e.caretaker_id);
      return html`<details key=${e.id}>
        <summary>
          <span class="event-actor">${nameFor(e.subject_id)}</span>
          <span class="event-op">${e.operation} ${e.count > 1 && html`<b>×${e.count}</b>`}</span>
          <span class=${e.status === "ok" ? "ok" : "err"}>${e.status}</span>
          <time title=${fmtTs(e.ts) + " UTC"}>${new Date(e.last_ts ?? e.ts).toLocaleString()}</time>
          <${Icon} name="down" size=${16} />
        </summary>
        <dl>
          ${cap && html`<dt>Access path</dt><dd><${Chain} cap=${cap} /> → ${nameFor(cap.object_id)}</dd>`}
          <dt>Interface</dt><dd>${e.interface || "—"}</dd>
          <dt>Time (UTC)</dt><dd>${fmtTs(e.ts)}${e.count > 1 && e.last_ts ? " – " + fmtTs(e.last_ts) : ""}</dd>
          ${e.error && html`<dt>Error</dt><dd class="err">${e.error}</dd>`}
        </dl>
      </details>`;
    })}</div>
  </section>`;
}

// --- share links -------------------------------------------------------

function CopyLink({ url, field }) {
  const [copied, setCopied] = useState(false);
  const [manual, setManual] = useState(false);
  const input = useRef(null);
  useEffect(() => {
    if (!copied) return;
    const timer = setTimeout(() => setCopied(false), 2500);
    return () => clearTimeout(timer);
  }, [copied]);
  useEffect(() => {
    if (manual) (field || input).current.select();
  }, [manual]);
  if (manual && field) return html`<small role="status">Link selected. Copy it from the field.</small>`;
  if (manual) return html`<label class="manual-copy">Select and copy this link
    <input ref=${input} readonly value=${url} onClick=${e => e.currentTarget.select()} />
  </label>`;
  return html`<${AsyncButton} aria-label=${copied ? "Copied" : "Copy link"} aria-live="polite" onClick=${async () => {
    try { await navigator.clipboard.writeText(url); setCopied(true); }
    catch { setManual(true); }
  }}>
    <${Icon} name=${copied ? "check" : "copy"} size=${14} />
    ${copied ? "Copied" : "Copy link"}
  <//>`;
}

export function ShareLinksTab() {
  const app = useApp();
  const { data, reload, error } = useLoader(async () => {
    if (caches.capsById.size === 0) await loadCaps();
    if (caches.instanceNames.size === 0) await loadInstances();
    return getJson("/api/share-links");
  }, [app.tick]);
  const rows = data || [];
  return html`<section>
    <p class="intro">Revoking a link also removes access for everyone who used it.</p>
    ${error && html`<p role="alert">Couldn’t load links. <button onClick=${reload}>Retry</button></p>`}
    ${data && !rows.length && html`<${Empty} icon="link" title="No share links">
      Open a grain’s share menu to create a link.
    <//>`}
    ${rows.map(t => {
      const cap = caches.capsById.get(t.capability_id);
      const url = location.origin + "/shared/" + t.token;
      const uses = t.max_uses != null ? `${t.uses} / ${t.max_uses}` : t.uses;
      return html`<article class="share-link" key=${t.token}>
        <div>
          <strong>${nameFor(t.instance_id)}</strong>
          <${Pill} kind=${t.status === "ok" ? "alive" : "revoked"}>${t.status === "ok" ? "Active" : t.status}<//>
          <div class="status">${rightsLabel(t.rights_json)} · Uses ${uses}</div>
          ${cap && html`<${Chain} cap=${cap} />`}
        </div>
        <div class="row-actions">
          ${t.status === "ok" && html`<${CopyLink} url=${url} />`}
          ${t.status === "ok" && html`<${AsyncButton} class="danger" onClick=${async () => {
            if (!confirm("Revoke this link? Everyone who redeemed it will lose access through the link.")) return;
            const r = await del("/api/share-links/" + t.token);
            if (!r.ok) alert(r.data.error || "Couldn’t revoke the link.");
            reload();
          }}>Revoke<//>`}
        </div>
      </article>`;
    })}
  </section>`;
}

// --- powerbox: hand caps between grains -------------------------------

function offerSources(arr) {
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

  return sources;
}

export function PowerboxTab() {
  const { grains: arr } = useApp();
  // A grain is a valid target if it can receive caps on either channel:
  // the opaque accept_cap.v1 stash, or a typed `many:` requires slot.
  const targets = arr.filter(
    (i) => (i.provides || []).includes("accept_cap.v1") || (i.slots || []).length > 0,
  );
  const sources = offerSources(arr);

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

  // Never silently retarget an in-progress offer after a live update.
  useEffect(() => {
    if (target && !selectedTarget) setTarget("");
    if (source && !selectedSource) setSource("");
  }, [selectedTarget?.id, selectedSource?.value]);

  function chooseService(value) {
    setSource(value);
    setRights(sources.find(s => s.value === value)?.rights.slice() || []);
    setResult("");
  }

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
  if (targets.length === 0 && sources.length === 0) hint = "Launch grains that provide and receive services first.";
  else if (targets.length === 0) hint = "No grains can receive a service yet.";
  else if (sources.length === 0) hint = "No grains provide a service yet.";

  if (selectedTarget && selectedSource && !hasToolRoute && !slotRoutes.length)
    hint = "The receiving grain has no matching slot for this service and set of permissions.";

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
      setResult(`Connected ${nameFor(src)} to ${nameFor(target)}${slot ? " through " + slot : ""}.`);
      setLabel("");
    } else {
      setResult(`failed: ${await r.text()}`);
    }
  }

  return html`<section>
    <p class="intro">Give one grain a tool or service from another. You can revoke the connection in Permissions.</p>
    <div class="powerbox-form">
      <label for="recipient">Receiving grain</label>
      <select id="recipient" value=${target} onChange=${(e) => setTarget(e.target.value)}>
        <option value="">Choose a grain…</option>
        ${targets.map((i) => html`<option key=${i.id} value=${i.id}>${i.name} (${short(i.id)})</option>`)}
      </select>
      <label for="service">Service to grant</label>
      <select id="service" value=${source} onChange=${e => chooseService(e.target.value)}>
        <option value="">Choose a service…</option>
        ${sources.map((s) => html`<option key=${s.value} value=${s.value}>${s.label}</option>`)}
      </select>
      ${availRights.length
        ? html`<label>Permissions to grant</label>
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
        : selectedSource && html`<div class="status">This service has no individual permissions to adjust.</div>`}
      ${slotRoutes.length
        ? html`<label>Delivery</label>
            <div class="powerbox-rights">
              ${slotRoutes.map(
                (s) => html`<label class="checkbox" key=${s.logical}>
                  <input
                    type="radio"
                    name="pb-dest"
                    checked=${slot === s.logical}
                    onChange=${() => setSlot(s.logical)} />
                  Bind to <code>${s.logical}</code> (${s.interface})
                </label>`,
              )}
              ${hasToolRoute
                ? html`<label class="checkbox">
                    <input
                      type="radio"
                      name="pb-dest"
                      checked=${slot === ""}
                      onChange=${() => setSlot("")} />
                    Add as a tool
                  </label>`
                : null}
            </div>`
        : null}
      <label for="tool-label">Tool name prefix (optional)</label>
      <input id="tool-label" value=${label} onInput=${(e) => setLabel(e.target.value)} placeholder="e.g. lunch plans" />
      <${AsyncButton} class="primary" busy="Connecting…" onClick=${offer}
        disabled=${!selectedTarget || !selectedSource || !(slot ? slotRoutes.some(s => s.logical === slot) : hasToolRoute)}>
        Connect grains<//>
      <div role="status" class="status" style="margin-top:8px">${hint || result}</div>
    </div>
  </section>`;
}

function ConsentRequests({ sources }) {
  const { requests } = useApp();
  const reqs = requests.data?.requests || [];
  if (!reqs.length) return null;
  return html`<div class="consent-requests">
    <h2>Service requests</h2>
    <p class="status">Choose a source and review its permissions before approving access.</p>
    ${reqs.map(req => html`<${ServiceRequest} key=${req.id} req=${req}
      options=${sources.filter(s => s.value.split("|")[1] === req.interface)} />`)}
  </div>`;
}

function ServiceRequest({ req, options }) {
  const { requests } = useApp();
  const { busy, error, decide } = useDecision(requests);
  const [source, setSource] = useState("");
  const [rights, setRights] = useState([]);
  const selected = options.find(o => o.value === source);
  const name = req.instanceName || short(req.instanceId);
  const label = req.label || req.interface;
  const path = "/api/powerbox/requests/" + req.id;
  function choose(value) {
    setSource(value);
    setRights(options.find(o => o.value === value)?.rights || []);
  }
  // Pin the grant to the reviewed rights. A newly advertised right
  // remains unchecked even if the instance feed changes mid-decision.
  function approve() {
    if (!selected) return;
    const body = { source: source.split("|")[0], rights: selected.rights.filter(r => rights.includes(r)) };
    decide("approve", path + "/approve", body, `Approved “${label}” for ${name}.`);
  }
  return html`<article class="consent-card">
    <div class="consent-head">
      <${AppIcon} instanceId=${req.instanceId} size=${32} />
      <div><strong>${name}</strong> wants to use <strong>${label}</strong>
        <div class="status"><code>${req.interface}</code>${req.slot && html` · Slot <code>${req.slot}</code>`}</div>
      </div>
    </div>
    ${req.reason && html`<p class="consent-reason">“${req.reason}”</p>`}
    ${options.length ? html`<select disabled=${!!busy} value=${selected?.value || ""} aria-label=${"Source for " + label}
        onChange=${e => choose(e.currentTarget.value)}>
        <option value="">Choose a source…</option>
        ${options.map(s => html`<option key=${s.value} value=${s.value}>${s.label}</option>`)}
      </select>` : html`<p class="status">No available grain provides ${req.interface}.</p>`}
    ${selected && html`<div class="consent-rights" role="group" aria-label="Permissions to grant">
      ${selected.rights.length ? html`<span class="status">Permissions to grant</span>
        ${selected.rights.map(r => html`<label class="check" key=${r}>
          <input type="checkbox" checked=${rights.includes(r)} disabled=${!!busy}
            onChange=${e => setRights(e.currentTarget.checked ? [...rights, r] : rights.filter(k => k !== r))} />
          ${r}</label>`)}
        ${!selected.rights.some(r => rights.includes(r)) && html`<small>Approving still grants the connection with no additional permissions.</small>`}
      ` : html`<small>This service has no individual permissions to adjust.</small>`}
    </div>`}
    <div class="consent-actions">
      ${options.length > 0 && html`<button class="primary" disabled=${!!busy || !selected} onClick=${approve}>
        ${busy === "approve" ? "Approving…" : "Approve"}</button>`}
      <button class="danger" disabled=${!!busy}
        onClick=${() => decide("deny", path + "/deny", {}, `Denied “${label}” for ${name}.`)}>
        ${busy === "deny" ? "Denying…" : "Deny"}</button>
    </div>
    ${error && html`<p class="err" role="alert">${error}</p>`}
  </article>`;
}

// --- agents (service accounts) -----------------------------------------

// An agent's live authority: every unrevoked cap where it is the
// subject, plus its root cap (rendered separately). This is the whole
// point of interior rooting — the list is complete by construction.
function agentAuthority(agentId) {
  return [...caches.capsById.values()].filter(
    (c) => c.subject_id === agentId && !c.revoked_at && !c.severed && c.logical !== "user-root",
  );
}

function AgentRow({ agent, me, instances, onChanged }) {
  const { openGrain } = useApp();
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
  return html`<details class="agent">
    <summary>
      <${Avatar} user=${agent} size=${40} />
      <div class="agent-info">
        <strong>${agent.display_name}</strong> <span class="status">@${agent.handle}</span>
        <div class="status">${bound.length ? bound.map(b => nameFor(b.instance_id)).join(", ") : "No grain bound"}
          ${" · "}${held.length} permission${held.length === 1 ? "" : "s"}</div>
      </div>
      <${Pill} kind=${agent.suspended ? "revoked" : "alive"}>${agent.suspended ? "Suspended" : "Active"}<//>
      <${Icon} name="down" size=${16} />
    </summary>
    <div class="agent-settings">
      <p class="status">Owned by ${ownerLabel}</p>
      <h3>Bound grains</h3>
      ${!bound.length && !agent.suspended && html`
        <p class="status">Bind a grain to act as @${agent.handle} and use the permissions you share with this agent.</p>`}
      ${bound.map(b => {
        const grain = instances.find(i => !i.deleted && i.id === b.instance_id);
        return html`<div class="agent-access" key=${b.instance_id}>
          <strong>${nameFor(b.instance_id)}</strong>
          ${grain && html`<button onClick=${() => openGrain(grain)}>Open</button>`}
          <${AsyncButton} class="danger" onClick=${async () => {
            if (!confirm(`Unbind ${nameFor(b.instance_id)} from @${agent.handle}? It loses all access received through the agent and keeps its own bindings.`)) return;
            const r = await post(`/api/service-accounts/${agent.id}/unbind`, { instanceId: b.instance_id });
            if (!r.ok) alert(r.data.error || "Could not unbind grain.");
            onChanged();
          }}>Unbind<//>
        </div>`;
      })}
      ${!agent.suspended && candidates.length > 0 && html`<div class="offer-row">
        <select aria-label="Grain to bind" value=${bindTo} onChange=${e => setBindTo(e.target.value)}>
          <option value="">Choose a grain…</option>
          ${candidates.map(i => html`<option key=${i.id} value=${i.id}>${i.name}</option>`)}
        </select>
        <${AsyncButton} busy="Binding…" disabled=${!candidates.some(i => i.id === bindTo)}
          onClick=${async () => {
            const r = await post(`/api/service-accounts/${agent.id}/bind`, { instanceId: bindTo });
            if (!r.ok) alert(r.data.error || "Could not bind grain.");
            else if (r.data.errors?.length) alert("Some permissions could not be delivered.\n" + r.data.errors.join("\n"));
            setBindTo("");
            onChanged();
          }}>Bind grain<//>
      </div>`}
      <h3>Permissions</h3>
      ${!held.length && html`<p class="status">${agent.suspended ? "Access revoked." :
        `To give this agent access, share a grain with @${agent.handle} from My grains.`}</p>`}
      ${held.map(c => {
        const parent = caches.capsById.get(c.parent_id);
        return html`<div class="agent-access" key=${c.id}>
          <div><strong>${nameFor(c.object_id)}</strong>
            <div class="status">${rightsLabel(c.rights_json)}
              ${parent && " · From " + nameFor(parent.subject_id)}${c.display_tag && " · " + c.display_tag}</div>
          </div>
          <${AsyncButton} class="danger" onClick=${async () => {
            if (!confirm(`Revoke @${agent.handle}’s access to ${nameFor(c.object_id)}? This also revokes any access the agent delegated through this grant.`)) return;
            const r = await post(`/api/capabilities/${c.id}/sever`);
            if (!r.ok) alert(r.data.error || "Could not revoke access.");
            onChanged();
          }}>Revoke<//>
        </div>`;
      })}
      <div class="row danger-zone">
        ${canEditAvatar && html`
          <button onClick=${() => avatarInput.current.click()}>Change avatar</button>
          <input ref=${avatarInput} type="file" accept="image/png,image/jpeg,image/webp,image/gif"
            hidden onChange=${onPickAgentAvatar} />`}
          ${canEditAvatar && agent.avatar_updated_at
            ? html`<${AsyncButton}
                busy="removing…"
                onClick=${async () => {
                  const r = await removeAgentAvatar(agent.id);
                  if (!r.ok) alert(r.error || "error");
                  onChanged();
                }}
              >Remove avatar<//>`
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
              >Suspend agent<//>`}
      </div>
    </div>
  </details>`;
}

export function AgentsTab() {
  const app = useApp();
  const me = app.me;
  const { data, reload, error } = useLoader(async () => {
    const instances = await loadInstances();
    await loadCaps(); // authority lists + "granted by" resolution
    const agents = await loadAgents();
    return { agents, instances };
  }, [app.tick]);
  const rows = data?.agents || [];
  const instances = data?.instances || [];
  const [dialogOpen, setDialogOpen] = useState(false);
  return html`<section>
    <div class="heading"><h1>Agents</h1><button class="primary" onClick=${() => {
      app.setPaused(true); setDialogOpen(true);
    }}><${Icon} name="plus" />New agent</button></div>
    <p class="intro">Give an agent its own handle, bind it to a grain, then share only what it needs. Review its actions in Activity.</p>
    ${error && html`<p role="alert">Couldn’t load agents. <button onClick=${reload}>Retry</button></p>`}
    ${!data ? null : !rows.length
      ? html`<${Empty} icon="agents" title="No agents yet">Create an agent to give it access independently of your account.<//>`
      : rows.map(a => html`<${AgentRow} key=${a.id} agent=${a} me=${me} instances=${instances} onChanged=${reload} />`)}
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
    <h3>Create agent</h3>
    <p class="status">
      Agents use the permissions shared with their handle. They can’t sign in on their own.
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
  const { data, reload, error } = useLoader(() => loadUsers(), [app.tick]);
  const rows = data || [];
  const [dialogOpen, setDialogOpen] = useState(false);
  return html`<section>
    ${error && html`<p role="alert">Couldn’t load users. <button onClick=${reload}>Retry</button></p>`}
    <div class="heading"><p class="intro">People and agent accounts on this server.</p>
      <button class="primary" onClick=${() => setDialogOpen(true)}>New user</button></div>
    <div class="table-scroll"><table>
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
    </table></div>
    <${NewUserDialog} open=${dialogOpen} onClose=${() => setDialogOpen(false)} onCreated=${reload} />
  </section>`;
}

// --- isolation tiers (admin: the host-kernel sandbox whitelist) -------

export function IsolationTab() {
  const app = useApp();
  const { data, reload, error } = useLoader(() => getJson("/api/admin/isolation"), [app.tick]);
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
    ${error && html`<p role="alert">Couldn’t load sandbox settings. <button onClick=${reload}>Retry</button></p>`}
    <h2>Isolation tiers</h2>
    <p class="status">
      Default sandbox: <code>${defaultIso}</code>${
        defaultIso === "gvisor"
          ? ""
          : " (gVisor disabled — unset DARUDE_DEFAULT_ISOLATION to restore it)"
      }. ${count} package${count === 1 ? "" : "s"} granted a privileged
      (host-kernel) tier. Grants key on a package's content digest, so an
      update re-requires approval. See docs/isolation-tiers.md.
    </p>
    <div class="table-scroll"><table>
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
    </table></div>
  </section>`;
}

// --- egress (owner-scoped: modes, the domain ledger; admin: LAN grants) --

export function EgressTab() {
  const app = useApp();
  const isAdmin = !!app.me?.is_admin;
  // Owner-scoped: the API returns only the caller's grains (all of
  // them for an admin), so the same tab serves both.
  const { data, reload, error } = useLoader(() => getJson("/api/egress"), [app.tick]);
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
      : html`<p class="status">Only administrators can give a grain access to a private IP address. Revoking access takes effect on the next connection.</p>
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
          <div class="table-scroll"><table>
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
          </table></div>`;

  if (error) return html`<p role="alert">Couldn’t load network settings. <button onClick=${reload}>Retry</button></p>`;
  if (!data) return html`<p role="status">Loading network settings…</p>`;
  return html`<section class="network">
    <details><summary>Allowed hosts <${Icon} name="down" /></summary>
    <p class="status">Limit where each grain can connect. Your own host list sets the ceiling. Changes apply on the next connection.</p>
    <div class="table-scroll"><table>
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
    </table></div>

    </details>
    <details><summary>Approval mode <${Icon} name="down" /></summary>
    <p class="status">Prompt sends new hosts to Requests. Auto approves and records them. All skips the per-host record for allowed connections. Blocks still apply.</p>
    <div class="table-scroll"><table>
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
    </table></div>

    </details>
    <details><summary>Routing <${Icon} name="down" /></summary>
    <p class="status">Connect directly through the platform proxy or through another grain such as a VPN. Changing routes restarts the grain.</p>
    ${providers.length === 0
      ? html`<p class="status">
          no transport grains — install one (e.g. <code>egress-tailscale</code>)
          and it appears here as a target.
        </p>`
      : html`<div class="table-scroll"><table>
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
        </table></div>`}

    </details>
    ${privateEgress && html`<details><summary>Private network <${Icon} name="down" /></summary>${privateEgress}</details>`}
    <h2>Domain history</h2>
    <p class="status">Allow or block a host, IP address or wildcard domain for a specific grain. Changes apply on its next connection.</p>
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
    <div class="table-scroll"><table>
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
    </table></div>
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
// the top bar and grain details.
export function ShareDialog({ instanceId, instanceName, roles = [], onClose, onShared }) {
  const ref = useModal();
  const [tab, setTab] = useState("user"); // user | link | access | connections
  const [handle, setHandle] = useState("");
  const [tag, setTag] = useState("");
  // Selected roles (name -> bool). The options are the grain's own declared
  // roles (manifest `permissions:`), so each app owns its vocabulary.
  const [sel, setSel] = useState(() => roles.length ? { [roles[0]]: true } : {});
  const [anon, setAnon] = useState(false);
  const [signup, setSignup] = useState(false);
  const [maxUses, setMaxUses] = useState(0);
  const [ttl, setTtl] = useState(0);
  const [linkUrl, setLinkUrl] = useState("");
  const linkField = useRef(null);
  const [shareMsg, setShareMsg] = useState("");
  const [saving, setSaving] = useState(false);
  const [shareError, setShareError] = useState("");
  const recipient = handle.trim().replace(/^@/, "");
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

  useEffect(() => { refreshPanel(); }, []);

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

  async function submitShare(e) {
    e.preventDefault();
    if (saving) return;
    setShareError("");
    setSaving(true);
    setShareMsg("");
    const permissions = roles.filter((r) => sel[r]);
    const link = tab === "link";
    try {
      const body = { permissions, tag: tag || undefined };
      const r = link
        ? await post(`/api/instances/${instanceId}/share-link`, {
            ...body, maxUses: maxUses > 0 ? Number(maxUses) : undefined,
            expiresInMs: ttl > 0 ? Number(ttl) * 3600 * 1000 : undefined,
            allowAnonymous: anon, allowSignup: signup,
          })
        : await post(`/api/instances/${instanceId}/share`, { ...body, handle: recipient });
      if (!r.ok) return setShareError(r.data.error || "Couldn’t share this grain.");
      if (link) setLinkUrl(location.origin + r.data.url);
      else {
        setShareMsg(`Shared with @${recipient}.`);
        setHandle("");
      }
      changed();
    } catch {
      setShareError("Couldn’t confirm sharing. Check Access before trying again.");
    } finally {
      setSaving(false);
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

  const tabs = [
    ["user", "People & agents"], ["link", "Create link"],
    ["access", `Access (${aliveCount(accessCaps) + liveLinks})`],
    ["connections", `Connections (${aliveCount(held) + aliveCount(offeredOut)})`],
  ];
  return html`<dialog ref=${ref} class="wide share-dialog" aria-labelledby="share-title"
    onCancel=${e => saving && e.preventDefault()} onClose=${onClose}><div class="body">
    <h3 id="share-title">Share ${instanceName}</h3>
    <div class="tabs">
      ${tabs.map(([id, label]) => html`<button class=${"tab-btn" + (tab === id ? " active" : "")}
        key=${id} disabled=${saving} aria-pressed=${tab === id} onClick=${() => {
          setTab(id);
          setShareError("");
          setShareMsg("");
          if (id !== "link") setLinkUrl("");
        }}>${label}</button>`)}
    </div>

    ${tab === "link" && linkUrl ? html`<div class="link-ready">
      <strong role="status"><${Icon} name="check" /> Share link created</strong>
      <p class="status">You can copy or revoke the link later in Access.</p>
      <div class="link-copy">
        <input ref=${linkField} aria-label="Share link" readonly value=${linkUrl} onClick=${e => e.currentTarget.select()} />
        <${CopyLink} url=${linkUrl} field=${linkField} />
      </div>
      <div class="row">
        <button onClick=${() => setLinkUrl("")}>Create another</button>
        <button class="primary" onClick=${onClose}>Done</button>
      </div>
    </div>` : (tab === "user" || tab === "link") && html`
      <form onSubmit=${submitShare}>
        <fieldset disabled=${saving}>
          ${tab === "user" ? html`
            <label for="share-handle">Person or agent handle</label>
            <input id="share-handle" value=${handle} placeholder="@handle" autocomplete="off"
              autocapitalize="none" spellcheck="false" required onInput=${e => {
                setHandle(e.currentTarget.value);
                setShareMsg("");
              }} />
            ${panel.agents.length > 0 && html`<div class="chip-row">
              <span class="status">My agents</span>
              ${panel.agents.map(a => html`<button type="button" key=${a.id}
                class=${"chip" + (recipient === a.handle ? " active" : "")}
                onClick=${() => { setHandle(a.handle); setShareMsg(""); }}>@${a.handle}</button>`)}
            </div>`}
          ` : html`
            <p class="status">Anyone with the link can use the permissions you select. By default, they’ll need an account.</p>
            <div class="perm-row">
              <label><input type="checkbox" checked=${anon} onChange=${e => setAnon(e.target.checked)} />
                Allow access without signing in</label>
            </div>
            <div class="perm-row">
              <label><input type="checkbox" checked=${signup} onChange=${e => setSignup(e.target.checked)} />
                Let visitors create an account</label>
            </div>
            <div class="link-limits">
              <label>Maximum uses<input type="number" min="0" value=${maxUses}
                onInput=${e => setMaxUses(e.target.value)} /><small>0 for unlimited uses</small></label>
              <label>Expires after (hours)<input type="number" min="0" step="any" value=${ttl}
                onInput=${e => setTtl(e.target.value)} /><small>0 for no expiry</small></label>
            </div>
          `}
          <label>Permissions</label>
          <div class="perm-row">
            ${roles.length ? roles.map(r => html`<label key=${r}>
              <input type="checkbox" checked=${!!sel[r]}
                onChange=${e => setSel({ ...sel, [r]: e.target.checked })} /> ${r}</label>`)
              : html`<span class="status">This grain has no individual permissions to adjust.</span>`}
          </div>
          <label for="share-tag">Activity label (optional)</label>
          <input id="share-tag" value=${tag} onInput=${e => setTag(e.target.value)} placeholder="review" />
          ${shareMsg && html`<p role="status" class="ok">${shareMsg}</p>`}
          ${shareError && html`<p role="alert" class="err">${shareError}</p>`}
          <div class="row">
            <button type="button" onClick=${onClose}>Close</button>
            <button class="primary" disabled=${saving || (tab === "user" && !recipient)}>
              ${saving ? "Saving…" : tab === "link" ? "Create link" : "Share"}</button>
          </div>
        </fieldset>
      </form>`}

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
            ? html`<p class="status">No links for this grain. Use Create link to add one.</p>`
            : html`<table class="inner">
                <thead><tr><th>link</th><th>rights</th><th>uses</th><th>status</th><th></th></tr></thead>
                <tbody>
                  ${myLinks.map((l) => html`<tr key=${l.token}>
                    <td><code class="mono" style="font-size:11px">/shared/${l.token.slice(0, 10)}…</code>
                      ${l.status === "ok" && html`<${CopyLink} url=${location.origin + "/shared/" + l.token} />`}</td>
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
            To pick a service or narrow permissions, open Access → Connect grains.
          </p>
        </div>`
      : null}

    ${tab === "access" || tab === "connections"
      ? html`<div class="row"><button onClick=${onClose}>Close</button></div>`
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
    <h3>Create user</h3>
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
