"use strict";

// This file is loaded before board.js. The room connects only once the
// board and its permissions have arrived. Standalone files never connect.
function createCursors() {
  const palette = ["#0e8674", "#dc5066", "#356bd6", "#9852c7", "#b66118", "#377d38", "#b53e92", "#376282"];
  const peers = new Map(),
    people = $("people");
  let enabled = localStorageGet("cursors") !== "false";
  let suspended = false;
  let socket,
    retry,
    delay = 700,
    sending,
    hide,
    local,
    lastSent = 0,
    audience = false;
  const portrait = starter ? initialView(starter, true) : null;
  const isPortrait = () => saved.rev === 0 && saved !== starter;

  // Map the point on a starter object onto the same object in a differently
  // oriented window. Once edited, the board has just one world coordinate system.
  function location(point) {
    if (saved.rev !== 0 || !starter || point.portrait === isPortrait()) return point;
    const from = point.portrait ? portrait : starter;
    const i = from.items.findLastIndex((s) => hit(s, point, 1));
    if (i < 0) return point;
    const a = from.items[i],
      b = saved.items[i];
    return { x: b.x + ((point.x - a.x) * b.w) / a.w, y: b.y + ((point.y - a.y) * b.h) / a.h };
  }
  function position(peer, moving) {
    const { node, point } = peer;
    if (!point) {
      node.hidden = true;
      return;
    }
    const { x, y } = screen(location(point));
    node.style.transitionDuration = moving && !node.hidden ? "55ms" : "0s";
    node.hidden = x < 0 || x > W || y < 0 || y > H;
    node.classList.toggle("left", x > W - 155);
    node.classList.toggle("above", y > H - 56);
    node.style.transform = `translate3d(${x}px,${y}px,0)`;
  }
  function avatar(peer) {
    const initials = peer.name
      .split(/\s+/)
      .slice(0, 2)
      .map((s) => Array.from(s)[0])
      .join("")
      .toUpperCase();
    const node = el("span", "avatar", initials);
    node.style.background = peer.color;
    return node;
  }
  function roster() {
    if (anchor === people) closePop();
    people.replaceChildren();
    people.hidden = !peers.size;
    if (!peers.size) return;
    const list = Array.from(peers.values());
    people.title = "Other editors · " + list.map((p) => p.name).join(", ");
    people.setAttribute("aria-label", people.title);
    for (const peer of list.slice(0, 3)) people.append(avatar(peer));
    if (list.length > 3) people.append(el("span", "avatar", "+" + (list.length - 3)));
    people.append(el("span", "mobile-count", String(list.length)));
  }
  people.onclick = () =>
    menu(people, () => {
      section("Other editors");
      for (const peer of peers.values()) {
        const b = option(
          peer.name,
          null,
          () => {
            if (peer.point) zoomTo(z, viewport(), location(peer.point));
            else notice("This cursor is idle");
          },
          "Go to",
        );
        b.prepend(avatar(peer));
      }
    });
  function receive(list) {
    let changed = false;
    const ids = new Set(list.map((p) => p.id));
    for (const [id, peer] of peers) {
      if (ids.has(id)) continue;
      peer.node.remove();
      peers.delete(id);
      changed = true;
    }
    for (const { id, name, point, color } of list) {
      if (!peers.has(id)) {
        const node = el("div", "peer");
        node.hidden = true;
        node.style.color = palette[color % palette.length];
        const label = el("span", "", name);
        label.style.background = node.style.color;
        node.append(icon("select"), label);
        $("peers").append(node);
        peers.set(id, { node, name, color: node.style.color });
        changed = true;
      }
      const peer = peers.get(id);
      if (
        peer.point?.x === point?.x &&
        peer.point?.y === point?.y &&
        peer.point?.portrait === point?.portrait
      )
        continue;
      peer.point = point;
      position(peer, true);
    }
    if (changed) roster();
  }
  function send() {
    sending = null;
    if (!edit || socket?.readyState !== WebSocket.OPEN || !audience) return;
    lastSent = performance.now();
    socket.send(JSON.stringify(local ? { ...world(local), portrait: isPortrait() } : null));
  }
  function schedule() {
    if (!sending && enabled && edit && audience)
      sending = setTimeout(send, Math.max(0, lastSent + 33 - performance.now()));
  }
  function clear() {
    clearTimeout(hide);
    if (local) {
      local = null;
      schedule();
    }
  }
  function move(e) {
    if (!edit || !enabled || !e.isPrimary || gesture?.type === "pinch" || editor) return;
    if (e.pointerType === "touch" && (gesture?.pen || performance.now() < penUntil)) return;
    local = point(e);
    clearTimeout(hide);
    hide = setTimeout(clear, 8000);
    schedule();
  }
  canvas.addEventListener("pointerdown", move);
  canvas.addEventListener("pointermove", move);
  canvas.addEventListener("pointerleave", (e) => {
    if (e.pointerType === "touch") {
      clearTimeout(hide);
      hide = setTimeout(clear, 900);
    } else clear();
  });
  canvas.addEventListener("pointercancel", clear);
  window.addEventListener("blur", clear);

  function disconnect() {
    previewAgent(null);
    audience = false;
    clearTimeout(retry);
    clear();
    if (socket) {
      socket.onclose = socket.onmessage = null;
      socket.close();
      socket = null;
    }
    receive([]);
  }
  function connect() {
    if (!enabled || suspended || document.hidden || socket) return;
    const url = new URL("/api/cursors", window.location.href);
    url.searchParams.set("tab", activeTab);
    url.protocol = window.location.protocol === "https:" ? "wss:" : "ws:";
    // A host that disallows WebSockets should still be able to load and edit.
    try {
      socket = new WebSocket(url);
    } catch {
      return;
    }
    socket.onmessage = (e) => {
      const message = JSON.parse(e.data);
      if ("agentDraft" in message) return previewAgent(message.agentDraft);
      const { editors, watching } = message;
      const newPeer = !audience && watching;
      audience = watching;
      receive(editors);
      if (newPeer && local) schedule();
      delay = 700;
    };
    socket.onclose = () => {
      previewAgent(null);
      socket = null;
      audience = false;
      receive([]);
      retry = setTimeout(connect, delay);
      delay = Math.min(15000, delay * 2);
    };
  }
  document.addEventListener("visibilitychange", () => (document.hidden ? disconnect() : connect()));
  window.addEventListener("pagehide", disconnect);
  window.addEventListener("pageshow", connect);
  connect();
  let previousView;
  return {
    switchTab() {
      disconnect();
      connect();
    },
    suspend() {
      suspended = true;
      disconnect();
    },
    resume() {
      if (suspended) {
        suspended = false;
        connect();
      }
    },
    viewportChanged() {
      const view = [ox, oy, z, W, H, isPortrait()].join();
      if (previousView === view) return;
      previousView = view;
      for (const peer of peers.values()) position(peer, false);
      if (local) schedule();
    },
    menuOption() {
      option(
        "Live cursors",
        "people",
        () => {
          enabled = !enabled;
          setting("cursors", enabled);
          if (enabled) connect();
          else disconnect();
          notice(enabled ? "Live cursors on" : "Live cursors off");
        },
        enabled ? "On" : "Off",
      );
    },
  };
}
