"use strict";
// Only the active board is loaded. Keep the local camera and undo stacks
// by stable ID so reordering or renaming never exchanges two tabs' histories.
let activeTab = "",
  tabList = [],
  switching = false,
  pollController,
  localBook;
const tabMemory = new Map();
const tabKey = () => (offline ? "wb-demo" : "wb") + "-active";
function previousTab() {
  try {
    return sessionStorage.getItem(tabKey()) || "";
  } catch {
    return "";
  }
}
function rememberTab() {
  try {
    sessionStorage.setItem(tabKey(), activeTab);
  } catch {
    /* optional */
  }
}

function localView(id) {
  const { tabs, rev } = localBook;
  const current = tabs.find((t) => t.id === id) || tabs[0];
  return {
    tab: current.id,
    title: current.title,
    items: current.items,
    rev,
    tabs: tabs.map((t) => ({ id: t.id, title: t.title, count: t.items.length, updated: t.updated })),
  };
}
function openLocal(id) {
  const data = JSON.parse(localStorageGet("demo") || "null") || window.LOCAL_BOARD;
  localBook = data.tabs ? data : { rev: data.rev, tabs: [{ ...data, id: "main", updated: data.rev }] };
  return localView(id);
}
function writeLocal(tabs) {
  const next = { rev: localBook.rev + 1, tabs };
  localStorage.setItem("wb-demo", JSON.stringify(next));
  localBook = next;
}
function saveLocal(board) {
  writeLocal(
    localBook.tabs.map((t) =>
      t.id === activeTab
        ? { id: t.id, title: board.title, items: board.items, updated: localBook.rev + 1 }
        : t,
    ),
  );
  return localBook.rev;
}
function localAction({ tab, action, title, index }) {
  const tabs = localBook.tabs.slice();
  let i = tabs.findIndex((t) => t.id === tab);
  if (i < 0) throw Error();
  if (action === "delete") {
    if (tabs.length === 1) throw Error();
    tabs.splice(i, 1);
    i = Math.min(i, tabs.length - 1);
  } else if (action === "move") {
    const [moved] = tabs.splice(i, 1);
    tabs.splice(index, 0, moved);
    i = index;
  } else {
    const items = action === "duplicate" ? tabs[i].items : [];
    tabs.splice(++i, 0, { id: uid(), title, items, updated: localBook.rev + 1 });
  }
  writeLocal(tabs);
  return localView(tabs[i].id);
}
function viewBoard(view) {
  return { rev: view.rev, title: view.title, items: view.items ? reconnect(view.items) : saved.items };
}
function directory(view) {
  tabList = view.tabs;
  lastDrawing = view.agent || null;
  for (const id of tabMemory.keys()) if (!tabList.some((t) => t.id === id)) tabMemory.delete(id);
}
function enterTab(view, initial = false) {
  if (!initial && activeTab === view.tab) {
    accept(view);
    return;
  }
  closePop();
  if (!initial) {
    tabMemory.set(activeTab, { focus: world(viewport()), z, autoFit, sel, historyBack, historyFwd });
    pollController?.abort();
  }
  directory(view);
  activeTab = view.tab;
  rememberTab();
  doc = viewBoard(view);
  if (doc.rev === 0 && tabList.length === 1 && (!offline || !localStorageGet("demo"))) {
    starter = doc;
    doc = initialView(starter);
  }
  saved = doc;
  const previous = tabMemory.get(activeTab);
  historyBack = previous?.historyBack || [];
  historyFwd = previous?.historyFwd || [];
  sel = new Set(doc.items.filter((s) => previous?.sel.has(s.id)).map((s) => s.id));
  lastTap = null;
  hover = null;
  if (initial) tool = edit ? "select" : "hand";
  if (tool !== "select") sel.clear();
  if (previous && !previous.autoFit) zoomTo(previous.z, viewport(), previous.focus);
  else fit();
  cursors?.switchTab();
  refresh();
  syncUI("cloud", edit ? (offline ? "Saved on this device" : "All changes saved") : "View only");
}
function removedTab(view) {
  // Never replay an outgoing tab's changes on the server's fallback board.
  const draft = doc !== saved ? doc : null;
  clearTimeout(retryTimer);
  clearTimeout(saveTimer);
  enterTab(view);
  if (draft) {
    dialog(
      "Tab deleted",
      [
        el(
          "p",
          "",
          "Another editor deleted “" +
            draft.title +
            "” while you were working. Download your unsaved board to keep a copy.",
        ),
      ],
      "Download copy",
      () => exportBoard(draft),
    );
  } else notice("Another editor deleted this tab");
}
async function flushTab() {
  // Take a snapshot only after the outgoing tab has acknowledged every edit.
  while (saving) await pause(20);
  for (let i = 0; doc !== saved && i < 4; i++) {
    clearTimeout(saveTimer);
    if (!(await save())) return false;
  }
  if (doc !== saved) notice("Waiting for edits to save. Try switching again.");
  return doc === saved;
}
async function changeDirectory(op) {
  const order = () => tabList.map((t) => t.id).join(",");
  const originalOrder = order();
  for (let attempt = 0; attempt < 4; attempt++) {
    const base = saved.rev;
    const r = await postEdit({ ...op, base });
    if (r.ok) return r.json();
    if (r.status === 413) return notice("No room for another tab. Export or remove unused content.");
    if (r.status !== 409 && r.status !== 404) throw Error();
    const view = await read();
    const same = view.tab === activeTab;
    accept(view);
    if (op.action === "undoagent") break;
    const target = tabList.find((t) => t.id === op.tab);
    // A stroke in another tab shouldn't interrupt a structural action.
    // Never retry deletion after someone has changed the targeted board.
    if (!same || !target || originalOrder !== order() || (op.action === "delete" && target.updated > base))
      break;
  }
  notice("The tabs changed. Please try again.");
}
async function changeTab(tab, action, extra = {}) {
  if (!ready || switching || gesture || (action && !edit)) return;
  closePop();
  if (!action && tab === activeTab) return;
  finishEdit();
  const source = activeTab;
  switching = true;
  const wait = setTimeout(() => document.body.classList.add("pending"), 180);
  document.body.inert = true;
  try {
    if (action && doc.rev === 0 && starter && saved !== starter) saved = starter;
    if (!(await flushTab()) || source !== activeTab) return;
    let view;
    if (!action) {
      view = offline ? localView(tab) : await read(null, tab);
      if (view.tab !== tab) notice("That tab has been deleted");
    } else {
      const op = { tab, action, ...extra };
      view = offline ? localAction(op) : await changeDirectory(op);
      if (!view) return;
      if (action === "undoagent" && source !== tab && source !== view.tab) {
        view = await read(null, source);
      }
    }
    enterTab(view);
    return true;
  } catch {
    notice(offline ? "Couldn't save tabs on this device" : "Couldn't open that tab. Try again.");
  } finally {
    switching = false;
    clearTimeout(wait);
    document.body.classList.remove("pending");
    document.body.inert = false;
    if (!modal.open) canvas.focus({ preventScroll: true });
  }
}
function newTab(copy = false) {
  if (tabList.length >= 100) return notice("This whiteboard already has 100 tabs");
  let n = copy ? 1 : tabList.length + 1;
  const label = copy ? Array.from(doc.title).slice(0, 100).join("") + " copy" : "Tab";
  let title;
  do {
    title = label + (n === 1 ? "" : " " + n);
    n++;
  } while (tabList.some((t) => t.title === title));
  changeTab(activeTab, copy ? "duplicate" : "create", { title });
}
function renameTab(fromBoardMenu = false) {
  if (!edit) return;
  const input = el("input");
  input.type = "text";
  input.value = doc.title;
  input.maxLength = 120;
  input.required = true;
  input.setAttribute("aria-label", fromBoardMenu ? "Board name" : "Tab name");
  dialog(fromBoardMenu ? "Rename board" : "Rename tab", [input], "Rename", () => {
    if (!input.value.trim()) return false;
    commit(doc.items, input.value.trim());
  });
  input.select();
}
function deleteTab() {
  if (tabList.length <= 1 || !edit) return;
  const target = activeTab;
  dialog(
    "Delete tab?",
    [el("p", "", "“" + doc.title + "” and its contents will be deleted for everyone. This can’t be undone.")],
    "Delete tab",
    () => changeTab(target, "delete"),
  );
  $("actions").lastChild.classList.add("destructive");
}
function moveTab(id, index) {
  const i = tabList.findIndex((t) => t.id === id);
  if (i >= 0 && i !== index && index >= 0 && index < tabList.length) changeTab(id, "move", { index });
}
function stepTab(delta) {
  const i = tabList.findIndex((t) => t.id === activeTab);
  return changeTab(tabList[(i + delta + tabList.length) % tabList.length].id);
}

