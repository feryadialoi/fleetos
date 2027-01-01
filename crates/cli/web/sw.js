'use strict';
// The service worker of FleetOS (specs/alerts.md): it shows an alert when the push service wakes
// it, and opens the page at the work the alert is for. It caches nothing and serves no request.

/** The address of the page at the work `at` (an agent id, `plan:`, `auto:` or `task:`). The one line to change when the page has its own addresses. */
const addressOf = (at) => (at ? `/#${encodeURIComponent(at)}` : '/');

self.addEventListener('install', () => self.skipWaiting());
self.addEventListener('activate', (event) => event.waitUntil(self.clients.claim()));

self.addEventListener('push', (event) => {
  let data = {};
  try {
    data = event.data ? event.data.json() : {};
  } catch {
    data = { body: event.data ? event.data.text() : '' };
  }
  // A push that is not shown is no push to a browser: each one is an alert.
  event.waitUntil(
    self.registration.showNotification(data.title || 'FleetOS', {
      body: data.body || '',
      tag: data.tag || undefined,
      icon: '/logo/fleetos-192.png',
      data: { at: data.at || '' },
    }),
  );
});

self.addEventListener('notificationclick', (event) => {
  event.notification.close();
  const url = addressOf(event.notification.data?.at);
  event.waitUntil(
    (async () => {
      const open = await self.clients.matchAll({ type: 'window', includeUncontrolled: true });
      const page = open.find((c) => new URL(c.url).origin === self.location.origin);
      if (page) {
        await page.focus();
        if ('navigate' in page) await page.navigate(url).catch(() => {});
        return;
      }
      await self.clients.openWindow(url);
    })(),
  );
});
