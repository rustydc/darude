"use strict";

const $ = id => document.getElementById(id);
const scroll = $("log"), log = $("messages"), input = $("input"), diag = $("diag");
const sendBtn = $("send"), fileInput = $("fileInput"), modelSelect = $("modelSelect");
const personalityInput = $("personalityInput"), maxStepsInput = $("maxStepsInput");
const clientId = Math.random().toString(36).slice(2) + Date.now().toString(36);
const WINDOW = 50;

function element(tag, cls, text) {
  const el = document.createElement(tag);
  if (cls) el.className = cls;
  if (text != null) el.textContent = text;
  return el;
}

// The only SVG content comes from these local, static paths.
const paths = {
  stop: "M6 6h12v12H6z",
  history: "M3 11a9 9 0 1 1 2.6 7.4M3 4.5V11h6M12 7v5l3 2",
  down: "m6 9 6 6 6-6", up: "M12 20V4m-7 7 7-7 7 7",
  arrowDown: "M12 4v16m-7-7 7 7 7-7", close: "m6 6 12 12M6 18 18 6",
  new: "M11 4H6a3 3 0 0 0-3 3v11a3 3 0 0 0 3 3h11a3 3 0 0 0 3-3v-5M10 14l1-4 8-8 3 3-8 8-4 1Z",
  edit: "m3 21 1-5L17 3a2 2 0 0 1 3 0l1 1a2 2 0 0 1 0 3L8 20l-5 1Zm12-16 4 4",
  search: "M17 10a7 7 0 1 1-14 0 7 7 0 1 1 14 0Zm-2 5 6 6",
  settings: "M3 7h3m6 0h9M3 17h9m6 0h3M12 7a3 3 0 1 1-6 0 3 3 0 1 1 6 0Zm6 10a3 3 0 1 1-6 0 3 3 0 1 1 6 0Z",
  tools: "M21 7a6 6 0 0 1-8 7L6 21a2.1 2.1 0 0 1-3-3l7-7a6 6 0 0 1 7-8l-4 4 4 4 4-4Z",
  activity: "M2 12h5l3-9 4 18 3-9h5",
  plan: "m3 6 2 2 4-5m-6 13 2 2 4-5M13 6h8M13 16h8",
  file: "M5 2h9l5 5v15H5zM14 2v6h5M9 12h6M9 16h4",
  paperclip: "m20 11-9 9a5.6 5.6 0 0 1-8-8l9-9a4 4 0 1 1 6 6l-9 9a2.2 2.2 0 0 1-3-3l8-8",
  check: "m4 12 5 5L20 6", copy: "M9 9h12v12H9zM5 15H3V3h12v2",
  lock: "M5 10h14v11H5ZM8 10V7a4 4 0 0 1 8 0v3",
  chat: "M4 4h16a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2h-9l-6 4v-4H4a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2Zm3 7h.2m4.7 0h.2m4.7 0h.2",
  refresh: "M21 4v6h-6M3 20v-6h6M4 9a8.5 8.5 0 0 1 15-3l2 4M3 14l2 4a8.5 8.5 0 0 0 15-3",
};
function icon(key) {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("aria-hidden", "true");
  svg.innerHTML = `<path d="${paths[key]}" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" stroke-linecap="round"/>`;
  return svg;
}
function iconButton(key, label, action) {
  const b = element("button", "square");
  b.title = label;
  b.type = "button";
  b.setAttribute("aria-label", label);
  b.append(icon(key));
  b.onclick = action;
  return b;
}
for (const target of document.querySelectorAll("[data-icon]")) target.replaceWith(icon(target.dataset.icon));
for (const heading of document.querySelectorAll("dialog .heading")) {
  const dialog = heading.closest("dialog");
  heading.append(iconButton("close", "Close", () => dialog.close()));
}

async function json(path, method = "GET", body) {
  const r = await fetch(path, {
    method,
    headers: body ? { "Content-Type": "application/json" } : {},
    body: body ? JSON.stringify(body) : undefined,
  });
  if (!r.ok) throw new Error((await r.json().catch(() => ({}))).error || `Request failed (${r.status})`);
  return r.json();
}
function banner(message, retry) {
  $("banner").hidden = !message;
  $("banner").firstElementChild.textContent = message;
  $("banner").lastElementChild.onclick = retry;
}
function report(message, chat = current) {
  chat.error = message;
  if (chat === current) {
    $("err").hidden = !message;
    $("err").firstElementChild.textContent = message;
  }
}
$("err").lastElementChild.onclick = () => report("");
function errorWithRetry(el, message, retry) {
  const box = element("div", "empty", message + " ");
  const button = element("button", "", "Retry");
  button.onclick = retry;
  box.append(button);
  el.replaceChildren(box);
}

const directory = "/api/conversations";
const api = id => directory + "/" + encodeURIComponent(id);
let me, canEdit = false, canRun = false, connected = true, selecting = false;
let actsAs, actsAsName;
let summaries = [], compacting = false, loadedStart = 0;
let current = null, chats = [], events;
const drafts = new Map();
// Each grain has its own origin. Only the selected ID goes into tab
// storage, never draft text, attachments or diagnostic data.
const lastChatKey = () => "darude.chat.last." + me.userId;
const chatTitle = chat => chat.title && chat.title !== "new chat" ? chat.title : "New conversation";
function setTitle(title) {
  current.title = title;
  $("title").textContent = chatTitle(current);
  document.title = chatTitle(current) + " · Agent Chat";
}
function updateWelcome() {
  $("welcome").hidden = !current?.loaded || !!log.querySelector(".msg");
  $("starters").hidden = !canRun;
  $("intro").textContent = !canRun ? "This conversation has no messages yet."
    : "Ask a question, share a file or get started with a suggestion.";
}
function avatar(agent, id, label) {
  const fallback = element("span", agent ? "avatar agent" : "avatar");
  fallback.setAttribute("aria-hidden", "true");
  if (agent && !id) fallback.append(icon("chat"));
  else fallback.textContent = Array.from(label)[0]?.toUpperCase() || "?";
  if (!id) return fallback;
  const img = element("img", "avatar");
  img.alt = "";
  img.onerror = () => img.replaceWith(fallback);
  img.src = "/_darude/avatar/" + (agent ? "by-handle/" : "") + encodeURIComponent(id) + ".webp";
  return img;
}

async function start() {
  banner("", null);
  try {
    me = await json("/api/whoami");
    actsAs = me.actsAs;
    actsAsName = me.actsAsName || actsAs || "Assistant";
    canEdit = me.permissions.some(p => p === "owner" || p === "edit");
    if (!canEdit && !me.permissions.includes("view")) {
      banner("You need view permission to open the shared chat.", null);
      return;
    }
    canRun = me.permissions.some(p => p === "owner" || p === "run");
    $("who").textContent = `${me.displayName || me.username} · Shared chat`;
    $("portrait").replaceChildren(avatar(true, actsAs, actsAsName));
    $("greeting").textContent = actsAs ? `Chat with ${actsAsName}` : "What can I help with?";
    input.placeholder = actsAs ? `Message ${actsAsName}` : "Message the agent";
    $("composer").hidden = $("footnote").hidden = !canRun;
    $("readonly").hidden = canRun;
    if (canEdit && !canRun) $("readonly").textContent = "You can edit settings. Sending messages requires run permission.";
    $("tools").querySelector(".hint").textContent = canRun
      ? "Connected services for this chat. Select a tool to draft a request."
      : "Connected services for this chat.";
    loadModels();
    chats = await json(directory);
    if (!chats.length) throw new Error("No conversation found");
    let last;
    try { last = sessionStorage.getItem(lastChatKey()); } catch { /* storage blocked */ }
    openChat(chats.find(c => c.id === last) || chats[0]);
  } catch {
    banner("Couldn’t open this chat.", start);
  }
}

