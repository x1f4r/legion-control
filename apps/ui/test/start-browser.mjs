// Headless Chromium tests for how the interface starts at a browser door: what it shows before the
// door answers, what it fetches, and what happens when a view that loads later is not there.

import assert from 'node:assert/strict';
import { browserTest, launchBrowser, startStaticUiServer, waitForState } from './browser-helpers.mjs';

const KNOWN = {
  node: 'tower',
  savedAt: 0,
  machines: [
    { name: 'tower', thisNode: true, os: 'linux', reachable: true },
    { name: 'laptop', os: 'linux', reachable: false },
  ],
};

/** The interface beside a door that answers nothing until `answer` is called. */
async function startPage(tracker, { known = KNOWN, missing = null } = {}) {
  const asked = [];
  const waiting = [];
  let reply = null;
  const server = await startStaticUiServer({
    extraHandler(req, res) {
      asked.push(req.url);
      if (missing && req.url === missing) {
        res.writeHead(404).end();
        return true;
      }
      if (!req.url.startsWith('/v1/')) return false;
      let body = '';
      req.on('data', (part) => (body += part));
      req.on('end', () => {
        const tool = body ? JSON.parse(body).tool : req.url;
        const send = () => {
          const [status, value] = reply(tool);
          res.writeHead(status, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify(value));
        };
        if (reply) send();
        else waiting.push({ tool, send });
      });
      return true;
    },
  });
  const browser = await launchBrowser();
  const context = await browser.newContext({ viewport: { width: 390, height: 844 } });
  await context.addInitScript((fleet) => {
    localStorage.setItem('legion.token', 'example');
    if (fleet) localStorage.setItem('legion.cache.fleet', JSON.stringify({ value: fleet, updatedAt: 0 }));
  }, known);
  const page = await context.newPage();
  tracker.attach(page);
  return {
    page,
    asked,
    waiting,
    url: server.url,
    answer(next) {
      reply = next;
      for (const { send } of waiting.splice(0)) send();
    },
    async stop() {
      await browser.close();
      await server.stop();
    },
  };
}

function door(tool) {
  if (tool === '/v1/health') return [200, { ok: true, node: 'tower', version: '0.0.0' }];
  if (tool === 'meta.whoami') return [200, { node: 'tower', principal: 'me', role: 'owner', tools: null }];
  if (tool === 'meta.version') return [200, { version: '0.0.0', build: 'test', protocol: 1 }];
  if (tool === 'fleet.list') return [200, { machines: [] }];
  return [400, { error: { code: 'failed', message: 'Not in this test.' } }];
}

browserTest('the machines known last are shown before the door answers', async (_t, tracker) => {
  const start = await startPage(tracker);
  try {
    const { page } = start;
    await page.goto(start.url, { waitUntil: 'commit' });
    await waitForState(page.locator('main', { hasText: 'tower' }));
    await waitForState(page.locator('main', { hasText: 'laptop' }));
    assert.equal(await page.getByText('Connecting', { exact: true }).count(), 0);
    // Health and who this is are asked for together, not one after the other.
    for (let i = 0; i < 100 && start.waiting.length < 3; i += 1) await page.waitForTimeout(20);
    assert.deepEqual(start.waiting.map(({ tool }) => tool).sort(), ['/v1/health', 'meta.version', 'meta.whoami']);

    start.answer(() => [401, { error: { code: 'denied', message: 'Unknown token.' } }]);
    await waitForState(page.locator('input[type="password"], textarea, input').first());
    assert.equal(await page.getByText('laptop').count(), 0, 'a refused browser shows no machines');
  } finally {
    await start.stop();
  }
});

browserTest('a browser that knows no machines says that it connects', async (_t, tracker) => {
  const start = await startPage(tracker, { known: null });
  try {
    await start.page.goto(start.url, { waitUntil: 'commit' });
    await waitForState(start.page.getByText('Connecting', { exact: true }));
    start.answer(door);
    await waitForState(start.page.locator('main', { hasText: 'tower' }));
  } finally {
    await start.stop();
  }
});

browserTest('the start leaves out the mock and what other screens need', async (_t, tracker) => {
  const start = await startPage(tracker);
  try {
    const { page } = start;
    await page.goto(start.url, { waitUntil: 'commit' });
    await waitForState(page.locator('main', { hasText: 'tower' }));
    assert.ok(!start.asked.includes('/views/settings.js'), 'Settings waits for the first screen');
    start.answer(door);
    // Then the rest arrives without being opened.
    for (let i = 0; i < 300 && !start.asked.includes('/views/actions.js'); i += 1) await page.waitForTimeout(20);
    for (const view of ['files', 'files-viewer', 'settings', 'actions']) {
      assert.ok(start.asked.includes(`/views/${view}.js`), view);
    }
    assert.deepEqual(start.asked.filter((url) => url.startsWith('/link/mock')), []);
  } finally {
    await start.stop();
  }
});

browserTest('a view that is not there any more offers to load the page again', async (_t, tracker) => {
  const start = await startPage(tracker, { missing: '/views/settings.js' });
  try {
    start.answer(door);
    const { page } = start;
    await page.goto(`${start.url}/#/settings`);
    await waitForState(page.getByText('This could not be loaded.'));
    const loaded = page.waitForEvent('domcontentloaded');
    await page.getByRole('button', { name: 'Reload' }).click();
    await loaded;
  } finally {
    await start.stop();
  }
});

browserTest('a door that was out of reach at the start is asked again who this browser is', async (t, tracker) => {
  const start = await startPage(tracker);
  try {
    await start.page.addInitScript(() => {
      localStorage.setItem('legion.door', JSON.stringify({ node: 'tower', principal: 'me', role: 'viewer', via: 'http' }));
    });
    start.answer(() => [502, null]);
    await start.page.goto(`${start.url}/#/settings/connections`);
    await start.page.getByText('tower, not answering').waitFor();
    start.answer((tool) => (tool === 'sys.info' ? [200, { os: { family: 'linux' } }] : door(tool)));
    await start.page.getByText('tower, not answering').waitFor({ state: 'detached', timeout: 25_000 });
    await start.page.getByText('May do everything').waitFor();
  } finally {
    await start.stop();
  }
});
