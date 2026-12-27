// An agent is an identity. A grain can act as it, but owns its own
// instructions, notes and any permissions it received independently.
import { html, useState, useRef, useEffect } from "@app/preact.js";
import { useApp } from "@app/ctx.js";
import {
  nameFor, short, loadAgents, loadCaps, getJson, send, post, del, uploadAgentAvatar, removeAgentAvatar,
} from "@app/api.js";
import { Avatar, AppIcon, Icon, Empty, Search, useLoader, useModal } from "@app/ui.js";

export function acceptsTools(grain) {
  // Older servers advertised the retired accept hook instead.
  return grain?.accepts_tools ?? !!grain?.provides?.includes("accept_cap.v1");
}

const account = agent => "/api/service-accounts/" + encodeURIComponent(agent.id);
const instance = grain => "/api/instances/" + encodeURIComponent(grain.id);
const live = cap => !cap.revoked_at && !cap.severed;
const nameOf = (agent) => agent.display_name || agent.handle;
function rightsOf(cap) {
  try {
    const rights = JSON.parse(cap.rights_json);
    if (Array.isArray(rights)) return rights;
  } catch { /* preserve the original text below */ }
  return [cap.rights_json || "Unspecified"];
}

function candidates(grains, agents, caps) {
  // A grain has at most one identity. An existing binding may belong
  // to another person's agent, outside our service account directory.
  const taken = new Set(agents.flatMap(a => (a.bound || []).map(b => b.instance_id)));
  for (const cap of caps) if (live(cap) && cap.logical === "acts-as") taken.add(cap.subject_id);
  return grains.filter(g => !taken.has(g.id) && (acceptsTools(g) || g.slots?.length))
    .sort((a, b) => Number(!!b.embodied) - Number(!!a.embodied) || a.name.localeCompare(b.name));
}

function State({ agent }) {
  const bound = agent.bound?.length || 0;
  return html`<span class=${"agent-state " + (agent.suspended ? "off" : bound ? "bound" : "")}>
    ${agent.suspended ? "Suspended" : bound ? "Bound" : "Unbound"}
  </span>`;
}

