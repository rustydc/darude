// One browser registration for Darude, independent consent per user and grain.
import { html, useState } from "@app/preact.js";
import { getJson, post, send } from "@app/api.js";
import { AppIcon, Icon, useLoader, useModal } from "@app/ui.js";
import { useApp } from "@app/ctx.js";

async function settings() {
  let registration, sub;
  if ("serviceWorker" in navigator && "PushManager" in window && "Notification" in window) {
    try {
      registration = await navigator.serviceWorker.getRegistration();
      sub = await registration?.pushManager.getSubscription();
    } catch {
      registration = null;
    }
  }
  const r = await post("/api/push/preferences", { endpoint: sub?.endpoint });
  if (!r.ok) throw new Error();
  return { ...r.data, registration, sub };
}

async function enable({ registration, sub }) {
  // Ask directly inside the click gesture, including on iOS.
  if (await Notification.requestPermission() !== "granted") {
    throw new Error("Allow notifications in your browser or device settings and try again.");
  }
  if (!sub) {
    const { key } = await getJson("/api/push/vapid-key");
    const raw = atob((key + "=".repeat((4 - key.length % 4) % 4)).replace(/-/g, "+").replace(/_/g, "/"));
    sub = await registration.pushManager.subscribe({
      userVisibleOnly: true,
      applicationServerKey: Uint8Array.from(raw, c => c.charCodeAt(0)),
    });
  }
  const result = await post("/api/push/subscribe", sub.toJSON());
  if (!result.ok) throw new Error("Darude couldn’t register this device. Try again.");
}

async function disable(sub) {
  const result = await post("/api/push/unsubscribe", { endpoint: sub.endpoint });
  if (!result.ok) throw new Error("Couldn’t disable notifications on this device.");
  await sub.unsubscribe();
}

function deviceHint(data) {
  if (!data.available) return "Push notifications are unavailable on this server.";
  if (!data.registration) return "Use a browser with Web Push. On iPhone or iPad, add Darude to your Home Screen in Safari and open it there.";
  if (Notification.permission === "denied") return "Notifications are blocked. Allow them in the device settings for Darude.";
  if (data.registered) return "This device receives access requests and alerts from the grains you choose.";
  if (data.sub) return "Enabling notifications here connects this browser to your current account and replaces any previous registration.";
  return "Enable Darude once on this device to receive access requests and alerts from your selected grains.";
}

export function Notifications({ current, close }) {
  const ref = useModal();
  const { me, shelf, grains } = useApp();
  const { data, error, loading, reload } = useLoader(settings, []);
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState("");
  const [message, setMessage] = useState("");
  const disabled = busy || loading;
  const ordered = data ? [...data.grains].sort((a, b) => Number(b.id === current) - Number(a.id === current)) : [];
  async function update(fn) {
    setBusy(true);
    setMessage("");
    setFailure("");
    try {
      const status = await fn();
      setMessage(status || "");
      reload();
    } catch (e) {
      setFailure(e.message || "Couldn’t save this change. Try again.");
    } finally {
      setBusy(false);
    }
  }
  async function test() {
    const r = await post("/api/push/test", {});
    if (!r.ok || !r.data.delivered) throw new Error("No devices accepted the test. Check your settings and try again.");
    return `Test sent to ${r.data.delivered} ${r.data.delivered === 1 ? "device" : "devices"}.`;
  }
  async function toggle(grain) {
    const path = "/api/push/grains/" + encodeURIComponent(grain.id);
    const r = await send("PUT", path, { enabled: !grain.enabled });
    if (!r.ok) throw new Error(r.data.error || "Couldn’t update this grain.");
  }
  return html`<dialog class="notification-settings" ref=${ref} aria-labelledby="notifications-title" onClose=${close}>
    <div class="body">
      <header>
        <h3 id="notifications-title">Notifications</h3>
        <button class="icon-btn" aria-label="Close" onClick=${close}><${Icon} name="close" /></button>
      </header>
      ${error && html`<p role="alert">Couldn’t load notifications. <button onClick=${reload}>Retry</button></p>`}
      ${!data && loading && html`<p role="status">Loading settings…</p>`}
      ${data && html`
        <section class="push-device">
          <header><strong>This device</strong>
            <span class=${"pill " + (data.registered ? "alive" : "")}>${data.registered ? "On" : "Off"}</span>
          </header>
          <p>${deviceHint(data)}</p>
          ${data.registered ? html`<div class="row-actions">
            <button disabled=${disabled || !data.available} onClick=${() => update(test)}>Test all devices</button>
            <button disabled=${disabled} onClick=${() => update(() => disable(data.sub))}>Disable on this device</button>
          </div>` : data.available && data.registration && Notification.permission !== "denied" && html`
            <button class="primary" disabled=${disabled} onClick=${() => update(() => enable(data))}>Enable on this device</button>`}
          ${message && html`<p role="status">${message}</p>`}
        </section>
        <h2>Grain alerts</h2>
        <p>${me.is_anonymous ? "Your choices last until this guest session ends." :
          "Choose which grains can notify you on all your enabled devices."}</p>
        ${current && !ordered.some(g => g.id === current) && html`<p>This grain can’t send alerts right now.</p>`}
        ${!ordered.length && !current && html`<p>No grains available to you can send alerts yet.</p>`}
        ${ordered.map(g => {
          const label = shelf.find(e => e.entryId === "g:" + g.id)?.label || g.name;
          const shared = grains.find(i => i.id === g.id)?.owner_id !== me.id;
          return html`<button key=${g.id} class="push-grain" role="switch"
            aria-checked=${g.enabled} aria-label=${label} disabled=${disabled} onClick=${() => update(() => toggle(g))}>
            <${AppIcon} instanceId=${g.id} size=${30} />
            <span>${label}<small>${shared ? "Shared with you" : "Your grain"}${g.id === current && " · Current grain"}</small></span>
            <i aria-hidden="true"></i>
          </button>`;
        })}
      `}
      ${failure && html`<p class="err" role="alert">${failure} <button onClick=${() => { setFailure(""); reload(); }}>Refresh</button></p>`}
    </div>
  </dialog>`;
}
