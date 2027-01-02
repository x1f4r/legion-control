import assert from 'node:assert/strict';
import test from 'node:test';
import { forgetInterface, keepInterface, uploadsEndedText } from '../../link/browser-door.js';

/** A window whose timers run when the test says so, and a browser that holds one worker at most. */
function fakeBrowser(readyState = 'complete') {
  const timers = new Map();
  const win = Object.assign(new EventTarget(), {
    isSecureContext: true,
    document: { readyState },
    setTimeout: (run) => timers.set(timers.size + 1, run).size,
    clearTimeout: (id) => timers.delete(id),
  });
  const browser = { win, worker: false, answer: Promise.resolve() };
  browser.runTimers = () => {
    for (const [id, run] of timers) {
      timers.delete(id);
      run();
    }
  };
  browser.nav = {
    serviceWorker: {
      async register() {
        await browser.answer;
        browser.worker = true;
      },
      getRegistration: async () =>
        browser.worker ? { unregister: async () => void (browser.worker = false) } : undefined,
    },
  };
  return browser;
}

const store = { keys: async () => [], delete: async () => true };

test('forgetting stops a worker that is still to be installed, at every step of the way', async () => {
  const loading = fakeBrowser('loading');
  keepInterface(loading);
  await forgetInterface({ nav: loading.nav, store });
  loading.win.dispatchEvent(new Event('load'));
  loading.runTimers();
  await new Promise(setImmediate);
  assert.equal(loading.worker, false, 'before the page has loaded');

  const waiting = fakeBrowser();
  keepInterface(waiting);
  await forgetInterface({ nav: waiting.nav, store });
  waiting.runTimers();
  await new Promise(setImmediate);
  assert.equal(waiting.worker, false, 'before the timer ran');

  const installing = fakeBrowser();
  let arrive;
  installing.answer = new Promise((resolve) => (arrive = resolve));
  keepInterface(installing);
  installing.runTimers();
  const forgotten = forgetInterface({ nav: installing.nav, store });
  arrive();
  await forgotten;
  await new Promise(setImmediate);
  assert.equal(installing.worker, false, 'while the browser installs it');

  keepInterface(installing);
  installing.runTimers();
  await new Promise(setImmediate);
  assert.equal(installing.worker, true, 'signing in again keeps the interface again');
  await forgetInterface({ nav: installing.nav, store });
});

test('the notification of ended uploads does not say more than what arrived', () => {
  const title = (...items) => uploadsEndedText(items.map((item) => ({ machine: 'tower', name: 'trip', ...item })))?.title;
  const partly = { state: 'failed', unsent: { count: 1, total: 3 } };
  assert.equal(title({ state: 'done' }), 'Sent to tower');
  assert.equal(title({ state: 'failed' }), 'Not sent to tower');
  assert.equal(title({ state: 'failed', error: { code: 'unreachable' } }), "Couldn't reach tower");
  assert.equal(title(partly), 'Only partly sent to tower');
  assert.equal(title({ state: 'done' }, partly), '1 of 2 sent to tower');
  assert.equal(title({ state: 'cancelled' }), undefined);
  // The last answer was lost, and nobody could say what came of it.
  const unsure = { state: 'failed', error: { code: 'unreachable' }, unsure: true };
  assert.equal(title({ state: 'done' }, unsure), 'At least 1 of 2 sent to tower');
  assert.equal(title(unsure, { state: 'failed', error: { code: 'denied' } }), "Couldn't reach tower");
  assert.equal(title({ ...unsure, error: { code: 'denied' } }), 'May not have arrived on tower');
});
