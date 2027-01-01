// The browser door as an app of its own: installing it, opening it while the machine is away or
// was updated, and sending files to a machine. Against a real `legion serve`.
//
// LEGION_ENGINE=firefox or webkit runs the same scenes in Playwright's builds of those engines.

import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import * as playwright from 'playwright-core';
import { browserTest, closeHttpServer, launchBrowser, LEGION_BIN, startLegionServer, UI_ROOT } from './browser-helpers.mjs';

const ENGINE = process.env.LEGION_ENGINE || 'chromium';

/** One machine named tower whose user has an empty `inbox`, and a token for it. */
function makeMachine() {
  const base = process.env.LEGION_TEST_CACHE || path.join(os.homedir(), '.cache', 'legion-ui-test');
  fs.mkdirSync(base, { recursive: true });
  const root = fs.mkdtempSync(path.join(base, 'door-'));
  const home = path.join(root, 'legion');
  const user = path.join(root, 'user');
  for (const dir of [path.join(home, 'config'), path.join(home, 'state'), path.join(user, 'inbox')]) {
    fs.mkdirSync(dir, { recursive: true });
  }
  fs.writeFileSync(path.join(home, 'config', 'node.toml'), 'name = "tower"\nsystem = "linux"\nbusy = "none"\n');
  fs.writeFileSync(path.join(home, 'config', 'policy.toml'), 'default = "owner"\n\n[principals.ui]\nrole = "operator"\n\n[roles.operator]\nallow = ["effect:read", "effect:write", "effect:destroy"]\n');
  const out = execFileSync(LEGION_BIN, ['token.add', 'name=ui', 'principal=ui', '--json'], {
    env: { ...process.env, LEGION_HOME: home, HOME: user, USERPROFILE: user },
    encoding: 'utf8',
  });
  return { root, home, user, token: JSON.parse(out).token };
}

const NEW_BUILD = 'f'.repeat(32);

/**
 * A proxy such as Tailscale Serve in front of the door. `state.requests` lists what reaches it,
 * `state.down` makes it answer as it does when the door is not running, and `state.updated` stands
 * in for an updated Legion: another build id in every ETag, address and worker, and another title.
 */
