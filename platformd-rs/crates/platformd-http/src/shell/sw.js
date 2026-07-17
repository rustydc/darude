// Service worker for the Darude shell PWA. Deliberately tiny: no fetch
// interception, no offline cache — the shell is server-rendered live
// state and a stale cache would only lie. The worker exists for two
// things: making the shell installable, and receiving Web Push.
//
// Push payloads are JSON {title, body, url, tag} — produced by the
// platform's push.rs, already decrypted by the browser (RFC 8291 is
// between platformd and the push service; the SW sees plaintext).

self.addEventListener("install", () => self.skipWaiting());
self.addEventListener("activate", (event) => event.waitUntil(self.clients.claim()));

self.addEventListener("push", (event) => {
  let data = {};
  try {
    data = event.data ? event.data.json() : {};
  } catch (_) {
    /* non-JSON push: show the generic notification */
  }
  event.waitUntil(
    self.registration.showNotification(data.title || "Darude", {
      body: data.body || "",
      tag: data.tag || undefined,
      icon: "/icon-192.png",
      badge: "/icon-192.png",
      data: { url: data.url || "/" },
    })
  );
});

self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  const url = (event.notification.data && event.notification.data.url) || "/";
  event.waitUntil(
    (async () => {
      // Reuse an existing shell window if one is open; else open one.
      const wins = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
      for (const w of wins) {
        if (new URL(w.url).origin === self.location.origin) {
          await w.focus();
          if ("navigate" in w) {
            try {
              await w.navigate(url);
            } catch (_) {
              /* cross-origin-ish navigation refusal: focus is enough */
            }
          }
          return;
        }
      }
      await self.clients.openWindow(url);
    })()
  );
});