export function AgentsTab() {
  const { tick, grains, me, agentId, selectAgent, notify } = useApp();
  const [search, setSearch] = useState("");
  const [creating, setCreating] = useState(false);
  const [report, setReport] = useState(null);
  const { data, reload, error } = useLoader(async () => {
    const [agents, caps] = await Promise.all([loadAgents(), loadCaps()]);
    return { agents, caps };
  }, [tick]);
  const { agents = [], caps = [] } = data || {};
  const query = search.trim().toLowerCase();
  const matches = agents.filter(a =>
    [nameOf(a), "@" + a.handle, ...(a.bound || []).map(b => nameFor(b.instance_id))]
      .join(" ").toLowerCase().includes(query));
  const agent = matches.find(a => a.id === agentId) || matches[0];
  const available = candidates(grains, agents, caps);
  const list = useRef(null);
  useEffect(() => {
    // Keep a newly created or linked agent visible in the mobile roster.
    const row = list.current;
    const selected = row?.querySelector('[aria-pressed="true"]');
    if (!selected || row.scrollWidth <= row.clientWidth) return;
    const bounds = row.getBoundingClientRect();
    const item = selected.getBoundingClientRect();
    if (item.left < bounds.left) row.scrollLeft += item.left - bounds.left;
    else if (item.right > bounds.right) row.scrollLeft += item.right - bounds.right;
  }, [agent?.id, query]);

  function changed(id, message, issues = []) {
    if (issues.length) setReport({ id, message, issues });
    else {
      setReport(null);
      notify(message);
    }
    reload();
  }
  return html`<section class="agents-page">
    <div class="heading"><h1>Agents</h1>
      ${!me.is_anonymous && html`<button class="primary" onClick=${() => setCreating(true)}>
        <${Icon} name="plus" />New agent</button>`}
    </div>
    <p class="intro">Give a chat or automation its own identity and choose which tools it can use.</p>
    ${error ? html`<p role="alert">Couldn’t load agents and their permissions. <button onClick=${reload}>Retry</button></p>`
      : !data ? html`<p role="status">Loading agents…</p>`
      : !agents.length ? html`<${Empty} icon="agents" title="No agents yet">
        ${me.is_anonymous ? "Sign in with a permanent account to create an agent." :
          "Create an agent to give a chat or automation its own handle and permissions."}
      <//>`
      : html`<div class="agent-layout">
        <div class="agent-directory">
          <${Search} label="Find an agent" value=${search} onChange=${setSearch} />
          <div class="agent-list" ref=${list} role="group" aria-label="Your agents">
            ${matches.map(a => html`<button key=${a.id} aria-pressed=${agent?.id === a.id}
              onClick=${() => selectAgent(a.id)}>
              <${Avatar} user=${a} size=${34} />
              <span class="agent-name"><strong>${nameOf(a)}</strong>
                <small>${a.suspended ? "Suspended" : "@" + a.handle}</small></span>
              <span class=${"dot " + (!a.suspended && a.bound?.length ? "ready" : "")}></span>
            </button>`)}
          </div>
        </div>
        ${agent ? html`<${AgentPanel} key=${agent.id} agent=${agent} caps=${caps}
          available=${available} changed=${changed} report=${report?.id === agent.id && report}
          dismiss=${() => setReport(null)} />` : html`<${Empty} icon="search" title="No matching agents">
            <button onClick=${() => setSearch("")}>Clear search</button><//>`}
      </div>`}
    ${creating && html`<${AgentForm} kind="new" available=${available} close=${() => setCreating(false)}
      done=${(id, message, errors) => {
        setSearch("");
        selectAgent(id);
        setCreating(false);
        changed(id, message, errors);
      }} />`}
  </section>`;
}