async function startProxy(target) {
  const state = { requests: [], down: false, updated: false };
  const build = (await (await fetch(`${target}/sw.js`)).text()).match(/id: "([0-9a-f]{32})"/)[1];
  const server = http.createServer((req, res) => {
    state.requests.push(req.url);
    if (state.down) {
      res.writeHead(502).end();
      return;
    }
    const rewrites = state.updated && !req.url.startsWith('/v1/');
    const headers = { ...req.headers, host: new URL(target).host };
    // The door only takes its own page's calls, and this proxy stands in for its address.
    if (headers.origin) headers.origin = target;
    let { url } = req;
    if (rewrites) {
      delete headers['if-none-match'];
      delete headers['accept-encoding'];
      if (url.startsWith(`/ui-${build}`)) {
        res.writeHead(404, { 'cache-control': 'no-store' }).end();
        return;
      }
      url = url.replace(NEW_BUILD, build);
    }
    const upstream = http.request(target + url, { method: req.method, headers, agent: false }, async (answer) => {
      if (!rewrites) {
        res.writeHead(answer.statusCode, answer.headers);
        answer.pipe(res);
        return;
      }
      const chunks = [];
      for await (const chunk of answer) chunks.push(chunk);
      let body = Buffer.concat(chunks);
      if (url === '/' || url === '/sw.js') {
        body = Buffer.from(body.toString().replaceAll(build, NEW_BUILD).replace('<title>Legion', '<title>Updated'));
      }
      const etag = answer.headers.etag?.replace(build, NEW_BUILD);
      res.writeHead(answer.statusCode, { ...answer.headers, etag, 'content-length': body.length });
      res.end(body);
    });
    upstream.on('error', () => res.writeHead(502).end());
    req.pipe(upstream);
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  return { state, build, url: `http://127.0.0.1:${server.address().port}`, stop: () => closeHttpServer(server) };
}

function doorTest(name, run, options = {}) {
  browserTest(`Browser door: ${name}`, { timeout: 120_000, ...options }, async (_t, tracker) => {
    const machine = makeMachine();
    const server = await startLegionServer(machine.home, machine.user);
    tracker.setServerStderr(server.getStderr);
    const browser = ENGINE === 'chromium' ? await launchBrowser() : await playwright[ENGINE].launch();
    const context = await browser.newContext({ serviceWorkers: 'allow', acceptDownloads: true });
    const page = tracker.attach(await context.newPage());
    try {
      await run({ machine, server, context, page, tracker });
    } finally {
      await browser.close();
      await server.stop();
      fs.rmSync(machine.root, { recursive: true, force: true });
    }
  });
}

const signIn = async (page, url, token) => {
  await page.goto(`${url}/#token=${token}`);
  await page.locator('a.machine', { hasText: 'tower' }).waitFor();
};

/** Waits until the worker of `build` has kept all its files and answers for the page. */
async function workerReady(page, build) {
  const deadline = Date.now() + 20_000;
  while (Date.now() < deadline) {
    const ready = await page.evaluate(async (name) => {
      const registration = await navigator.serviceWorker.getRegistration('/');
      return Boolean(registration?.active?.state === 'activated' && !registration.installing && !registration.waiting && (await caches.has(name)));
    }, `legion-ui-${build}`);
    if (ready) return;
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  throw new Error(`The worker of build ${build} did not get ready`);
}

const settle = (page) => page.waitForLoadState('networkidle');

doorTest('installs as an app', async ({ page, context, server, machine }) => {
  await signIn(page, server.url, machine.token);
  const cdp = await context.newCDPSession(page);
  const { installabilityErrors } = await cdp.send('Page.getInstallabilityErrors');
  // A test context counts as incognito, where nothing can be installed.
  assert.deepEqual(installabilityErrors.filter((each) => each.errorId !== 'in-incognito'), []);
  const { errors, data } = await cdp.send('Page.getAppManifest');
  assert.deepEqual(errors, []);
  const manifest = JSON.parse(data);
  const icons = [...manifest.icons, ...manifest.shortcuts.flatMap((shortcut) => shortcut.icons)];
  const sizes = await page.evaluate(
    (list) =>
      Promise.all(
        list.map(async ({ src }) => {
          const image = new Image();
          image.src = src;
          await image.decode();
          return `${image.naturalWidth}x${image.naturalHeight}`;
        }),
      ),
    icons,
  );
  icons.forEach((icon, i) => assert.ok(icon.sizes === 'any' || icon.sizes === sizes[i], `${icon.src} is ${sizes[i]}`));
}, { skip: ENGINE !== 'chromium' && 'only Chromium reports on manifests' });

doorTest('opens from what it kept, and never shows an old build while the machine answers', async ({ page, server, machine, tracker }) => {
  const proxy = await startProxy(server.url);
  try {
    await signIn(page, proxy.url, machine.token);
    await workerReady(page, proxy.build);
    await settle(page);

    tracker.setStep('online: the page itself always comes from the machine');
    proxy.state.requests.length = 0;
    await page.reload();
    await page.locator('a.machine', { hasText: 'tower' }).waitFor();
    await settle(page);
    assert.ok(proxy.state.requests.includes('/'));
    assert.deepEqual(proxy.state.requests.filter((url) => url.startsWith('/ui-')), []);

    tracker.setStep('what is kept: the files of the interface, no answers and no token');
    const kept = await page.evaluate(async () => {
      const out = [];
      for (const name of await caches.keys()) {
        const cache = await caches.open(name);
        for (const request of await cache.keys()) {
          const response = await cache.match(request);
          out.push({ path: new URL(request.url).pathname, text: await response.text() });
        }
      }
      return out;
    });
    assert.ok(kept.length > 50);
    for (const { path: address, text } of kept) {
      const file = address === '/' ? 'index.html' : address.replace(`/ui-${proxy.build}`, '');
      assert.ok(fs.existsSync(path.join(UI_ROOT, file)), file);
      assert.ok(!text.includes(machine.token), file);
    }

    tracker.setStep('the machine is away: the interface opens and says so');
    proxy.state.down = true;
    await page.reload();
    await page.getByText(/last on/).first().waitFor();
    assert.equal(await page.getByLabel('Token', { exact: true }).count(), 0, 'It must not ask for a token');

    tracker.setStep('a page left open over an update still gets the files of its own build');
    Object.assign(proxy.state, { down: false, updated: true });
    const ownFile = await page.evaluate(async (url) => (await fetch(url, { cache: 'reload' })).status, `/ui-${proxy.build}/lib/qr.js`);
    assert.equal(ownFile, 200);

    tracker.setStep('the machine is back with another build: the page is the new one at once');
    await page.reload();
    await page.locator('a.machine', { hasText: 'tower' }).waitFor();
    assert.equal(await page.title(), 'Updated');
    await workerReady(page, NEW_BUILD);
    await settle(page);
    proxy.state.down = true;
    await page.reload();
    await page.getByText(/last on/).first().waitFor();
    assert.equal(await page.title(), 'Updated', 'Away again, it is the new one that opens');
    proxy.state.down = false;

    tracker.setStep('removing the token removes what was kept');
    await page.evaluate(async () => {
      const { createHttpLink } = await import('/link/http.js');
      await createHttpLink().forget();
    });
    assert.deepEqual(
      await page.evaluate(async () => [
        (await navigator.serviceWorker.getRegistrations()).length,
        (await caches.keys()).length,
        localStorage.getItem('legion.token'),
        localStorage.getItem('legion.door'),
      ]),
      [0, 0, null, null],
    );
  } finally {
    await proxy.stop();
  }
});

doorTest('a token that was taken away asks for a new one', async ({ page, server, machine }) => {
  await signIn(page, server.url, machine.token);
  await page.evaluate(() => localStorage.setItem('legion.token', 'lgn_wrong'));
  await page.reload();
  await page.getByLabel('Token', { exact: true }).waitFor();
  assert.equal(await page.evaluate(() => localStorage.getItem('legion.door')), null);
});
