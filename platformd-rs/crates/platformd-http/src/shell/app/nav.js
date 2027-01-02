// The sidebar, section navigation, quick switcher and URL parser all use
// the same pages. A page's key is its path relative to /shell/.
import { html, useEffect, useState } from "@app/preact.js";
import { Icon, AppIcon, useModal } from "@app/ui.js";
import { useApp } from "@app/ctx.js";
import { Home, Library, Shelf } from "@app/workspace.js";
import {
  Requests, CapabilitiesTab, ShareLinksTab, PowerboxTab,
  AuditTab, UsersTab, IsolationTab, StorageTab, EgressTab,
} from "@app/dashboard.js";
import { AgentsTab } from "@app/agents.js";
import { ConsoleTab } from "@app/console.js";

const sections = [
  { name: "My grains", icon: "home", pages: [["", "My grains", Home]] },
  { name: "App library", icon: "apps", pages: [["library", "App library", Library]] },
  { name: "Agents", icon: "agents", pages: [["agents", "Agents", AgentsTab]] },
  { name: "Access", icon: "access", pages: [
    ["access", "Requests", Requests],
    ["access/permissions", "Permissions", CapabilitiesTab],
    ["access/links", "Share links", ShareLinksTab],
    ["access/network", "Network", EgressTab],
    ["access/connect", "Connect grains", PowerboxTab],
  ] },
  { name: "Activity", icon: "activity", pages: [["activity", "Activity", AuditTab]] },
  { name: "Console", icon: "terminal", utility: true, pages: [["console", "Console", ConsoleTab]] },
  { name: "Administration", icon: "admin", utility: true, admin: true, pages: [
    ["admin", "Users", UsersTab],
    ["admin/isolation", "Sandbox", IsolationTab],
    ["admin/storage", "Storage", StorageTab],
  ] },
];
const pages = sections.flatMap(section => section.pages.map(([path, label, view]) =>
  ({ path, label, view, section })));

export function pageFor(path, me) {
  const shelf = /^shelf\/([\w-]+)$/.exec(path);
  if (shelf) return { ...pages[0], path, shelfId: shelf[1], label: "Shelf", view: Shelf };
  return pages.find(p => p.path === path && (!p.section.admin || me.is_admin)) || pages[0];
}

export function routeToPath(route) {
  return route.type === "grain" ? "/shell/grain/" + encodeURIComponent(route.id) : "/shell/" + route.tab;
}

export function parsePath(me) {
  const path = location.pathname.replace(/^\/shell\/?/, "").replace(/\/$/, "");
  if (path.startsWith("grain/")) {
    try {
      return { type: "grain", id: decodeURIComponent(path.slice(6)) };
    } catch { /* malformed link, show home */ }
  }
  return { type: "tab", tab: pageFor(path, me).path };
}

function Link({ path, active, children }) {
  const { goTab } = useApp();
  return html`<a href=${"/shell/" + path} aria-current=${active ? "page" : undefined}
    onClick=${e => {
      if (e.metaKey || e.ctrlKey || e.shiftKey || e.altKey || e.button !== 0) return;
      e.preventDefault();
      goTab(path);
    }}>${children}</a>`;
}

