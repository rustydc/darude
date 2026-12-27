"use strict";

// The event stream carries invalidations only. Task details, control
// rights and single-use decision IDs come from the authenticated GET.
let taskRows = [], taskVersion = 0, taskTimer;
const taskStatus = {
  running: "Running", waiting: "Needs approval", stopping: "Stopping",
  completed: "Completed", issues: "Review results", paused: "Step limit reached",
  stopped: "Stopped", interrupted: "Interrupted", failed: "Failed",
};
const isActive = t => ["running", "waiting", "stopping"].includes(t.status);
const currentTask = () => taskRows.find(t => t.conversation === current?.id && isActive(t));

async function loadTasks() {
  const version = ++taskVersion;
  clearTimeout(taskTimer);
  try {
    const rows = await json("/api/tasks");
    if (version !== taskVersion) return;
    const previous = currentTask();
    taskRows = rows;
    if (previous && !currentTask() && current.inFlight && !current.sending) refreshLog();
    const active = rows.filter(isActive);
    const waiting = active.filter(t => t.review);
    $("taskCount").hidden = !active.length;
    $("taskCount").textContent = waiting.length || active.length;
    $("tasksBtn").classList.toggle("attention", waiting.length > 0);
    $("tasksBtn").title = waiting.length ? "Tasks waiting for your approval" : "Tasks";
    renderTaskBar();
    if ($("tasks").open) renderTasks();
    if ($("approval").open && !rows.some(t => t.review?.id === $("approval").dataset.review)) {
      $("approval").close();
    }
    updateComposer();
  } catch {
    if (version !== taskVersion) return;
    errorWithRetry($("taskList"), "Couldn’t load tasks.", loadTasks);
  } finally {
    // If a task started before EventSource connected, or that connection
    // drops while a review is open, waiting must still be recoverable.
    if (version === taskVersion && (taskRows.some(isActive) || current?.sending || current?.inFlight)) {
      taskTimer = setTimeout(loadTasks, 8000);
    }
  }
}

function taskButton(label, key, action, cls = "") {
  const b = element("button", cls);
  if (key) b.append(icon(key));
  b.append(label);
  b.onclick = action;
  return b;
}

function renderTaskBar() {
  const bar = $("taskBar"), task = currentTask();
  bar.hidden = !task;
  const state = JSON.stringify(task) || "";
  if (bar._state === state) return;
  bar._state = state;
  bar.replaceChildren();
  if (!task) return;
  bar.classList.toggle("waiting", !!task.review);
  const title = task.review ? toolTitle(task.review.name, task.review.label)
    : task.queued ? "Direction queued" : task.directed && task.status === "running" ? "Direction received"
    : taskStatus[task.status];
  const info = element("div", "task-info");
  info.setAttribute("role", "status");
  info.append(icon(task.review ? "lock" : "activity"), element("strong", "", title));
  if (task.review) info.append(element("small", "", task.review.label || "Approval required"));
  bar.append(info);
  if (task.canSteer) bar.append(taskButton("Steer", "edit", () => steerTask(task)));
  if (task.control) {
    const button = taskButton("Stop", "stop", async () => {
      button.disabled = true;
      try { await taskAction(task, {action:"stop"}); }
      catch (error) { report(error.message); button.disabled = false; }
    }, "stop");
    button.title = "Stop this run. Work already started may still take effect.";
    bar.append(button);
  }
  if (task.review) bar.append(taskButton("Review", null, () => reviewTask(task), "primary"));
}

async function taskAction(task, data) {
  try {
    await json("/api/tasks/" + encodeURIComponent(task.id), "POST", data);
  } finally {
    await loadTasks();
  }
}

function steerTask(task) {
  const dialog = $("direction"), form = $("steerForm"), field = $("directionText");
  const error = form.querySelector("[role=alert]"), button = form.querySelector("button");
  field.value = error.textContent = "";
  button.disabled = false;
  form.onsubmit = async e => {
    e.preventDefault();
    const text = field.value.trim();
    if (!text || button.disabled) return;
    button.disabled = true;
    try {
      await taskAction(task, {action: "steer", text});
      dialog.close();
    } catch (e) {
      error.textContent = e.message;
      button.disabled = false;
    }
  };
  dialog.showModal();
}