function tabMenu() {
  const at = $("tabMenu");
  menu(at, () => {
    const i = tabList.findIndex((t) => t.id === activeTab);
    const list = el("div", "tab-list");
    section("Tabs · " + tabList.length);
    for (const [index, t] of tabList.entries()) {
      const b = button(
        t.title,
        null,
        () => {
          closePop();
          changeTab(t.id);
        },
        "tab-entry",
      );
      b.setAttribute("aria-current", t.id === activeTab);
      const text = el("span", "tab-title", t.title);
      b.append(el("span", "tab-number", String(index + 1)), text);
      if (t.id === activeTab) b.append(icon("ok"));
      else b.append(el("span", "tab-count", t.count === 1 ? "1 object" : t.count + " objects"));
      list.append(b);
    }
    pop.append(list);
    if (edit) {
      option("New tab", "plus", () => newTab());
      pop.append(el("hr"));
      option("Rename tab", "pen", () => renameTab());
      option("Duplicate tab", "copy", () => newTab(true));
      if (tabList.length > 1) {
        const move = row();
        for (const [dir, name, glyph] of [
          [-1, "Move left", "prevTab"],
          [1, "Move right", "nextTab"],
        ]) {
          const b = button(name, glyph, () => moveTab(activeTab, i + dir), "move-tab");
          b.append(name);
          b.disabled = !tabList[i + dir];
          move.append(b);
        }
        option("Delete tab", "trash", deleteTab).classList.add("danger");
      }
    }
    requestAnimationFrame(() => {
      const current = list.querySelector('[aria-current="true"]');
      if (current) list.scrollTop = current.offsetTop - (list.clientHeight - current.offsetHeight) / 2;
    });
  });
}
let tabSignature;
function refreshTabs() {
  if (!activeTab) return;
  const current = tabList.find((t) => t.id === activeTab);
  current.title = doc.title;
  current.count = doc.items.length;
  const signature = JSON.stringify([edit, activeTab, tabList.map((t) => [t.id, t.title])]);
  if (signature === tabSignature) return;
  tabSignature = signature;
  const strip = $("tabs");
  if (anchor === $("tabMenu")) closePop();
  strip.replaceChildren();
  for (const [index, t] of tabList.entries()) {
    const active = t.id === activeTab;
    const b = button(t.title, null, () => (active ? tabMenu() : changeTab(t.id)), "board-tab");
    b.setAttribute("role", "tab");
    b.setAttribute("aria-selected", active);
    b.setAttribute("aria-controls", "board");
    b.tabIndex = active ? 0 : -1;
    const label = el("span", "tab-title", t.title);
    if (active) label.id = "name";
    b.append(label);
    b.onkeydown = async (e) => {
      const keys = { ArrowLeft: index - 1, ArrowRight: index + 1, Home: 0, End: tabList.length - 1 };
      if (!(e.key in keys)) return;
      e.stopPropagation();
      e.preventDefault();
      const i = (keys[e.key] + tabList.length) % tabList.length;
      await changeTab(tabList[i].id);
      strip.querySelector('[aria-selected="true"]').focus({ preventScroll: true });
    };
    if (edit) {
      b.ondblclick = () => {
        if (t.id === activeTab) {
          closePop();
          renameTab();
        }
      };
      b.draggable = !matchMedia("(pointer:coarse)").matches;
      b.ondragstart = (e) => {
        closePop();
        e.dataTransfer.setData("application/x-whiteboard-tab", t.id);
        e.dataTransfer.effectAllowed = "move";
      };
      b.ondragover = (e) => {
        if (!e.dataTransfer.types.includes("application/x-whiteboard-tab")) return;
        e.preventDefault();
        b.classList.add("drop-tab");
      };
      b.ondragleave = () => b.classList.remove("drop-tab");
      b.ondrop = (e) => {
        e.preventDefault();
        b.classList.remove("drop-tab");
        moveTab(e.dataTransfer.getData("application/x-whiteboard-tab"), index);
      };
    }
    strip.append(b);
  }
  $("newTab").hidden = !edit;
  $("tabMenu").dataset.count = tabList.length;
  $("tabMenu").title = "All tabs (" + tabList.length + ") and tab actions";
  $("tabMenu").onclick = tabMenu;
  $("newTab").onclick = () => newTab();
  let touch;
  strip.ontouchstart = (e) => {
    touch = e.touches.length === 1 && W <= 850 && tabList.length > 1 ? e.touches[0] : null;
  };
  // Claim the swipe before the browser turns it into a fling. Otherwise
  // the next tap can be consumed as a scroll stop on a compact tab strip.
  strip.ontouchmove = (e) => {
    if (touch && e.cancelable && Math.abs(e.touches[0].clientX - touch.clientX) > 8) e.preventDefault();
  };
  strip.ontouchcancel = () => {
    touch = null;
  };
  strip.ontouchend = (e) => {
    if (!touch) return;
    const p = e.changedTouches[0],
      dx = p.clientX - touch.clientX,
      dy = p.clientY - touch.clientY;
    touch = null;
    if (Math.abs(dx) > Math.max(32, Math.abs(dy) * 1.6)) {
      if (e.cancelable) e.preventDefault();
      stepTab(dx < 0 ? 1 : -1);
    }
  };
  strip.onwheel = (e) => {
    if (Math.abs(e.deltaY) > Math.abs(e.deltaX) && strip.scrollWidth > strip.clientWidth) {
      e.preventDefault();
      strip.scrollLeft += e.deltaY;
    }
  };
  showActiveTab();
}
function showActiveTab() {
  const strip = $("tabs");
  const b = strip.querySelector('[aria-selected="true"]');
  if (b) b.scrollIntoView({ block: "nearest", inline: "nearest" });
}
