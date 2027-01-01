// SPDX-License-Identifier: GPL-3.0-or-later
// Shows notifications (D-184). It keeps nothing: the page always comes from
// TermOS itself.
"use strict";

self.addEventListener("install", () => self.skipWaiting());
self.addEventListener("activate", (e) => e.waitUntil(self.clients.claim()));

self.addEventListener("push", (e) => {
  let n = {};
  try { n = e.data.json(); } catch { /* shown without words */ }
  const title = typeof n.title === "string" ? n.title : "An agent needs you";
  e.waitUntil(self.registration.showNotification(title, {
    body: typeof n.body === "string" ? n.body : "",
    tag: String(n.tag ?? "termos"),
    icon: "/icon-192.png",
  }));
});

self.addEventListener("notificationclick", (e) => {
  e.notification.close();
  e.waitUntil((async () => {
    const open = await self.clients.matchAll({ type: "window" });
    if (open.length) {
      await open[0].focus();
      open[0].postMessage("agents");
    } else {
      await self.clients.openWindow("/#agents");
    }
  })());
});
