// What the browser door does with the browser around it: keeping the interface for when the machine
// cannot be reached.

const CACHE_PREFIX = 'legion-ui-';

let registering = false;

/** Installs the worker that keeps the interface. See sw.js for what it does and does not keep. */
export function keepInterface({ nav = navigator, win = window } = {}) {
  if (registering || !nav.serviceWorker || !win.isSecureContext) return;
  registering = true;
  const register = () => {
    // Out of the way of the first screen.
    win.setTimeout(() => nav.serviceWorker.register('/sw.js', { updateViaCache: 'none' }).catch(() => {}), 2_000);
  };
  if (win.document.readyState === 'complete') register();
  else win.addEventListener('load', register, { once: true });
}

/** Removes the worker and what it kept, when the person removes the token from this browser. */
export async function forgetInterface({ nav = navigator, store = globalThis.caches } = {}) {
  registering = false;
  try {
    await (await nav.serviceWorker?.getRegistration('/'))?.unregister();
    for (const name of (await store?.keys()) || []) {
      if (name.startsWith(CACHE_PREFIX)) await store.delete(name);
    }
  } catch {
    // Storage is off in this browser, so nothing was kept either.
  }
}