export function Nav({ utility = false }) {
  const { me, page } = useApp();
  return html`<nav class="navigation" aria-label=${utility ? "Tools" : "Workspace"}>
    ${sections.filter(s => !!s.utility === utility && (!s.admin || me.is_admin)).map(s =>
      html`<${Link} key=${s.icon} path=${s.pages[0][0]} active=${page?.section === s}>
        <${Icon} name=${s.icon} />${s.name}
      <//>`)}
  </nav>`;
}

export function Page() {
  const { page } = useApp();
  const section = page.section;
  return html`<div id="tabviews" key=${page.path}>
    <div class="page">
      ${section.pages.length > 1 && html`
        <div class="heading">
          <h1>${section.name}</h1>
          ${section.icon === "access" && html`<${Link} path="access/connect" active=${page.path === "access/connect"}>
            <${Icon} name="link" size=${16} />Connect grains<//>`}
        </div>
        <nav class="subnav" aria-label=${section.name}>
          ${section.pages.filter(([path]) => path !== "access/connect").map(([path, label]) => html`
            <${Link} key=${path} path=${path} active=${path === page.path}>${label}<//>`)}
        </nav>`}
      <${page.view} />
    </div>
  </div>`;
}

// Results are derived only from the signed-in user's visible shelf and
// allowed pages. Selecting a result navigates and never launches an app.
export function Switcher({ close }) {
  const { me, visible, apps, namedShelves, goTab, openGrain } = useApp();
  const ref = useModal();
  const [text, setText] = useState("");
  const [index, setIndex] = useState(0);
  const query = text.trim().toLowerCase();
  const words = query.split(/\s+/);
  const appNames = new Map(apps.map(a => [a.app_id || a.id, a.name]));
  const names = new Map();
  for (const g of visible) names.set(g.name, (names.get(g.name) || 0) + 1);
  const labels = new Map();
  for (const shelf of namedShelves) {
    for (const item of shelf.items) {
      if (!labels.has(item.instanceId)) labels.set(item.instanceId, []);
      labels.get(item.instanceId).push(item.label);
    }
  }
  const results = [
    ...visible.map(g => {
      const app = appNames.get(g.app_id) || g.app_id;
      const original = g.originalName !== g.name && g.originalName;
      const suffix = names.get(g.name) > 1 && g.id.slice(0, 8);
      const aliases = labels.get(g.id) || [];
      const match = query && aliases.find(label => label !== g.name && label !== original
        && words.some(word => label.toLowerCase().includes(word)));
      return {
        name: g.name, detail: [match, original, app !== g.name && app, suffix].filter(Boolean).join(" · ") || "Grain",
        keywords: [g.id, g.app_id, "grain", ...aliases].join(" "), id: g.id, action: () => openGrain(g),
      };
    }),
    ...namedShelves.map(s => ({
      name: s.name, detail: s.role !== "owner" && s.ownerHandle ? "Shelf · @" + s.ownerHandle : "Shelf",
      icon: "folder", action: () => goTab("shelf/" + s.id),
    })),
    ...pages.filter(p => !p.section.admin || me.is_admin).map(p => ({
      name: p.label, detail: p.section.pages.length > 1 ? p.section.name : "Page",
      icon: p.section.icon, action: () => goTab(p.path),
    })),
  ].filter(item => {
    const haystack = [item.name, item.detail, item.keywords].join(" ").toLowerCase();
    return words.every(word => haystack.includes(word));
  });
  // Keep shelf order for ties, with direct name matches above metadata.
  function rank(item) {
    const name = item.name.toLowerCase();
    return name === query ? 0 : name.startsWith(query) ? 1 : name.includes(query) ? 2 : 3;
  }
  if (query) results.sort((a, b) => rank(a) - rank(b));
  const selected = Math.max(0, Math.min(index, results.length - 1));
  useEffect(() => {
    ref.current.querySelector('[aria-selected="true"]')?.scrollIntoView({ block: "nearest" });
  }, [selected, text]);
  const pick = item => { close(); item.action(); };
  return html`<dialog class="switcher" ref=${ref} aria-label="Jump to" onClose=${close}
    onClick=${e => {
      if (e.target !== ref.current) return;
      const r = ref.current.getBoundingClientRect();
      if (e.clientX < r.left || e.clientX > r.right || e.clientY < r.top || e.clientY > r.bottom) close();
    }}>
    <div class="switch-input">
      <${Icon} name="search" />
      <input autofocus role="combobox" aria-label="Find a grain, shelf or page" aria-expanded="true"
        autocomplete="off" autocapitalize="none" spellcheck="false"
        aria-controls="results" aria-activedescendant=${results.length ? "result-" + selected : undefined}
        placeholder="Find a grain, shelf or page…" value=${text}
        onInput=${e => { setText(e.currentTarget.value); setIndex(0); }}
        onKeyDown=${e => {
          if (!results.length || e.isComposing) return;
          if (e.key === "Enter") { e.preventDefault(); pick(results[selected]); }
          if (e.key === "ArrowDown" || e.key === "ArrowUp") {
            e.preventDefault();
            setIndex((selected + (e.key === "ArrowDown" ? 1 : -1) + results.length) % results.length);
          }
        }} />
      <button class="icon-btn" aria-label="Close" onClick=${close}><${Icon} name="close" /></button>
    </div>
    <div id="results" role="listbox" aria-label="Grains, shelves and pages">
      ${results.map((item, i) => html`<button role="option" id=${"result-" + i}
        aria-selected=${i === selected} tabIndex="-1" onClick=${() => pick(item)}>
        ${item.id ? html`<${AppIcon} instanceId=${item.id} size=${22} />` : html`<${Icon} name=${item.icon} />`}
        <span>${item.name}</span><small>${item.detail}</small>
      </button>`)}
      ${!results.length && html`<p class="status" role="status">No matching grains, shelves or pages. Try an app name or grain ID.</p>`}
    </div>
    <div class="switch-help" aria-hidden="true">
      <kbd>↑</kbd><kbd>↓</kbd> Navigate <kbd>Enter</kbd> Open <kbd>Esc</kbd> Close
    </div>
  </dialog>`;
}