function openChat(chat, target) {
  events?.close();
  try { sessionStorage.setItem(lastChatKey(), chat.id); } catch { /* storage blocked */ }
  const state = { id: chat.id, loaded: false, sending: false, files: [], text: "", error: "" };
  if (!drafts.has(chat.id)) drafts.set(chat.id, state);
  current = drafts.get(chat.id);
  current.loaded = false;
  current.inFlight = false;
  ++view;
  current.unread = false;
  updateUnread();
  loadingOlder = false;
  loadedStart = 0;
  summaries = [];
  compacting = false;
  follow = true;
  $("connection").hidden = true;
  $("jump").hidden = true;
  setTitle(chat.title);
  log.replaceChildren(element("div", "empty", "Loading conversation…"));
  input.value = current.text;
  autoGrowInput();
  renderPending();
  report(current.error);
  updateWelcome();
  subscribeEvents();
  renderTaskBar();
  loadTasks();
  loadTools();
  const token = view;
  refreshLog().then(() => {
    if (target != null && token === view) locateTask(target);
  });
}

function updateUnread() {
  const count = [...drafts.values()].filter(c => c.unread).length;
  $("historyBtn").toggleAttribute("data-unread", count > 0);
  $("historyBtn").title = count ? "Conversations with new replies · " + count : "Conversations";
}

function renderHistory() {
  const term = $("find").value.trim().toLowerCase();
  const results = chats.filter(c => chatTitle(c).toLowerCase().includes(term));
  const threads = $("threads");
  threads.replaceChildren();
  if (!results.length) threads.append(element("div", "empty", "No matching conversations."));
  for (const chat of results) {
    const active = current.id === chat.id;
    const row = element("div", "thread" + (active ? " current" : ""));
    const open = element("button");
    if (active) open.setAttribute("aria-current", "true");
    const label = element("span");
    const date = new Date(chat.updatedAt || chat.createdAt).toLocaleDateString(undefined, { month: "short", day: "numeric" });
    const draft = drafts.get(chat.id);
    const detail = draft?.sending || chat.inFlight ? "Responding…" : draft?.unread ? "New reply"
      : draft?.text || draft?.files.length ? "Draft" : date;
    label.append(element("strong", "", chatTitle(chat)),
      element("small", "", `${detail} · ${chat.messageCount} ${chat.messageCount === 1 ? "message" : "messages"}${active ? " · Current" : ""}`));
    open.append(icon("chat"), label);
    open.onclick = () => {
      $("history").close();
      if (!active) openChat(chat);
    };
    row.append(open);
    if (canEdit) row.append(iconButton("edit", "Rename " + chatTitle(chat), () => renameChat(chat)));
    threads.append(row);
  }
}
async function loadHistory() {
  $("threads").replaceChildren(element("div", "empty", "Loading conversations…"));
  try {
    chats = await json(directory);
    chats.sort((a, b) => b.updatedAt - a.updatedAt);
    renderHistory();
  } catch { errorWithRetry($("threads"), "Couldn’t load conversations.", loadHistory); }
}
$("historyBtn").onclick = () => {
  if (!current) return;
  $("find").value = "";
  $("history").showModal();
  loadHistory();
};
$("find").oninput = renderHistory;
function renameChat(chat) {
  const dialog = $("rename"), field = $("newTitle"), form = $("renameForm");
  const error = form.querySelector("[role=alert]");
  error.textContent = "";
  field.value = chatTitle(chat);
  dialog.showModal();
  field.select();
  form.onsubmit = async event => {
    event.preventDefault();
    if (field.disabled) return;
    if (!field.value.trim()) { error.textContent = "Enter a title."; return; }
    field.disabled = true;
    form.querySelector("button").disabled = true;
    try {
      const data = await json(api(chat.id) + "/title", "PUT", { title: field.value.trim() });
      chat.title = data.title;
      if (current.id === chat.id) setTitle(data.title);
      renderHistory();
      dialog.close();
    } catch { error.textContent = "Couldn’t save this title. Try again."; }
    finally { field.disabled = false; form.querySelector("button").disabled = false; }
  };
}
$("newChat").onclick = async () => {
  if ((!canEdit && !canRun) || $("newChat").disabled) return;
  $("newChat").disabled = true;
  try {
    const chat = await json(directory + "/new", "POST");
    openChat(chat);
  } catch { report("Couldn’t start a conversation. Try again."); }
  finally { $("newChat").disabled = !canEdit && !canRun; }
};

