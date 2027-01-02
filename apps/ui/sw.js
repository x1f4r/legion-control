// Opens the interface in a browser while the machine that serves it cannot be reached.
//
// The page itself always comes from the machine when the machine answers, so an old interface never
// hides a new one. The page names its files in a folder that belongs to its build, so what is kept
// here can never mix with another build either.
//
// It keeps the public files of the interface and nothing else. Calls, file contents and anything
// else with a token or a ticket are never answered, read or stored here.
//
// crates/legion-doors/build.rs puts `self.LEGION_BUILD = { id, files }` in front of this file.

const { id, files } = self.LEGION_BUILD;
const PREFIX = 'legion-ui-';
// Answers of a proxy in front of a door that is not running.
const DOOR_IS_DOWN = new Set([502, 503, 504]);
// A machine that is switched off refuses nothing. The browser waits minutes for it.
const PATIENCE_MS = 3_000;

self.addEventListener('install', (event) => {
  // Calls and file contents then do not even wake this worker, where the browser knows how.
  event.addRoutes?.({ condition: { urlPattern: new URLPattern({ pathname: '/v1/*' }) }, source: 'network' });
  event.waitUntil(
    (async () => {
      const cache = await caches.open(PREFIX + id);
      await Promise.all(
        files.map(async (path) => {
          const response = await fetch(path);
          // The machine may be updated in the middle of this. Half of a build is worth nothing.
          if (!response.ok || !response.headers.get('etag')?.includes(id)) throw new Error(`${path} is of another build`);
          await cache.put(path, response);
        }),
      );
      await self.skipWaiting();
    })(),
  );
});

self.addEventListener('message', (event) => {
  if (event.data === 'take over') event.waitUntil(self.skipWaiting());
});

self.addEventListener('activate', (event) => {
  event.waitUntil(
    (async () => {
      // The build before this one stays for pages that are still open on it.
      const kept = (await caches.keys()).filter((name) => name.startsWith(PREFIX) && name !== PREFIX + id);
      await Promise.all(kept.slice(0, -1).map((name) => caches.delete(name)));
      // The page is asked for at once, not only when this worker has started.
      await self.registration.navigationPreload?.enable();
    })(),
  );
});

/** What the machine answers, or what is kept here once it is away or silent for too long. */
async function askedOrKept(asked, kept) {
  const late = new Promise((resolve) => setTimeout(resolve, PATIENCE_MS));
  const response = await (kept ? Promise.race([asked, late]) : asked);
  return response && !DOOR_IS_DOWN.has(response.status) ? response : kept || response || Response.error();
}

async function openPage(event) {
  const asked = Promise.resolve(event.preloadResponse).then((early) => early || fetch(event.request)).catch(() => null);
  const response = await askedOrKept(asked, await caches.match('/', { cacheName: PREFIX + id }));
  // `[serve] ui = false` was set: what is kept here goes as well.
  if (response.status === 404) event.waitUntil(retire());
  return response;
}

async function retire() {
  for (const name of await caches.keys()) {
    if (name.startsWith(PREFIX)) await caches.delete(name);
  }
  await self.registration.unregister();
}

self.addEventListener('fetch', (event) => {
  const { request } = event;
  const { origin, pathname } = new URL(request.url);
  if (request.method !== 'GET' || origin !== self.location.origin) return;
  if (request.mode === 'navigate') {
    if (pathname === '/') event.respondWith(openPage(event));
  } else if (pathname.startsWith('/ui-')) {
    // The same name always means the same bytes.
    event.respondWith(caches.match(pathname).then((response) => response || fetch(request)));
  } else if (files.includes(pathname)) {
    const asked = fetch(request).catch(() => null);
    event.respondWith(caches.match(pathname).then((kept) => askedOrKept(asked, kept)));
  }
});

self.addEventListener('notificationclick', (event) => {
  event.notification.close();
  event.waitUntil(
    (async () => {
      const [page] = await self.clients.matchAll({ type: 'window', includeUncontrolled: true });
      await (page ? page.focus() : self.clients.openWindow('/#/activity'));
    })(),
  );
});