function reviewTask(task) {
  const dialog = $("approval"), body = $("approvalBody"), review = task.review;
  const error = dialog.querySelector("[role=alert]");
  error.textContent = "";
  dialog.dataset.review = review.id;
  const label = element("div", "review-title");
  label.append(icon("tools"), element("strong", "", toolTitle(review.name, review.label)));
  body.replaceChildren(label,
    element("p", "resource-name", review.label || task.title),
    element("p", "hint", task.summary),
    element("code", "method", review.name));
  // Keep the full operation list below, including every point and label.
  if (review.name.endsWith("_compose")) {
    let args;
    try { args = JSON.parse(review.args); } catch { /* raw input below */ }
    if (Array.isArray(args?.operations) && typeof args.newTab === "string" && typeof args.tabId === "string") {
      const n = args.operations.length;
      const target = args.newTab ? "new tab “" + args.newTab + "”" : args.tabId ? "tab " + args.tabId : "first tab";
      body.append(element("p", "hint", n + (n === 1 ? " operation on " : " operations on ") + target));
    }
  }
  // Show the precise submitted values, never interpreted as HTML.
  body.append(element("span", "tag", "Input"), element("pre", "", review.args || "{}"));
  const more = review.count > 1 ? " " + (review.count - 1) + " more waiting." : "";
  if (review.followUp) {
    body.append(element("p", "paused",
      "This can start other work or grant access. Follow-up actions may run without further approval."));
  }
  body.append(element("p", "hint", "Approval runs this action once. Skipping sends the decision back to the agent." + more));
  const decide = async action => {
    $("skipCall").disabled = $("allowCall").disabled = true;
    try {
      await taskAction(task, {action, review: review.id});
      if (dialog.dataset.review === review.id) dialog.close();
    } catch (e) {
      if (dialog.dataset.review === review.id) error.textContent = e.message;
    } finally {
      $("skipCall").disabled = $("allowCall").disabled = false;
    }
  };
  $("skipCall").onclick = () => decide("skip");
  $("allowCall").onclick = () => decide("approve");
  dialog.showModal();
}

function renderTasks() {
  const list = $("taskList");
  const state = JSON.stringify(taskRows);
  if (list._state === state && list.querySelector(".task-row")) return;
  list._state = state;
  list.replaceChildren();
  if (!taskRows.length) {
    list.append(element("p", "empty", "Send a message to start a task. You can come back here to follow it."));
    return;
  }
  const groups = [
    ["Needs your approval", taskRows.filter(t => t.review)],
    ["In progress", taskRows.filter(t => isActive(t) && !t.review)],
    ["Recent", taskRows.filter(t => !isActive(t))],
  ];
  for (const [title, entries] of groups) {
    if (!entries.length) continue;
    list.append(element("h3", "caphead", title));
    for (const t of entries) {
      const row = element("button", "task-row " + t.status);
      const name = element("span");
      const when = new Date(t.updatedAt).toLocaleString(undefined, {
        month:"short", day:"numeric", hour:"numeric", minute:"2-digit",
      });
      name.append(element("strong", "", t.summary || "Message with attachments"),
        element("small", "", [t.title, t.author, when].filter(Boolean).join(" · ")));
      const status = element("span", "task-status", taskStatus[t.status] || t.status);
      row.append(icon(t.review ? "lock" : isActive(t) ? "activity" : t.status === "completed" ? "check" : "history"), name, status);
      row.onclick = () => {
        $("tasks").close();
        if (t.conversation !== current.id) openChat({id:t.conversation, title:t.title}, t.reply);
        else if (t.reply != null) locateTask(t.reply);
        else { follow = true; followLatest(); }
      };
      list.append(row);
    }
  }
}

async function locateTask(index) {
  const token = view;
  follow = false;
  while (loadedStart > index && !loadingOlder) {
    const before = loadedStart;
    await loadOlder();
    if (token !== view || before === loadedStart) return;
  }
  const row = log.querySelector(`.msg[data-idx="${index}"]`);
  if (row) {
    row.scrollIntoView({block: "center"});
    row.classList.add("located");
    setTimeout(() => row.classList.remove("located"), 2000);
  }
}

function initTasks() {
  $("tasksBtn").onclick = () => {
    $("tasks").showModal();
    renderTasks();
    loadTasks();
  };
  $("refreshTasks").onclick = loadTasks;
}