function escapeHtml(s) {
  return s.replace(/[&<>]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;" }[c]));
}

// Markdown rendering for assistant turns: marked parses, DOMPurify
// sanitizes (model output is untrusted — never let raw parser HTML
// reach innerHTML). User messages stay literal plain text so a
// typed `*` or `#` isn't reinterpreted. If either vendored lib
// failed to load, fall back to the old plain-text path.
const canMarkdown = typeof marked !== "undefined" && typeof DOMPurify !== "undefined";
if (canMarkdown) {
  marked.setOptions({ gfm: true, breaks: true });
  DOMPurify.addHook("afterSanitizeAttributes", (node) => {
    if (node.tagName === "A") {
      node.setAttribute("target", "_blank");
      node.setAttribute("rel", "noopener noreferrer");
    }
  });
}
function renderBody(el, role, text) {
  el.classList.add("segment");
  if (role !== "assistant" || !canMarkdown || text.startsWith("[error]")) {
    el.classList.toggle("failed", role === "assistant" && text.startsWith("[error]"));
    el.textContent = text;
    return;
  }
  el.classList.add("md");
  el.innerHTML = DOMPurify.sanitize(marked.parse(text), {
    USE_PROFILES: { html: true },
    FORBID_TAGS: ["style", "form", "input", "button", "textarea", "select", "img", "video", "audio", "source"],
    FORBID_ATTR: ["style", "id", "name", "class"],
    ALLOW_DATA_ATTR: false,
  });
  for (const pre of el.querySelectorAll("pre")) {
    const code = pre.textContent;
    const copy = addCopyBtn(pre, () => code, null, "Copy code");
    pre.prepend(copy);
  }
}

// The name shown on a message's header line: a user message is
// attributed to its author's display name (this is a shared,
// multi-user chat); system keeps its role; assistant wears the
// agent's name when the grain is embodied ("acts as"). Bare role
// fallbacks are capitalized for the Slack-style header.
function roleLabel(role, author) {
  if (role === "user") return author || "User";
  if (role === "assistant" && actsAsName) return actsAsName;
  return role.charAt(0).toUpperCase() + role.slice(1);
}

// Group a windowed steps list by the (absolute) message index the
// steps attach to.
function groupSteps(steps) {
  const byMsg = {};
  for (const s of steps || []) {
    (byMsg[s.messageIdx] = byMsg[s.messageIdx] || []).push(s);
  }
  return byMsg;
}

// One rendered message row. The step trace attaches to the
// assistant message it ran under; it's ordered, so the streamed
// layout (turn text, that turn's tool badges, next turn's text, ...)
// can be rebuilt from it.
function renderRow(m, absIdx, stepsByMsg) {
  const steps = stepsByMsg[absIdx] || [];
  const div = makeMsgEl(m.role, steps.length ? "" : m.content, m.author, m.authorId, m.attachments, m.model, m.createdAt, m.durationMs);
  div.dataset.idx = absIdx;
  let toolIndex = 0;
  for (const s of steps) {
    if (s.kind === "toolResult") {
      const badge = addTool(div, s, ++toolIndex);
      finishTool(badge, s.content, s.blobs, s.durationMs);
      if (canRun && s.canRetry && badge.classList.contains("err")) {
        const again = taskButton("Retry this call", "refresh", () =>
          send({message:absIdx, step:s.stepIdx, name:s.toolName}), "retry-call");
        badge._body.append(again, element("small", "retry-hint", "Uses the original inputs. Runs immediately unless tool review is on."));
      }
    } else if (s.content) {
      appendText(div, s.content);
    }
  }
  // The model may have narrated earlier calls without producing a
  // closing text step. Keep the server's error or step-limit notice.
  if (steps.length && m.content) {
    const limit = m.content.match(/\[hit the step limit \(\d+\) before finishing — reply to continue\]$/);
    if (limit) div._body.append(element("div", "paused", "Step limit reached. Reply to continue from here."));
    else if (m.content.startsWith("[error]")) {
      const failure = element("div", "failed", m.content.replace(/^\[error\]\s*/, ""));
      failure._raw = m.content;
      div._body.append(failure);
    }
    else if (steps.at(-1).kind === "toolResult"
      || !steps.some(s => s.kind === "modelTurn" && s.content)) appendText(div, m.content);
  }
  return div;
}

// One compaction divider: everything before message `covered` now
// reaches the model only as the summary.
function compactionEl(s) {
  const d = document.createElement("details");
  d.className = "compaction";
  const sum = document.createElement("summary");
  sum.textContent = "Earlier messages summarized";
  if (s.createdAt) sum.title = `${new Date(s.createdAt).toLocaleString()} · messages 1–${s.covered} summarized`;
  d.appendChild(sum);
  const body = document.createElement("div");
  body.className = "sum-body";
  body.textContent = s.content || "";
  d.appendChild(body);
  return d;
}

function compactingEl() {
  const d = document.createElement("div");
  d.className = "compaction pending";
  const sum = document.createElement("summary");
  sum.textContent = "Summarizing earlier messages…";
  d.appendChild(sum);
  return d;
}


// (Re)place every compaction divider at the moment it happened: before
// the first loaded row created after it. A row without a timestamp
// (the reply still streaming) counts as after. One older than the
// loaded window waits for loadOlder to bring its spot in.
function placeSummaries() {
  log.querySelectorAll(".compaction").forEach((el) => el.remove());
  const rows = [...log.querySelectorAll(".msg")];
  for (const s of summaries) {
    const at = rows.find((r) => !r.dataset.created || Number(r.dataset.created) > s.createdAt);
    if (at) {
      if (at === rows[0] && loadedStart > 0) continue;
      log.insertBefore(compactionEl(s), at);
    } else if (rows.length) {
      log.appendChild(compactionEl(s));
    }
  }
  if (compacting) {
    const streaming = rows.find((r) => !r.dataset.created);
    log.insertBefore(compactingEl(), streaming || null);
  }
}

// Method names are <resource handle>_<camelCase method>. Use only
// the label saved with this call. Today's grants could be different.
const builtinTitles = new Map([
  ["expand", "Load tools"], ["blob_create", "Create file"],
  ["blob_view", "Read file"], ["blob_forget", "Release file"],
]);
function toolTitle(name, label) {
  if (builtinTitles.has(name)) return builtinTitles.get(name);
  const method = label ? name.split("_").at(-1) : name;
  const words = method.replace(/([a-z0-9])([A-Z])/g, "$1 $2").replace(/[_-]+/g, " ").trim();
  return words.replace(/\b[A-Z][a-z]+/g, s => s.toLowerCase()).replace(/^./, c => c.toUpperCase()) || "Tool";
}

// Keep arguments and arbitrary response text behind the disclosure.
// Summaries only expose bounded structural facts about the result.
function resultSummary(text, files, isError) {
  let data;
  try { data = JSON.parse(text); } catch { /* plain text result */ }
  const error = data?.error;
  if (data?.skipped === true && error) return ["skipped", "Skipped"];
  if (data?.outcomeUnknown === true && error) return ["unknown", "Unconfirmed"];
  // Mirrors agent-core's result_is_error for history and older providers.
  if (isError || data?.ok === false || (error != null && error !== false && error !== "")) return ["err", "Failed"];
  const count = (n, word) => n + " " + word + (n === 1 ? "" : word === "match" ? "es" : "s");
  if (data?.truncated === true) return ["ok", "Partial result"];
  if (typeof data?.tabId === "string" && Array.isArray(data.changedIds))
    return ["ok", count(data.changedIds.length, "object") + " changed"];
  if (files?.length) return ["ok", count(files.length, "file")];
  if (Number.isSafeInteger(data?.matches) && data.matches >= 0) return ["ok", count(data.matches, "match")];
  if (Array.isArray(data)) return ["ok", count(data.length, "result")];
  for (const key of ["matches", "results", "items", "entries", "tools"]) {
    if (Array.isArray(data?.[key])) return ["ok", count(data[key].length, key === "tools" ? "tool" : "result")];
  }
  return ["ok", "Completed"];
}

function newGroup(msg) {
  const group = element("details", "tools");
  const heading = element("summary", "group-title");
  group._title = element("span");
  group._counts = element("span", "counts");
  group._list = element("div", "calls");
  heading.append(icon("activity"), group._title, group._counts, icon("down"));
  heading.onclick = () => { group._manual = true; };
  group.append(heading, group._list);
  msg._body.append(group);
  msg._lastSeg = "tools";
  msg._curTools = group;
  return group;
}

function updateGroup(group) {
  const calls = group._list.children;
  const total = calls.length;
  const running = group._list.querySelectorAll(".running").length;
  const failed = group._list.querySelectorAll(".err").length;
  const unknown = group._list.querySelectorAll(".unknown").length;
  const skipped = group._list.querySelectorAll(".skipped").length;
  group.firstElementChild.hidden = total < 2;
  group._title.textContent = total + " tool calls";
  group._counts.textContent = [running && running + " running", failed && failed + " failed",
    unknown && unknown + " unconfirmed", skipped && skipped + " skipped"].filter(Boolean).join(" · ") || "Completed";
  group.classList.toggle("active", !!running);
  group.classList.toggle("issues", !!(failed || unknown));
  // Keep single calls and failures visible. A reader's own choice
  // always wins, even when other calls finish or the row is restored.
  if (!group._manual) group.open = total < 2 || !!running || !!failed || !!unknown || !!skipped
    || !!group.closest("[data-inflight]") || !!group.querySelector(".toolcall[open]");
}

function addTool(msg, ev, index, elapsed = 0) {
  const group = msg._lastSeg === "tools" ? msg._curTools : newGroup(msg);
  const badge = element("details", "toolcall running");
  badge.dataset.index = index;
  badge._group = group;
  badge._start = performance.now() - elapsed;
  const name = ev.toolName || "Tool";
  const title = toolTitle(name, ev.toolLabel);
  const summary = element("summary");
  badge._status = element("span", "status");
  badge._duration = element("span", "duration");
  badge._outcome = element("span", "outcome", "Running");
  const action = element("span", "tool-name", title);
  if (ev.toolLabel) action.append(element("span", "resource", ev.toolLabel.replaceAll("_", " ")));
  action.title = [title, ev.toolLabel].filter(Boolean).join(" · ");
  summary.append(badge._status, action, badge._outcome, badge._duration, icon("down"));
  badge._body = element("div", "tbody");
  badge._body.append(element("code", "method", name));
  badge.append(summary, badge._body);
  const args = ev.args || ev.toolArgs;
  if (args) badgeSection(badge, "Input", args);
  // Builtins run before external calls even if the model listed them
  // later. Display the same order as the eventual transcript.
  const next = [...group._list.children].find(b => Number(b.dataset.index) > index);
  group._list.insertBefore(badge, next || null);
  updateGroup(group);
  return badge;
}

// A tool call's args or result, made readable: JSON is indented, and
// a top-level string that spans lines (code_run's script and stdout)
// comes out of the JSON into its own block with real line breaks
// rather than "\n" escapes. Non-JSON text passes through as is.
// Returns [[tagSuffix, text], ...].
function prettyToolText(text) {
  let v;
  try { v = JSON.parse(text); } catch { return [["", text]]; }
  if (!v || typeof v !== "object") return [["", text]];
  const pulled = [];
  if (!Array.isArray(v)) {
    for (const [k, x] of Object.entries(v)) {
      if (typeof x === "string" && x.includes("\n")) {
        pulled.push([`.${k}`, x.replace(/\n$/, "")]);
        v[k] = "(below)";
      }
    }
  }
  return [["", JSON.stringify(v, null, 2)], ...pulled];
}

function badgeSection(badge, tag, text) {
  for (const [suffix, body] of prettyToolText(text)) {
    const t = document.createElement("span");
    t.className = "tag";
    t.textContent = tag + suffix;
    badge._body.appendChild(t);
    const pre = document.createElement("pre");
    pre.textContent = body;
    badge._body.appendChild(pre);
  }
}


function finishTool(badge, result, blobs, durationMs, isError) {
  if (!badge.classList.contains("running")) return;
  const [state, description] = resultSummary(result, blobs, isError);
  badge.className = "toolcall " + state;
  badge._outcome.textContent = description;
  badge._duration.textContent = durationMs ? fmtDur(durationMs) : "";
  if (state === "unknown") {
    badge._status.textContent = "?";
    const group = badge._group;
    if (!group._warning) {
      group._warning = element("div", "paused", "Check whether the action took effect before trying again.");
      group.after(group._warning);
    }
  } else badge._status.append(icon(state === "ok" ? "check" : state === "skipped" ? "lock" : "close"));
  badgeSection(badge, "Result", result || "(empty)");
  if (blobs?.length) badge._body.append(attachmentsEl(blobs));
  updateGroup(badge._group);
}

// One clock per visible conversation, including any concurrent calls.
// Timers are separate from the live region to avoid announcing every tick.
let clock;
function tickActivity() {
  clearTimeout(clock);
  const active = log.querySelector(".msg[data-inflight]");
  if (!active) return;
  const now = performance.now();
  for (const b of active.querySelectorAll(".toolcall.running")) {
    b._duration.textContent = Math.floor((now - b._start) / 1000) + "s";
  }
  const seconds = Math.floor((now - active._since) / 1000);
  active._elapsed.textContent = seconds > 0 && !active.querySelector(".running") ? seconds + "s" : "";
  clock = setTimeout(tickActivity, 1000);
}
function showPhase(el, phase) {
  el._lastPhase = phase;
  if (currentTask()?.status === "waiting") phase = "Waiting for approval";
  if (el._phase.textContent === phase) return;
  el._phase.textContent = phase;
  el._since = performance.now();
  if (el.isConnected) tickActivity();
}

// Append text to the current text segment and re-render the
// segment's markdown from its full accumulated text — constructs
// can span chunk boundaries (a code fence may open in one chunk and
// close three later), so incremental append can't work. Re-parses
// are throttled to one per animation frame.
function appendText(msgEl, text) {
  if (msgEl._lastSeg === "tools") {
    const seg = document.createElement("div");
    seg._raw = "";
    msgEl._body.appendChild(seg);
    msgEl._textEl = seg;
    msgEl._lastSeg = "text";
  }
  const seg = msgEl._textEl;
  seg._raw += text;
  if (!msgEl.isConnected) {
    renderBody(seg, msgEl._role, seg._raw);
    return;
  }
  if (seg._rafPending) return;
  seg._rafPending = true;
  requestAnimationFrame(() => {
    seg._rafPending = false;
    renderBody(seg, msgEl._role, seg._raw);
    if (msgEl.isConnected) followLatest();
  });
}

// A tool may finish before its siblings. Resolve by the provider's
// ordinal, falling back to the call ID for older providers.
function applyToolEvent(msg, ev, serverTime) {
  if (ev.phase !== "started" && ev.phase !== "finished") return;
  const calls = msg._badges;
  const key = ev.toolIndex ? "index:" + ev.toolIndex : "call:" + ev.callId;
  let badge = calls.get(key);
  if (!badge) {
    const elapsed = ev.at && serverTime ? Math.max(0, serverTime - ev.at) : 0;
    badge = addTool(msg, ev, ev.toolIndex || calls.size + 1, elapsed);
    calls.set(key, badge);
  }
  if (ev.phase === "finished") finishTool(badge, ev.result, ev.blobs, ev.durationMs, ev.isError);
  if (!msg.isConnected) return;
  const n = msg.querySelectorAll(".toolcall.running").length;
  showPhase(msg, n ? "Working" : "Waiting for next step");
  tickActivity();
  followLatest();
}

// Copy writes BOTH flavors when rich content is available: text/html
// (the rendered message, pastes rich into docs/editors) and
// text/plain (the raw markdown source, pastes clean into terminals
// and code). The paste target picks whichever it understands.
async function copyToClipboard(text, html) {
  try {
    if (html && navigator.clipboard && window.ClipboardItem) {
      await navigator.clipboard.write([new ClipboardItem({
        "text/plain": new Blob([text], { type: "text/plain" }),
        "text/html": new Blob([html], { type: "text/html" }),
      })]);
      return true;
    }
  } catch { /* fall through to plain text */ }
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch { return false; }
}


function addCopyBtn(el, getText, getHtml, label = "Copy") {
  const btn = iconButton("copy", label, async () => {
    const ok = await copyToClipboard(getText(), getHtml?.());
    btn.dataset.result = ok ? "ok" : "error";
    btn.title = ok ? "Copied" : "Copy failed";
    $("announcer").textContent = btn.title;
    btn.replaceChildren(icon(ok ? "check" : "close"));
    setTimeout(() => {
      btn.replaceChildren(icon("copy"));
      btn.title = label;
      delete btn.dataset.result;
    }, 1600);
  });
  btn.classList.add("copybtn");
  el.append(btn);
  return btn;
}
function msgRawText(div) {
  return [...div._body.children].filter(ch => ch._raw != null).map(ch => ch._raw).filter(Boolean).join("\n\n");
}
function msgHtml(div) {
  return [...div._body.children].filter(ch => ch._raw != null).map(ch => {
    if (!ch.classList.contains("md")) return "<p>" + escapeHtml(ch.textContent).replace(/\n/g, "<br>") + "</p>";
    const clone = ch.cloneNode(true);
    clone.querySelectorAll(".copybtn").forEach(btn => btn.remove());
    return clone.innerHTML;
  }).join("");
}

function fmtBytes(n) {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${Math.round(n / 1024)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

// A message's time, Slack-style ("3:42 PM"); empty for messages
// stored before timestamps existed (createdAt 0/absent).
function fmtTime(ms) {
  if (!ms) return "";
  return new Date(ms).toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
}

function fmtDur(ms) {
  if (ms < 1000) return ms + " ms";
  const s = ms / 1000;
  if (s < 10) return `${(Math.round(s * 10) / 10)}s`;
  if (s < 60) return `${Math.round(s)}s`;
  return `${Math.floor(s / 60)}m ${Math.round(s % 60)}s`;
}


function makeMsgEl(role, text, author, authorId, attachments, model, createdAt, durationMs) {
  const mine = role === "user" && authorId && authorId === me.userId;
  const name = mine ? "You" : roleLabel(role, author);
  const div = element("article", "msg " + role + (mine ? " mine" : ""));
  if (createdAt) div.dataset.created = createdAt;
  if (!mine) div.append(avatar(role === "assistant", role === "assistant" ? actsAs : authorId, name));
  const body = div._body = element("div", "mbody");
  const head = element("div", "mhead");
  const time = element("span", "time", fmtTime(createdAt));
  if (createdAt) time.title = new Date(createdAt).toLocaleString();
  head.append(element("span", "name", name), time);
  if (role === "assistant") {
    const meta = [model, durationMs && fmtDur(durationMs)].filter(Boolean).join(" · ");
    const info = element("span", "model", meta);
    info.title = meta;
    head.append(info);
  }
  addCopyBtn(head, () => msgRawText(div), () => msgHtml(div), "Copy message");
  const segment = div._textEl = element("div");
  segment._raw = text || "";
  renderBody(segment, role, segment._raw);
  body.append(head, segment);
  if (attachments?.length) body.append(attachmentsEl(attachments));
  div.append(body);
  div._role = role;
  div._lastSeg = "text";
  return div;
}
function attachmentsEl(attachments) {
  const wrap = element("div", "atts");
  for (const a of attachments) {
    const full = a.data ? `data:${a.mimeType};base64,${a.data}` : a.url;
    if (!full) continue;
    if (a.mimeType.startsWith("image/")) {
      const preview = element("button");
      const img = element("img");
      img.loading = "lazy";
      img.alt = a.fileName || "Attached image";
      img.src = a.thumb ? "data:image/jpeg;base64," + a.thumb : full;
      preview.append(img);
      preview.onclick = () => {
        const photo = $("lightbox").querySelector("img");
        photo.src = full;
        photo.alt = img.alt;
        $("lightbox").showModal();
      };
      wrap.append(preview);
    } else {
      const file = element("a", "filechip");
      file.href = full;
      file.download = a.fileName || "attachment";
      file.append(icon("file"), file.download + (a.bytes ? " · " + fmtBytes(a.bytes) : ""));
      wrap.append(file);
    }
  }
  return wrap;
}
$("lightbox").onclick = () => $("lightbox").close();

// Follow replies only while the reader is at the bottom. ResizeObserver
// also covers arriving previews, composer growth and the mobile keyboard.
let follow = true, loadingOlder = false, view = 0, revision = 0;
function followLatest() {
  if (follow) scroll.scrollTop = scroll.scrollHeight;
  $("jump").hidden = follow || scroll.scrollHeight <= scroll.clientHeight + 50;
}
// Expansion is a reading gesture. Keep the selected call on screen.
log.addEventListener("click", event => {
  const details = event.target.closest("summary")?.parentElement;
  if (!details) return;
  if (!details.open) follow = false;
  requestAnimationFrame(() => {
    if (scroll.scrollHeight <= scroll.clientHeight + 50) follow = true;
    followLatest();
  });
});
const resize = new ResizeObserver(followLatest);
resize.observe(log);
resize.observe(scroll);
$("jump").onclick = () => { follow = true; followLatest(); };
scroll.addEventListener("scroll", () => {
  follow = scroll.scrollHeight - scroll.clientHeight - scroll.scrollTop < 52;
  $("jump").hidden = follow;
  if (scroll.scrollTop < 65 && !follow) loadOlder();
});
function olderNotice() {
  const button = element("button", "older", "Load earlier messages");
  button.onclick = loadOlder;
  return button;
}
async function loadOlder() {
  if (loadingOlder || !loadedStart || !current.loaded) return;
  const token = view;
  const notice = log.querySelector(".older");
  if (!notice) return;
  loadingOlder = true;
  notice.disabled = true;
  notice.textContent = "Loading…";
  try {
    const before = loadedStart;
    const c = await json(api(current.id) + `?before=${before}&limit=${WINDOW}`);
    if (token !== view || before !== loadedStart) return;
    const steps = groupSteps(c.steps);
    const rows = c.messages.map((m, i) => renderRow(m, c.start + i, steps));
    const height = scroll.scrollHeight;
    notice.after(...rows);
    loadedStart = c.start;
    if (!loadedStart) notice.remove();
    else notice.textContent = "Load earlier messages";
    updateComposer();
    placeSummaries();
    scroll.scrollTop += scroll.scrollHeight - height;
  } catch {
    notice.textContent = "Couldn’t load earlier messages. Retry";
  } finally {
    notice.disabled = false;
    if (token === view) loadingOlder = false;
  }
}

function inflightRow() {
  let el = log.querySelector(".msg[data-inflight]");
  if (!el) {
    el = makeMsgEl("assistant", "", "", "", null, "", 0);
    el.dataset.inflight = "1";
    el._badges = new Map();
    const phase = element("span", "thinking");
    el._phase = element("span");
    el._phase.setAttribute("role", "status");
    el._elapsed = element("span", "duration");
    phase.append(el._phase, el._elapsed);
    el.querySelector(".name").after(phase);
    log.append(el);
    showPhase(el, "Waiting for response");
    updateWelcome();
    placeSummaries();
    followLatest();
  }
  return el;
}
function applyProgress(el, ev, serverTime) {
  if (ev.t === "chunk" && ev.d) {
    if (!el.querySelector(".running")) showPhase(el, "Responding");
    appendText(el, ev.d);
  }
  if (ev.t === "tool") applyToolEvent(el, ev.d || {}, serverTime);
}

// A refresh replaces an in-flight row with the saved trace (or a
// snapshot during reconnect). Keep the reader's disclosures and focus.
function restoreActivity(previous, row, focus) {
  if (!previous || !row) return;
  const saved = new Map([...previous.querySelectorAll(".toolcall")].map(b => [b.dataset.index, b]));
  for (const badge of row.querySelectorAll(".toolcall")) {
    const old = saved.get(badge.dataset.index);
    if (!old || old.querySelector(".method").textContent !== badge.querySelector(".method").textContent) continue;
    badge.open = old.open;
    const group = badge._group;
    if (old._group._manual) {
      group._manual = true;
      group.open = old._group.open;
    } else if (old.open) group.open = true;
    if (old.firstElementChild === focus) badge.firstElementChild.focus({preventScroll: true});
    if (old._group.firstElementChild === focus) group.firstElementChild.focus({preventScroll: true});
  }
}

// Committed rows are immutable. Reuse them across reconnects to keep
// earlier pages, expanded calls, selection and the reader's position.
async function refreshLog() {
  const token = view, request = ++revision;
  const chat = current;
  try {
    const c = await json(api(chat.id) + `?limit=${WINDOW}`);
    if (view !== token || request !== revision) return;
    const initial = !chat.loaded;
    const previous = log.querySelector("[data-inflight]");
    const focus = document.activeElement;
    const tail = [...log.querySelectorAll(".msg[data-idx]")].at(-1);
    const gap = c.start > Number(tail?.dataset.idx ?? -1) + 1;
    if (initial || gap) {
      log.replaceChildren();
      loadedStart = c.start;
      if (loadedStart) log.append(olderNotice());
    }
    log.querySelectorAll(".msg:not([data-idx])").forEach(row => row.remove());
    const steps = groupSteps(c.steps);
    const last = initial || gap ? -1 : Number(tail?.dataset.idx ?? -1);
    let replacement;
    c.messages.forEach((m, i) => {
      if (c.start + i <= last) return;
      const row = renderRow(m, c.start + i, steps);
      log.append(row);
      if (m.role === "assistant") replacement ??= row;
    });
    summaries = c.summaries || [];
    compacting = !!c.compacting;
    chat.loaded = true;
    chat.inFlight = !!c.inFlight;
    if (c.inFlight) {
      const el = inflightRow();
      for (const ev of c.inFlight) applyProgress(el, ev, c.serverTime);
      replacement ??= el;
    }
    restoreActivity(previous, replacement, focus);
    setTitle(c.title);
    placeSummaries();
    updateWelcome();
    updateComposer();
    followLatest();
    banner("", null);
    if ($("diagnostics").open) refreshDiag();
  } catch {
    if (view !== token || request !== revision) return;
    if (!chat.loaded) log.replaceChildren();
    banner("Couldn’t refresh the conversation.", refreshLog);
  }
}

function subscribeEvents() {
  const vis = document.hidden ? "0" : "1";
  const token = view;
  events = new EventSource(api(current.id) + `/events?clientId=${clientId}&visible=${vis}`);
  const listen = (type, callback) => {
    events.addEventListener(type, e => {
      if (token !== view) return;
      let data;
      if (e.data) {
        try { data = JSON.parse(e.data); } catch { return; }
      }
      callback(data);
    });
  };
  let opened = false;
  const locallyStreaming = () => current.sending && current.sendView === view;
  listen("open", () => {
    $("connection").hidden = true;
    loadTasks();
    if (opened && !locallyStreaming()) refreshLog();
    opened = true;
  });
  listen("error", () => { $("connection").hidden = false; });
  listen("message", m => {
    // The sender's private stream reconciles against the same durable
    // window on completion. Other tabs get the tool trace from it too.
    if (locallyStreaming()) {
      // Steering arrives on the shared stream, never on the local
      // response. Keep it provisional just like the optimistic message.
      if (m.role === "user") {
        log.insertBefore(makeMsgEl("user", m.content, m.author, m.authorId, m.attachments,
          "", m.createdAt), log.querySelector("[data-inflight]"));
        followLatest();
      }
      return;
    }
    if (m.role === "assistant" || !current.loaded) {
      refreshLog();
      return;
    }
    if (m.idx != null && log.querySelector(`.msg[data-idx="${m.idx}"]`)) return;
    log.insertBefore(renderRow(m, m.idx, {}), log.querySelector("[data-inflight]"));
    updateWelcome();
    followLatest();
  });
  listen("title", data => setTitle(data.title));
  listen("tasks", loadTasks);
  listen("turn_start", () => {
    if (locallyStreaming() || !current.loaded) return;
    current.inFlight = true;
    updateComposer();
    inflightRow();
  });
  listen("progress", ev => {
    if (!locallyStreaming() && current.loaded) applyProgress(inflightRow(), ev);
  });
  listen("summary", s => {
    compacting = false;
    if (!summaries.some(other => other.seq === s.seq)) summaries.push(s);
    placeSummaries();
  });
  listen("compacting", () => { compacting = true; placeSummaries(); });
  listen("compaction_failed", () => { compacting = false; placeSummaries(); });
  listen("tools", () => {
    // The broadcast covers shared tools. Reload this thread's complete
    // list so its per-turn tools keep their names and descriptions too.
    loadTools();
    if (!connected) loadModels();
  });
}
document.addEventListener("visibilitychange", () => {
  if (!current) return;
  json("/api/visibility", "POST", { clientId, visible: !document.hidden }).catch(() => {});
  if (!document.hidden && !current.sending) {
    refreshLog();
    loadModels();
  }
});


function autoGrowInput() {
  input.style.height = "auto";
  input.style.height = input.scrollHeight + "px";
}
function updateComposer() {
  if (!current) return;
  const { loaded, sending, inFlight, locked, files } = current;
  const reading = files.some(a => a.data == null);
  input.disabled = !canRun || !loaded;
  input.readOnly = !!locked;
  $("newChat").disabled = (!canEdit && !canRun) || !loaded;
  $("attachBtn").disabled = !canRun || !loaded || !!locked || files.length >= 8;
  $("busy").textContent = reading ? "Reading files…" : "";
  const active = currentTask();
  const pending = log.querySelector(".msg[data-inflight]");
  if (pending?._lastPhase) showPhase(pending, pending._lastPhase);
  for (const button of log.querySelectorAll(".retry-call")) {
    button.disabled = !!active || sending || inFlight || !connected || selecting;
  }
  sendBtn.disabled = !canRun || !connected || !loaded || sending || inFlight || active || reading || selecting
    || (!input.value.trim() && !files.length);
}
function writeDraft(text) {
  if (!current || !canRun || current.locked || !current.loaded) return;
  input.value = current.text = text;
  input.focus();
  autoGrowInput();
  updateComposer();
}
$("starters").onclick = event => {
  const prompt = event.target.closest("button")?.dataset.prompt;
  if (prompt) writeDraft(input.value ? input.value + "\n" + prompt : prompt);
};
input.oninput = () => {
  current.text = input.value;
  autoGrowInput();
  updateComposer();
};
input.onkeydown = event => {
  if (event.key === "Enter" && !event.shiftKey && !event.isComposing && event.keyCode !== 229) {
    event.preventDefault();
    if (!event.repeat && !sendBtn.disabled) send();
  }
};
sendBtn.onclick = () => send();

const MAX_ATTACHMENT_BYTES = 8 * 1024 * 1024;
function typeAccepted(type) {
  return (
    type.startsWith("image/") ||
    type === "application/pdf" ||
    type.startsWith("text/") ||
    ["application/json", "application/xml", "application/yaml", "application/x-yaml",
     "application/toml", "application/javascript", "application/csv",
     "", "application/octet-stream"].includes(type)
  );
}

// Thumbnail sizing: images whose base64 outweighs THUMB_SKIP_B64
// get a small JPEG preview generated here in the composer. The
// server keeps the thumb with the message and inlines it in history
// fetches (the full bytes only ever travel by blob URL, on click) —
// smaller originals skip the thumb and just lazy-load whole.
const THUMB_MAX_DIM = 320;
const THUMB_SKIP_B64 = 64 * 1024;

// Downscale an image data URL to a JPEG preview (bare base64, no
// data: prefix). "" when the image can't be decoded — the log then
// lazy-loads the real blob instead.
async function makeThumb(dataUrl) {
  try {
    const img = new Image();
    await new Promise((res, rej) => {
      img.onload = res;
      img.onerror = rej;
      img.src = dataUrl;
    });
    const scale = Math.min(1, THUMB_MAX_DIM / Math.max(img.width || 1, img.height || 1));
    const canvas = document.createElement("canvas");
    canvas.width = Math.max(1, Math.round(img.width * scale));
    canvas.height = Math.max(1, Math.round(img.height * scale));
    canvas.getContext("2d").drawImage(img, 0, 0, canvas.width, canvas.height);
    return canvas.toDataURL("image/jpeg", 0.75).split(",", 2)[1] || "";
  } catch {
    return "";
  }
}


function renderPending() {
  const chat = current;
  const pending = $("pending");
  pending.replaceChildren();
  for (const file of chat.files) {
    const chip = element("span", "pchip");
    if (file.mimeType.startsWith("image/") && file.data) {
      const img = element("img");
      img.alt = "";
      img.src = file.thumb ? "data:image/jpeg;base64," + file.thumb : `data:${file.mimeType};base64,${file.data}`;
      chip.append(img);
    } else chip.append(icon("file"));
    const name = file.fileName || "Attachment";
    const remove = iconButton("close", "Remove " + name, () => {
      chat.files = chat.files.filter(a => a !== file);
      renderPending();
    });
    remove.classList.add("px");
    remove.disabled = !!chat.locked;
    chip.append(element("span", "pname", name), remove);
    pending.append(chip);
  }
  updateComposer();
}

// Reserve each spot before the asynchronous reads. Preserve the user's
// file order even if thumbnailing finishes after a conversation switch.
function addFiles(files) {
  const chat = current;
  if (!canRun || !chat?.loaded || chat.locked) return;
  report("");
  for (const file of files) {
    if (chat.files.length >= 8) { report("You can attach up to 8 files per message."); break; }
    if (!typeAccepted(file.type)) { report("Choose images, PDFs or text files."); continue; }
    if (file.size > MAX_ATTACHMENT_BYTES) { report(file.name + " exceeds the 8 MB file limit."); continue; }
    const entry = { fileName: file.name, mimeType: file.type };
    chat.files.push(entry);
    const reader = new FileReader();
    reader.onload = async () => {
      const data = String(reader.result).split(",", 2)[1] || "";
      if (file.type.startsWith("image/") && data.length > THUMB_SKIP_B64) {
        entry.thumb = await makeThumb(reader.result);
      }
      entry.data = data;
      if (current === chat) renderPending();
    };
    reader.onerror = () => {
      chat.files = chat.files.filter(a => a !== entry);
      report("Couldn’t read " + file.name + ".", chat);
      if (current === chat) renderPending();
    };
    reader.readAsDataURL(file);
  }
  renderPending();
}
$("attachBtn").onclick = () => fileInput.click();
fileInput.onchange = () => { addFiles(fileInput.files); fileInput.value = ""; };
input.onpaste = event => {
  if (event.clipboardData.files.length) {
    event.preventDefault();
    addFiles(event.clipboardData.files);
  }
};
document.ondragover = event => {
  if (!event.dataTransfer.types.includes("Files")) return;
  event.preventDefault();
  $("composer").classList.add("drag");
};
document.ondragleave = event => {
  if (!event.relatedTarget) $("composer").classList.remove("drag");
};
document.ondrop = event => {
  $("composer").classList.remove("drag");
  if (!event.dataTransfer.files.length) return;
  event.preventDefault();
  if (!document.querySelector("dialog[open]")) addFiles(event.dataTransfer.files);
};

async function consumeSse(stream, assistantEl) {
  const reader = stream.getReader();
  const decoder = new TextDecoder();
  let buf = "";
  while (true) {
    const { done, value } = await reader.read();
    if (done) throw new Error("Interrupted stream");
    buf += decoder.decode(value, { stream: true });
    // SSE events end with a blank line. Split on "\n\n".
    let sep;
    while ((sep = buf.indexOf("\n\n")) !== -1) {
      const raw = buf.slice(0, sep);
      buf = buf.slice(sep + 2);
      let eventName = "message";
      const dataLines = [];
      for (const line of raw.split("\n")) {
        if (line.startsWith("event: ")) eventName = line.slice(7);
        else if (line.startsWith("data: ")) dataLines.push(line.slice(6));
      }
      const data = dataLines.join("\n");
      if (eventName === "done") {
        // The turn is over. Return rather than waiting for
        // stream EOF: the body only closes when every server-side
        // clone of the channel drops, and a provider that holds its
        // sink caps past the turn (llm-fake does) would otherwise
        // wedge the send button forever.
        reader.cancel().catch(() => {});
        return;
      }
      if (eventName === "tool") {
        // Live per-tool-call status (started/finished), keyed by
        // callId — rendered as badges on the streaming message.
        let ev;
        try { ev = JSON.parse(data); } catch { continue; }
        applyProgress(assistantEl, { t: "tool", d: ev });
        continue;
      }
      if (eventName === "error") {
        appendText(assistantEl, `\n\n[error: ${data}]`);
        reader.cancel().catch(() => {});
        return;
      }
      applyProgress(assistantEl, { t: "chunk", d: data });
    }
  }
}

// Keep the draft until the server accepts the send. After that, allow
// typing the next message without starting a second turn on Enter.
async function send(retry = null) {
  if ((!retry && sendBtn.disabled) || !canRun || currentTask() || current.sending || current.inFlight) return;
  const chat = current;
  const content = input.value.trim(), attachments = chat.files;
  chat.sendView = view;
  chat.sending = chat.locked = true;
  clearTimeout(taskTimer);
  taskTimer = setTimeout(loadTasks, 1500);
  ++revision;
  report("");
  renderPending();
  follow = true;
  log.append(makeMsgEl("user", retry ? "Retry the failed " + retry.name + " call." : content,
    me.displayName, me.userId, retry ? [] : attachments, "", Date.now()));
  const assistant = inflightRow();
  try {
    const response = await fetch(api(chat.id) + "/send", {
      method: "POST",
      headers: { "content-type": "application/json", accept: "text/event-stream" },
      body: JSON.stringify({ clientId, interactive:true, ...(retry ?
        {retry:{message:retry.message,step:retry.step}} : {content,attachments}) }),
    });
    if (!response.ok) {
      const data = await response.json().catch(() => ({}));
      const error = data.error === "llm not bound" ? "No model connected. Check the connection before sending again."
        : data.error || "Couldn’t send this message. Check the conversation before retrying.";
      report(error, chat);
      return;
    }
    chat.locked = false;
    if (!retry) {
      chat.text = "";
      chat.files = [];
    }
    loadTasks();
    if (current === chat) {
      if (!retry) input.value = "";
      autoGrowInput();
      renderPending();
    }
    if (response.headers.get("content-type")?.includes("text/event-stream")) {
      await consumeSse(response.body, assistant);
    } else await response.json();
  } catch {
    report(chat.locked ? "Couldn’t confirm delivery. Check the conversation before sending again."
      : "The stream was interrupted. The agent may still be working.", chat);
  } finally {
    chat.sending = chat.locked = false;
    loadTasks();
    if (current === chat) {
      renderPending();
      await refreshLog();
      loadModels();
    } else if (!chat.error) {
      chat.unread = true;
      updateUnread();
      $("announcer").textContent = "New reply in " + chatTitle(chat);
      if ($("history").open) loadHistory();
    }
  }
}


let modelRequest = 0, savedModel = "";
async function loadModels() {
  if (selecting) return;
  const request = ++modelRequest;
  try {
    const data = await json("/api/models");
    if (request !== modelRequest) return;
    connected = data.connected !== false;
    $("modelNotice").hidden = !canEdit || connected;
    renderModels(data.models || [], data.selected || "", data.recents || []);
    savedModel = modelSelect.value;
    $("model").hidden = modelSelect.hidden;
    modelSelect.disabled = !canEdit;
    updateComposer();
  } catch {
    if (current && canEdit && !current.error) report("Couldn’t load the model list. Reopen settings to retry.");
  }
}
$("modelNotice").querySelector("button").onclick = loadModels;
function modelOption(m) {
  const o = document.createElement("option");
  o.value = m.id;
  o.textContent = m.displayName || m.id;
  return o;
}

function renderModels(models, selected, recents) {
  modelSelect.innerHTML = "";
  if (models.length === 0) { modelSelect.hidden = true; return; }
  modelSelect.hidden = false;
  const byId = Object.create(null);
  for (const m of models) byId[m.id] = m;

  // Recent group: resolve recent ids (most-recent first) to known models.
  const recentModels = recents.map((id) => byId[id]).filter(Boolean);
  if (recentModels.length) {
    const og = document.createElement("optgroup");
    og.label = "Recent";
    for (const m of recentModels) og.appendChild(modelOption(m));
    modelSelect.appendChild(og);
  }

  // Then group by provider, preserving first-seen order.
  const groups = Object.create(null);
  const order = [];
  for (const m of models) {
    const p = m.provider || "Other";
    if (!groups[p]) { groups[p] = []; order.push(p); }
    groups[p].push(m);
  }
  for (const p of order) {
    const og = document.createElement("optgroup");
    og.label = p;
    for (const m of groups[p]) og.appendChild(modelOption(m));
    modelSelect.appendChild(og);
  }

  if (selected && !byId[selected]) modelSelect.append(modelOption({ id: selected }));
  modelSelect.value = selected || models[0].id;
}

modelSelect.onchange = async () => {
  if (!canEdit || selecting) return;
  selecting = modelSelect.disabled = true;
  ++modelRequest;
  updateComposer();
  try {
    const data = await json("/api/models/select", "PUT", { model: modelSelect.value });
    savedModel = data.selected;
  } catch {
    modelSelect.value = savedModel;
    report("Couldn’t change models. Your previous selection is still in use.");
  } finally {
    modelSelect.disabled = selecting = false;
    updateComposer();
  }
};

let tools = [], toolsRequest = 0;
function setTools(caps) {
  ++toolsRequest;
  tools = caps;
  $("toolsCount").hidden = false;
  $("toolsCount").textContent = tools.reduce((n, c) => n + (c.tools || []).length, 0);
  if ($("tools").open) renderTools();
}
async function loadTools() {
  if (!current) return;
  const token = ++toolsRequest;
  try {
    const data = await json("/api/tools?conversation=" + encodeURIComponent(current.id));
    if (token === toolsRequest) setTools(data.caps || []);
  } catch {
    if (token === toolsRequest) errorWithRetry($("toolsList"), "Couldn’t load tools.", loadTools);
  }
}
function renderTools() {
  const list = $("toolsList");
  list.replaceChildren();
  const term = $("filter").value.trim().toLowerCase();
  for (const cap of tools) {
    const label = cap.label || cap.handle || cap.interface;
    const matches = (cap.tools || []).filter(t =>
      [label, cap.interface, t.name, t.description].join(" ").toLowerCase().includes(term));
    if (!matches.length) continue;
    const heading = element("h3", "caphead", label);
    if (cap.interface !== label) heading.append(element("small", "", cap.interface));
    list.append(heading);
    for (const t of matches) {
      const item = element(canRun ? "button" : "div", "tool");
      item.append(element("strong", "", t.name));
      if (t.description) item.append(element("small", "", t.description));
      if (canRun) {
        item.disabled = !current?.loaded || !!current.locked;
        item.onclick = () => {
          $("tools").close();
          const prompt = input.value.trim() ? input.value + " (use " + t.name + ")" : "Use " + t.name + " to ";
          writeDraft(prompt);
        };
      }
      list.append(item);
    }
  }
  if (!list.childElementCount) {
    list.append(element("p", "empty", term ? "No matching tools."
      : "No tools connected yet. An owner can grant access from Agents or Connect grains in the shell."));
  }
}
$("toolsBtn").onclick = () => {
  $("filter").value = "";
  $("tools").showModal();
  renderTools();
  loadTools();
};
$("filter").oninput = renderTools;

const reviewTools = $("reviewTools");
function updateReviewHint() {
  $("reviewHint").textContent = reviewTools.checked
    ? "Ask before actions and retries. Selected reads, web searches and web fetches still run automatically."
    : "The agent can read and make changes with its granted tools without asking.";
}
reviewTools.onchange = updateReviewHint;
const setPrefsEnabled = enabled => {
  personalityInput.disabled = maxStepsInput.disabled = !enabled || !canEdit;
  reviewTools.disabled = !enabled || !canRun;
  $("savePersonality").disabled = !enabled || (!canEdit && !canRun);
};
$("settingsBtn").onclick = async () => {
  if (!me) return;
  $("settings").showModal();
  loadModels();
  setPrefsEnabled(false);
  $("toolReview").hidden = !canRun;
  $("savePersonality").hidden = !canEdit && !canRun;
  $("settingsMsg").textContent = "Loading…";
  try {
    const settings = await json("/api/settings");
    personalityInput.value = settings.personality || "";
    maxStepsInput.value = settings.maxSteps || 0;
    reviewTools.checked = reviewTools.defaultChecked = settings.reviewTools === true;
    updateReviewHint();
    setPrefsEnabled(true);
    $("settingsMsg").textContent = canEdit || canRun ? "" : "Settings are read-only";
  } catch { $("settingsMsg").textContent = "Couldn’t load settings. Reopen to retry."; }
};
$("preferences").onsubmit = async e => {
  e.preventDefault();
  if ($("savePersonality").disabled) return;
  setPrefsEnabled(false);
  $("settingsMsg").textContent = "Saving…";
  try {
    const changes = {};
    if (canEdit) {
      changes.personality = personalityInput.value;
      changes.maxSteps = Number(maxStepsInput.value);
    }
    // Saving instructions from an older tab must not silently turn off review.
    if (canRun && reviewTools.checked !== reviewTools.defaultChecked) {
      changes.reviewTools = reviewTools.checked;
    }
    if (Object.keys(changes).length) await json("/api/settings", "PUT", changes);
    $("settingsMsg").textContent = "";
    $("settings").close();
    $("announcer").textContent = "Chat settings saved.";
  } catch { $("settingsMsg").textContent = "Couldn’t save settings. Try again."; }
  finally { setPrefsEnabled(true); }
};

async function refreshDiag() {
  if (!current) return;
  const token = view;
  diag.replaceChildren(element("p", "empty", "Loading diagnostics…"));
  try {
    const data = await json(api(current.id));
    if (view === token) renderDiagnostics(data);
  } catch {
    if (view === token) errorWithRetry(diag, "Couldn’t load diagnostics.", refreshDiag);
  }
}
$("tabDiag").onclick = () => {
  if (!current) return;
  $("diagnostics").showModal();
  refreshDiag();
};
$("refreshDiag").onclick = refreshDiag;

// One prompt/step block: a tag line + <pre> body + copy button.
function diagItem(tagText, bodyText) {
  const it = document.createElement("div");
  it.className = "item";
  const tag = document.createElement("span");
  tag.className = "tag";
  tag.textContent = tagText;
  it.appendChild(tag);
  const pre = document.createElement("pre");
  pre.textContent = bodyText;
  it.appendChild(pre);
  addCopyBtn(it, () => bodyText);
  return it;
}

function diagHeading(body, text) {
  const h = document.createElement("h4");
  h.textContent = text;
  body.appendChild(h);
}

// The diagnostics pane: one collapsible section per agent turn with
// the full recorded prompt (the reconstructed provider preamble, the
// tool set offered, then every message this grain sent — system
// briefings, the live compaction summary, and the verbatim tail) and
// that turn's step trace; then the compaction-summary history.
function renderDiagnostics(c) {
  diag.innerHTML = "";
  if (!c) return;
  const stepsByMsg = {};
  for (const s of c.steps || []) {
    (stepsByMsg[s.messageIdx] = stepsByMsg[s.messageIdx] || []).push(s);
  }
  const ctxByMsg = {};
  for (const t of c.contexts || []) ctxByMsg[t.messageIdx] = t;
  const turnIdxs = [...new Set([
    ...Object.keys(stepsByMsg).map(Number),
    ...Object.keys(ctxByMsg).map(Number),
  ])].sort((a, b) => a - b);
  const summaries = c.summaries || [];

  if (turnIdxs.length === 0 && summaries.length === 0) {
    const p = document.createElement("div");
    p.className = "empty";
    p.textContent = "Prompts and tool calls will appear here after the first reply.";
    diag.appendChild(p);
    return;
  }

  turnIdxs.reverse().forEach((mi, index) => {
    const n = turnIdxs.length - index - 1;
    const t = ctxByMsg[mi];
    const d = t && t.data && typeof t.data === "object" ? t.data : null;
    const steps = stepsByMsg[mi] || [];
    const det = document.createElement("details");
    det.className = "debug";
    if (n === turnIdxs.length - 1) det.open = true;
    const sum = document.createElement("summary");
    const bits = [`Turn ${n + 1}`];
    if (d) bits.push(`${(d.messages || []).length} prompt messages`);
    bits.push(`${steps.length} ${steps.length === 1 ? "step" : "steps"}`);
    if (d && d.model) bits.push(d.model);
    sum.append(bits.join(" · "), icon("down"));
    det.appendChild(sum);
    const body = document.createElement("div");
    body.className = "dbody";

    if (d) {
      diagHeading(body, "Prompt sent to the agent");
      if (d.basePrompt) {
        body.appendChild(diagItem(
          "system · agent operating manual (reconstructed — the provider's loop prepends this)",
          d.basePrompt));
      }
      const caps = d.tools || [];
      if (caps.length) {
        const lines = caps.map((cap) => {
          const names = (cap.tools || []).map((t2) => t2.name).join(", ");
          return `${cap.handle || cap.label || cap.interface} (${cap.interface}): ${names || "(no tools lowered)"}`;
        });
        body.appendChild(diagItem(
          `tools offered · ${caps.length} ${caps.length === 1 ? "capability" : "capabilities"} (the provider also briefs the model on these cap-refs)`,
          lines.join("\n")));
      }
      for (const m of d.messages || []) {
        let tag = m.role;
        const atts = m.attachments || [];
        if (atts.length) {
          tag += ` · ${atts.length} attachment${atts.length === 1 ? "" : "s"}: ` +
            atts.map((a) => a.fileName || a.mimeType).join(", ");
        }
        body.appendChild(diagItem(tag, m.content));
      }
    } else {
      const p = document.createElement("div");
      p.className = "empty";
      p.textContent = "No prompt snapshot was recorded for this turn.";
      body.appendChild(p);
    }

    if (steps.length) {
      diagHeading(body, "Agent steps (model turns + tool inputs / outputs)");
      for (const s of steps) {
        let label, detail;
        if (s.kind === "toolResult") {
          label = ["Tool", s.toolLabel, s.toolName, resultSummary(s.content, s.blobs)[1],
            s.durationMs && fmtDur(s.durationMs)].filter(Boolean).join(" · ");
          const block = (tag, text) => prettyToolText(text)
            .map(([suffix, body]) => `${tag}${suffix}:\n${body}`).join("\n");
          const args = s.toolArgs ? `${block("args", s.toolArgs)}\n` : "";
          detail = `${args}${block("result", s.content)}`;
        } else {
          label = "Model turn";
          detail = s.content || "(tool call only)";
        }
        const it = diagItem(label, detail);
        if (s.blobs && s.blobs.length) it.appendChild(attachmentsEl(s.blobs));
        body.appendChild(it);
      }
    }

    det.appendChild(body);
    diag.appendChild(det);
  });

  if (summaries.length) {
    const det = document.createElement("details");
    det.className = "debug";
    const sum = document.createElement("summary");
    sum.textContent = `Conversation summaries · ${summaries.length} ${summaries.length === 1 ? "version" : "versions"}`;
    det.appendChild(sum);
    const body = document.createElement("div");
    body.className = "dbody";
    for (const s of summaries) {
      body.appendChild(diagItem(
        `summary v${s.seq} · folds first ${s.covered} message${s.covered === 1 ? "" : "s"}`,
        s.content));
    }
    det.appendChild(body);
    diag.appendChild(det);
  }
}

initTasks();
start();