function AgentPanel({ agent, caps, available, changed, report, dismiss }) {
  const { me, openGrain, grains, editProfile, goTab } = useApp();
  const [tab, setTab] = useState("Access");
  const [action, setAction] = useState(null);
  const bound = agent.bound || [];
  const held = caps.filter(c => live(c) && c.subject_id === agent.id && c.logical !== "user-root");
  const direct = new Set(agent.grain_grants || []);
  const openable = bound.map(b => grains.find(g => g.id === b.instance_id)).filter(Boolean);
  const one = openable.length === 1 && openable[0];
  const owned = me.is_admin || me.id === agent.owner_id;
  const active = owned && !agent.suspended;
  const byId = new Map(caps.map(c => [c.id, c]));
  // A live child under the exact share is evidence of delivery. A
  // separate grant of the same tool says nothing about this identity.
  const deliveries = new Map();
  for (const cap of caps) {
    if (!direct.has(cap.parent_id) || !live(cap)) continue;
    if (!deliveries.has(cap.parent_id)) deliveries.set(cap.parent_id, new Set());
    deliveries.get(cap.parent_id).add(cap.subject_id);
  }
  const sources = grains.filter(g => (g.owner_id === me.id || me.is_admin) && g.primary_interface
    && !held.some(c => c.object_id === g.id) && !bound.some(b => b.instance_id === g.id))
    .sort((a, b) => a.name.localeCompare(b.name));
  return html`<article class="agent-panel">
    <div class="agent-heading">
      <${Avatar} user=${agent} size=${48} />
      <div class="agent-identity">
        <h2>${nameOf(agent)} <${State} agent=${agent} /></h2>
        <span class="status">@${agent.handle} · Owned by ${agent.owner_id === me.id ? "you" : nameFor(agent.owner_id)}</span>
      </div>
      ${one && html`<button class="open-agent" onClick=${() => openGrain(one)}>
        ${one.app_id === "basic-chat" ? "Open chat" : "Open grain"} <${Icon} name="right" size=${16} /></button>`}
    </div>
    <div class="agent-tabs" role="group" aria-label="Agent sections">
      ${["Access", "Activity", "Settings"].map(t => html`<button key=${t} aria-pressed=${tab === t}
        onClick=${() => setTab(t)}>${t}</button>`)}
    </div>
    ${report && html`<div class="agent-report" role="alert">
      <strong>${report.message}</strong>
      ${report.issues.map(issue => html`<p>${issue}</p>`)}
      <button onClick=${dismiss}>Dismiss</button>
    </div>`}
    ${tab === "Activity" ? html`<${AgentActivity} agent=${agent} caps=${byId} />`
      : tab === "Settings" ? html`<${AgentSettings} agent=${agent} owned=${owned}
        changed=${changed} suspend=${() => setAction({ kind: "suspend" })} />`
      : html`<div class="agent-access">
        ${agent.suspended && html`<p class="status">This identity is permanently suspended. Its previous activity is still available.</p>`}
        <div class="agent-group">
          <h3>Bound grains <small>${bound.length}</small></h3>
          ${active && available.length > 0 && html`<button onClick=${() => setAction({ kind: "bind" })}>
            <${Icon} name="link" size=${15} />Bind grain</button>`}
        </div>
        ${!bound.length && !agent.suspended && html`<div class="agent-hint">${available.length
          ? `Bind a chat or automation to let it act as @${agent.handle}.`
          : html`No compatible grain is free to bind. Launch a chat or automation, then return here.
            <button onClick=${() => goTab("library")}>Browse apps <${Icon} name="right" size=${15} /></button>`}
        </div>`}
        ${bound.map(b => {
          const grain = openable.find(g => g.id === b.instance_id);
          return html`<div class="agent-resource" key=${b.instance_id}>
            ${grain && html`<${AppIcon} instanceId=${grain.id} size=${32} />`}
            <div class="resource-label">
              <strong>${nameFor(b.instance_id)}</strong>
              ${grain && html`<small class="state"><span class=${"dot " + grain.status}></span>${grain.status}</small>`}
            </div>
            <div class="resource-actions">
              ${grain && !one && html`<button onClick=${() => openGrain(grain)}>Open</button>`}
              ${grain?.embodied && (grain.owner_id === me.id || me.is_admin) && html`
                <button onClick=${() => editProfile(grain.id)}>Instructions & notes</button>`}
              ${active && html`<button class="danger" onClick=${() => setAction({ kind: "unbind", binding: b })}>Unbind</button>`}
            </div>
          </div>`;
        })}
        <div class="agent-group">
          <h3>Permissions <small>${held.length}</small></h3>
          ${active && sources.length > 0 && html`<button onClick=${() => setAction({ kind: "grant" })}>
            <${Icon} name="plus" size=${15} />Grant access</button>`}
        </div>
        ${!held.length && !agent.suspended && html`<div class="agent-hint">${sources.length
          ? `Grant access to a grain to make its tools available to @${agent.handle}.`
          : html`Launch a separate grain with a shareable API to give @${agent.handle} a tool.
            ${(bound.length > 0 || available.length > 0) && html`<button onClick=${() => goTab("library")}>Browse apps
              <${Icon} name="right" size=${15} /></button>`}`}
        </div>`}
        ${held.map(c => {
          const parent = byId.get(c.parent_id);
          const rights = rightsOf(c);
          const targets = direct.has(c.id) ? bound.filter(b => b.instance_id !== c.object_id) : [];
          const missing = targets.filter(b => !deliveries.get(c.id)?.has(b.instance_id));
          const source = grains.find(g => g.id === c.object_id);
          return html`<div class="agent-resource" key=${c.id}>
            ${source ? html`<${AppIcon} instanceId=${c.object_id} size=${32} />`
              : html`<${Icon} name="access" />`}
            <div class="resource-label">
              <strong>${nameFor(c.object_id)}</strong>
              <small>${[parent && "From " + nameFor(parent.subject_id), c.display_tag,
                direct.has(c.id) && !bound.length && "Waiting for a binding",
                targets.length > 0 && !missing.length && (targets.length === 1
                  ? "Delivered to " + nameFor(targets[0].instance_id) : "Delivered to " + targets.length + " grains"),
              ].filter(Boolean).join(" · ")}</small>
              ${missing.length > 0 && html`<small class="err">No delivery visible for ${missing.map(b => nameFor(b.instance_id)).join(", ")}.</small>`}
              <div class="agent-rights">
                ${rights.length ? rights.map(right => html`<span class="pill">${right}</span>`)
                  : html`<small>${source?.primary_interface && source.permissions?.length === 0
                    ? "Full API access" : "No individual permissions"}</small>`}
              </div>
            </div>
            ${active && direct.has(c.id) && html`<button class="danger" onClick=${() => setAction({ kind: "revoke", grant: c })}>Revoke</button>`}
          </div>`;
        })}
      </div>`}
    ${action && html`<${AgentForm} ...${action} agent=${agent} held=${held} available=${available}
      sources=${sources} close=${() => setAction(null)} done=${(...args) => {
        setAction(null);
        changed(...args);
      }} />`}
  </article>`;
}

