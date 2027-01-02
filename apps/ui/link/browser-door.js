// What the browser door does with the browser around it: keeping the interface for when the machine
// cannot be reached, telling the person that uploads ended, and not closing in the middle of one.

import { isLost } from './uploads.js';

const CACHE_PREFIX = 'legion-ui-';

/** Takes back what `keepInterface` began. Null when it has not. */
let stopKeeping = null;

/** Installs the worker that keeps the interface. See sw.js for what it does and does not keep. */
export function keepInterface({ nav = navigator, win = window } = {}) {
  if (stopKeeping || !nav.serviceWorker || !win.isSecureContext) return;
  let timer = null;
  let registered = null;
  const register = () => {
    // Out of the way of the first screen.
    timer = win.setTimeout(() => {
      registered = nav.serviceWorker
        .register('/sw.js', { updateViaCache: 'none' })
        // Chrome now and then leaves a new worker waiting although it asked to take over.
        .then((registration) => registration.waiting?.postMessage('take over'))
        .catch(() => {});
    }, 2_000);
  };
  stopKeeping = () => {
    win.removeEventListener('load', register);
    win.clearTimeout(timer);
    return registered;
  };
  if (win.document.readyState === 'complete') register();
  else win.addEventListener('load', register, { once: true });
}

/** Removes the worker and what it kept, when the person removes the token from this browser. */
export async function forgetInterface({ nav = navigator, store = globalThis.caches } = {}) {
  const stopped = stopKeeping?.();
  stopKeeping = null;
  try {
    await stopped;
    await (await nav.serviceWorker?.getRegistration('/'))?.unregister();
    for (const name of (await store?.keys()) || []) {
      if (name.startsWith(CACHE_PREFIX)) await store.delete(name);
    }
  } catch {
    // Storage is off in this browser, so nothing was kept either.
  }
}

/** Asks once whether Legion may notify. Only as an installed app, where that is expected. */
export async function askToNotify({ win = window } = {}) {
  const installed = win.matchMedia?.('(display-mode: standalone)').matches || win.navigator.standalone === true;
  if (!installed || win.Notification?.permission !== 'default') return;
  try {
    await win.Notification.requestPermission();
  } catch {
    // Progress shows in Activity either way.
  }
}

/** One sentence for uploads that were started together, as the apps say it. Null when none ended. */
export function uploadsEndedText(items) {
  const ended = items.filter((item) => item.state !== 'cancelled');
  if (ended.length === 0) return null;
  const sent = ended.filter((item) => item.state === 'done').length;
  const { machine } = ended[0];
  const partly = ended.some((item) => item.unsent);
  const unsure = ended.some((item) => item.unsure);
  // Then a file may have arrived, and only the answer did not.
  const unreached = ended[unsure ? 'some' : 'every']((item) => isLost(item.error));
  const title =
    sent === ended.length
      ? `Sent to ${machine}`
      : sent > 0
        ? `${unsure ? 'At least ' : ''}${sent} of ${ended.length} sent to ${machine}`
        : partly
          ? `${unsure ? 'At least' : 'Only'} partly sent to ${machine}`
          : `${unreached ? "Couldn't reach" : unsure ? 'May not have arrived on' : 'Not sent to'} ${machine}`;
  return { title, body: ended.length === 1 ? ended[0].name : `${ended.length} items` };
}

/** Notifies that uploads ended when the person is looking at something else. */
export async function notifyUploadsEnded(items, { win = window } = {}) {
  const text = uploadsEndedText(items);
  if (!text || win.document.visibilityState === 'visible' || win.Notification?.permission !== 'granted') return;
  const options = { body: text.body, icon: '/icons/icon-192.png', tag: items[0].batch };
  try {
    // Phones only show notifications that come from a worker.
    const registration = await win.navigator.serviceWorker?.getRegistration('/');
    if (registration?.active) await registration.showNotification(text.title, options);
    else new win.Notification(text.title, options);
  } catch {
    // The browser refused; Activity shows the same.
  }
}

/** Makes the browser ask before the page closes while `isBusy` says an upload would be lost. */
export function guardUnload(uploads, { win = window } = {}) {
  const ask = (event) => event.preventDefault();
  let guarding = false;
  uploads.onTransferEvent(() => {
    const busy = uploads.isBusy();
    if (busy === guarding) return;
    guarding = busy;
    // Listening all the time would keep the page out of the browser's back/forward cache.
    if (busy) win.addEventListener('beforeunload', ask);
    else win.removeEventListener('beforeunload', ask);
  });
}