// Creation and optional binding are two server operations. If binding
// fails after creation, keep the new identity selected for recovery.
function AgentForm({ kind, agent, grant, binding, held = [], sources, available, close, done }) {
  const dialog = useModal();
  const [handle, setHandle] = useState("");
  const [display, setDisplay] = useState("");
  const [choice, choose] = useState("");
  const [selected, setSelected] = useState([]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const creating = kind === "new";
  const bindingNow = creating || kind === "bind";
  const giving = kind === "grant";
  const destructive = !bindingNow && !giving;
  const name = creating ? handle.trim().replace(/^@/, "").toLowerCase() : agent.handle;
  const valid = /^[a-z0-9_-]{2,32}$/.test(name);
  const options = giving ? sources : available;
  const grain = options.find(g => g.id === choice);
  const rights = grain?.permissions?.filter(r => r !== "owner") || [];
  const permissions = rights.filter(r => selected.includes(r));
  const stale = agent?.suspended || (choice && !grain)
    || (grant && !agent.grain_grants?.includes(grant.id))
    || (binding && !agent.bound.some(b => b.cap_id === binding.cap_id));
  const button = {
    new: choice ? "Create and bind" : "Create agent", bind: "Bind grain", grant: "Grant access",
    unbind: "Unbind grain", revoke: "Revoke access", suspend: "Suspend agent",
  }[kind];
  const disabled = busy || stale || !valid || ((giving || kind === "bind") && !grain)
    || (giving && rights.length > 0 && !permissions.length);
  const deliveries = held.filter(c => agent?.grain_grants?.includes(c.id) && c.object_id !== choice);
  async function submit(event) {
    event.preventDefault();
    if (disabled) return;
    setError("");
    setBusy(true);
    let target = agent;
    try {
      if (creating) {
        const r = await post("/api/service-accounts", { handle: name, displayName: display.trim() || undefined });
        if (!r.ok) return setError(r.data.error || "Couldn’t create the agent.");
        target = r.data.serviceAccount;
        if (!choice) return done(target.id, `Created @${name}.`);
      }
      const path = account(target);
      if (bindingNow) {
        const r = await post(path + "/bind", { instanceId: choice });
        if (!r.ok) {
          const reason = r.data.error || "Couldn’t bind the grain.";
          if (creating) return done(target.id, `Created @${name}, but couldn’t bind ${grain.name}.`, [reason]);
          return setError(reason);
        }
        const issues = r.data.errors || [];
        const message = `Bound ${grain.name} to @${name}.`;
        return done(target.id, issues.length ? message + " Some permissions weren’t delivered." : message, issues);
      }
      if (giving) {
        const r = await post(instance(grain) + "/share", { handle: name, permissions });
        if (!r.ok) return setError(r.data.error || "Couldn’t share the grain.");
        const issues = r.data.deliveryErrors || [];
        const message = `Shared ${grain.name} with @${name}.`;
        return done(target.id, issues.length ? message + " Some deliveries failed." : message, issues);
      }
      const r = grant ? await del(path + "/grants/" + encodeURIComponent(grant.id))
        : binding ? await post(path + "/unbind", { instanceId: binding.instance_id })
        : await post(path + "/suspend");
      if (!r.ok) return setError(r.data.error || "Couldn’t complete this action.");
      done(target.id, grant ? "Access revoked." : binding ? "Grain unbound." : `Suspended @${name}.`);
    } catch {
      if (creating && target) return done(target.id, `Created @${name}.`, ["Couldn’t confirm the binding. Check bound grains."]);
      setError("Couldn’t confirm this change. Check the agent before trying again.");
    } finally { setBusy(false); }
  }

  return html`<dialog ref=${dialog} class="agent-form" aria-labelledby="agent-form-title"
    onCancel=${e => busy && e.preventDefault()} onClose=${close}>
    <form class="body" onSubmit=${submit}>
      <h3 id="agent-form-title">${creating ? "New agent" : button + " · @" + name}</h3>
      <fieldset disabled=${busy}>
        ${creating && html`
          <p class="status">An agent can use the permissions you give it. It can’t sign in on its own.</p>
          <label for="agent-handle">Handle</label>
          <input id="agent-handle" autofocus autocomplete="off" autocapitalize="none" spellcheck="false"
            required value=${handle} placeholder="research" onInput=${e => setHandle(e.currentTarget.value)} />
          <small class=${handle && !valid ? "err" : ""}>Use 2–32 letters, numbers, underscores or hyphens.</small>
          <label for="agent-display">Display name (optional)</label>
          <input id="agent-display" value=${display} placeholder="Research assistant"
            onInput=${e => setDisplay(e.currentTarget.value)} />
        `}
        ${(bindingNow || giving) && (options.length ? html`
          <label for="agent-target">${giving ? "Grain to share" : creating ? "Bind a grain (optional)" : "Grain to bind"}</label>
          <select id="agent-target" value=${choice} onChange=${e => { choose(e.currentTarget.value); setSelected([]); }}>
            <option value="">${creating ? "Set up later" : "Choose a grain…"}</option>
            ${options.map(g => html`<option key=${g.id} value=${g.id}>${g.name} · ${short(g.id)}</option>`)}
          </select>
          ${bindingNow && grain && html`<p class="status">
            ${grain.name} will act as @${name || "this agent"} and receive its current and future grain shares.
            ${deliveries.length > 0 && html`<strong> Current shares include ${deliveries.map(c => nameFor(c.object_id)).join(", ")}.</strong>`}
          </p>`}
        ` : html`<p class="agent-hint">${giving
          ? "No additional tools available. A grain needs an API you can share and must be separate from this agent’s bound grains."
          : "No unbound grains can receive permissions right now. A compatible chat or automation can be bound later."}</p>`)}
        ${giving && grain && html`
          <p class="status">${grain.primary_interface} · ${agent.bound.length
            ? "Access will be sent to " + agent.bound.map(b => nameFor(b.instance_id)).join(", ") + "."
            : "Access will be delivered when a grain is bound."}</p>
          ${rights.length ? html`<div class="grant-choices" role="group" aria-label="Permission choices">
            <strong>Choose permissions</strong>
            ${rights.map(right => html`<label key=${right}>
              <input type="checkbox" checked=${selected.includes(right)}
                onChange=${e => setSelected(e.currentTarget.checked ? [...selected, right] : selected.filter(r => r !== right))} />
              ${right}</label>`)}
          </div>` : html`<p class="agent-hint">This tool has no individual permission settings. Granting access shares its full API.</p>`}
        `}
        ${grant && html`<p class="status">Remove this grant to <b>${nameFor(grant.object_id)}</b>?
          Bound grains and anyone who received access through this grant will lose it. Separate grants stay in place.</p>`}
        ${binding && html`<p class="status">${nameFor(binding.instance_id)} will stop acting as @${name}
          and lose permissions received through this agent. It keeps its own permissions and data.</p>`}
        ${kind === "suspend" && html`<p class="status">This permanently disables @${name}, removes all bindings and permissions,
          and revokes access delegated through the agent. The grains keep their data. <strong>This cannot be undone.</strong></p>`}
      </fieldset>
      ${(error || stale) && html`<p class="err" role="alert">${stale ? "This selection changed. Reopen the dialog to review it." : error}</p>`}
      <div class="row">
        <button type="button" autofocus=${destructive} disabled=${busy} onClick=${close}>Cancel</button>
        <button type="submit" class=${destructive ? "danger" : "primary"} disabled=${!!disabled}>${busy ? "Saving…" : button}</button>
      </div>
    </form>
  </dialog>`;
}

// Audit the authority path, not every call by a grain which happens to
// be bound today. Keep revoked grants in the lookup for historical calls.
function AgentActivity({ agent, caps }) {
  const { tick } = useApp();
  const { data, error, reload } = useLoader(() => getJson("/api/audit?limit=200"), [tick]);
  function viaAgent(event) {
    if (event.subject_id === agent.id) return true;
    let grant = caps.get(event.caretaker_id);
    const visited = new Set();
    while (grant && !visited.has(grant.id)) {
      if (grant.subject_id === agent.id) return true;
      visited.add(grant.id);
      grant = caps.get(grant.parent_id);
    }
    return false;
  }
  const events = (data || []).filter(viaAgent);
  return html`<div class="agent-history">
    <div class="agent-group"><h3>Recent activity</h3><button onClick=${reload}>Refresh</button></div>
    <p class="status">Calls through @${agent.handle}’s permissions in the latest 200 events you can see.</p>
    ${error ? html`<p role="alert">Couldn’t load activity. <button onClick=${reload}>Retry</button></p>`
      : !data ? html`<p role="status">Loading activity…</p>`
      : !events.length && html`<${Empty} icon="activity" title="No recent calls through this agent" />`}
    ${events.map(e => {
      const cap = caps.get(e.caretaker_id);
      return html`<details key=${e.id}>
        <summary>
          <span class=${"dot " + (e.status === "ok" ? "ready" : "error")}></span>
          <div class="resource-label"><strong>${e.operation}${e.count > 1 && " ×" + e.count}</strong>
            <small>${nameFor(e.subject_id)} → ${cap ? nameFor(cap.object_id) : e.interface}</small></div>
          <span class=${e.status === "ok" ? "ok" : "err"}>${e.status}</span>
          <${Icon} name="down" size=${16} />
        </summary>
        <dl>
          <dt>Time</dt><dd>${new Date(e.last_ts ?? e.ts).toLocaleString()}</dd>
          <dt>Interface</dt><dd>${e.interface || "—"}</dd>
          ${e.error && html`<dt>Error</dt><dd class="err">${e.error}</dd>`}
        </dl>
      </details>`;
    })}
  </div>`;
}

function AgentSettings({ agent, owned, changed, suspend }) {
  const input = useRef(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  async function update(file) {
    setError("");
    setBusy(true);
    try {
      const r = file ? await uploadAgentAvatar(agent.id, file) : await removeAgentAvatar(agent.id);
      if (!r.ok) return setError(r.error || r.data?.error || "Couldn’t update the avatar.");
      changed(agent.id, file ? "Avatar updated." : "Avatar removed.");
    } catch { setError("Couldn’t reach Darude. Try again."); }
    finally { setBusy(false); }
  }
  return html`<div class="agent-settings">
    <div class="agent-group"><h3>Identity</h3></div>
    <p class="status">Bound grains can display this name and avatar when acting as @${agent.handle}.</p>
    ${owned && html`<div class="row-actions">
      <button disabled=${busy} onClick=${() => input.current.click()}>Change avatar</button>
      <input hidden ref=${input} type="file" accept="image/png,image/jpeg,image/webp,image/gif"
        onChange=${e => {
          const file = e.target.files[0];
          e.target.value = "";
          if (file) update(file);
        }} />
      ${agent.avatar_updated_at && html`<button disabled=${busy} onClick=${() => update(null)}>Remove avatar</button>`}
    </div>`}
    ${error && html`<p class="err" role="alert">${error}</p>`}
    ${owned && !agent.suspended && html`<div class="danger-zone">
      <h3>Permanent suspension</h3>
      <p class="status">Suspension revokes every grant and binding. To disconnect just one grain, use Unbind in Access.</p>
      <button class="danger" onClick=${suspend}>Suspend agent</button>
    </div>`}
  </div>`;
}

export function ProfileDialog({ grain, close }) {
  const ref = useModal();
  const { notify } = useApp();
  const path = instance(grain) + "/profile";
  // Fetch only on explicit open. A live refresh must not discard a draft.
  const { data, error, reload } = useLoader(() => getJson(path), [grain.id]);
  const [draft, setDraft] = useState(null);
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState("");
  const [discard, setDiscard] = useState(false);
  const text = draft ?? data?.persona ?? "";
  const dirty = data && data.persona !== text;
  const bytes = new TextEncoder().encode(text).length;
  function cancel() {
    if (busy) return;
    if (dirty) setDiscard(true);
    else close();
  }
  async function save(e) {
    e.preventDefault();
    if (!dirty || bytes > 4096 || busy) return;
    setBusy(true);
    setFailure("");
    try {
      const r = await send("PUT", path, { persona: text });
      if (!r.ok) return setFailure(r.data.error || "Couldn’t save instructions.");
      close();
      notify("Instructions saved for " + grain.name + ".");
    } catch { setFailure("Couldn’t reach Darude. Your draft is still here."); }
    finally { setBusy(false); }
  }
  return html`<dialog ref=${ref} class="wide agent-profile" aria-labelledby="profile-title"
    onCancel=${e => { e.preventDefault(); cancel(); }} onClose=${close}>
    <form class="body" onSubmit=${save}>
      <h3 id="profile-title">Instructions & notes</h3>
      <p class="status">These instructions belong to <b>${grain.name}</b>. They stay with the grain when you unbind it.</p>
      ${error ? html`<p role="alert">Couldn’t load the profile. <button type="button" onClick=${reload}>Retry</button></p>`
        : !data ? html`<p role="status">Loading profile…</p>` : html`
          <label for="persona">Instructions</label>
          <textarea id="persona" rows="6" value=${text} disabled=${busy} aria-describedby="profile-bytes"
            placeholder="Describe how this agent should work."
            onInput=${e => { setDraft(e.target.value); setDiscard(false); }} />
          <small id="profile-bytes" class=${bytes > 4096 ? "err" : ""}>${bytes} / 4096 bytes</small>
          <h4>Pinned notes <small>Read only</small></h4>
          <div class="profile-notes">${data.notes || "This grain hasn’t pinned any notes."}</div>
        `}
      ${failure && html`<p class="err" role="alert">${failure}</p>`}
      ${discard ? html`<div class="row">
        <button type="button" onClick=${() => setDiscard(false)}>Keep editing</button>
        <button type="button" class="danger" onClick=${close}>Discard changes</button>
      </div>` : html`<div class="row">
        <button type="button" disabled=${busy} onClick=${cancel}>Cancel</button>
        <button class="primary" disabled=${busy || !dirty || bytes > 4096}>${busy ? "Saving…" : "Save instructions"}</button>
      </div>`}
    </form>
  </dialog>`;
}
