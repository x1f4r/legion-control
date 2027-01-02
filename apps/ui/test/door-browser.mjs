// The browser door as an app of its own: installing it, opening it while the machine is away or
// was updated, and sending files to a machine. Against a real `legion serve`.
//
// LEGION_ENGINE=firefox or webkit runs the same scenes in Playwright's builds of those engines.

import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import crypto from 'node:crypto';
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
 * `state.down` makes it answer as it does when the door is not running, `state.silent` lets it say
 * nothing, as for a machine that is switched off, and `state.updated` stands in for an updated Legion:
 * another build id in every ETag, address and worker, and a mark on its page.
 */
async function startProxy(target) {
  const state = { requests: [], down: false, silent: false, updated: false };
  const held = [];
  const build = (await (await fetch(`${target}/sw.js`)).text()).match(/id: "([0-9a-f]{32})"/)[1];
  const server = http.createServer((req, res) => {
    state.requests.push(req.url);
    if (state.silent) {
      held.push(req.socket);
      return;
    }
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
        body = Buffer.from(body.toString().replaceAll(build, NEW_BUILD).replace('<html', '<html data-build="new"'));
      }
      const etag = answer.headers.etag?.replace(build, NEW_BUILD);
      res.writeHead(answer.statusCode, { ...answer.headers, etag, 'content-length': body.length });
      res.end(body);
    });
    upstream.on('error', () => res.writeHead(502).end());
    req.pipe(upstream);
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  return {
    state,
    build,
    url: `http://127.0.0.1:${server.address().port}`,
    stop: () => closeHttpServer(server),
    /** Ends the silence. What a machine was asked while it was off is lost. */
    wake() {
      state.silent = false;
      for (const socket of held.splice(0)) socket.destroy();
    },
  };
}

function doorTest(name, run, options = {}) {
  browserTest(`Browser door: ${name}`, { timeout: 120_000, ...options }, async (_t, tracker) => {
    const machine = makeMachine();
    const server = await startLegionServer(machine.home, machine.user);
    tracker.setServerStderr(server.getStderr);
    const browser = ENGINE === 'chromium' ? await launchBrowser() : await playwright[ENGINE].launch();
    const context = await browser.newContext({ serviceWorkers: 'allow', acceptDownloads: true });
    // Playwright reports a cancelled picker in Firefox before it hands over the chosen files.
    if (ENGINE === 'firefox') {
      await context.addInitScript(() => addEventListener('cancel', (event) => event.stopImmediatePropagation(), true));
    }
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

/** Makes `window.link`, a second HTTP link of the page, to use without going through a screen. */
const makeLink = (page) =>
  page.evaluate(async () => {
    const { createHttpLink } = await import('/link/http.js');
    window.link = createHttpLink();
    window.ended = (ids) =>
      new Promise((resolve) => {
        const look = (list) => {
          const mine = list.filter((item) => ids.includes(item.id));
          if (mine.every((item) => ['done', 'failed', 'cancelled'].includes(item.state))) resolve(mine);
        };
        window.link.onTransferEvent(look);
        window.link.transfers().then(look);
      });
  });

const hashOf = (file) => crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex');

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
    await page.getByText('No machine can be reached right now.').filter({ visible: true }).waitFor();
    assert.equal(await page.getByLabel('Token', { exact: true }).count(), 0, 'It must not ask for a token');

    tracker.setStep('the machine is switched off and says nothing: the interface opens all the same');
    Object.assign(proxy.state, { down: false, silent: true });
    const askedAt = Date.now();
    await page.reload({ waitUntil: 'commit' });
    await page.locator('a.machine', { hasText: 'tower' }).waitFor({ timeout: 6_000 });
    await page.getByText('No machine can be reached right now.').filter({ visible: true }).waitFor({ timeout: 20_000 });
    assert.ok(Date.now() - askedAt < 20_000);
    proxy.wake();

    tracker.setStep('a page left open over an update still gets the files of its own build');
    Object.assign(proxy.state, { down: false, updated: true });
    const ownFile = await page.evaluate(async (url) => (await fetch(url, { cache: 'reload' })).status, `/ui-${proxy.build}/lib/qr.js`);
    assert.equal(ownFile, 200);

    tracker.setStep('the machine is back with another build: the page is the new one at once');
    await page.reload();
    await page.locator('a.machine', { hasText: 'tower' }).waitFor();
    assert.equal(await page.locator('html').getAttribute('data-build'), 'new');
    await workerReady(page, NEW_BUILD);
    await settle(page);
    proxy.state.down = true;
    await page.reload();
    await page.getByText('No machine can be reached right now.').filter({ visible: true }).waitFor();
    assert.equal(await page.locator('html').getAttribute('data-build'), 'new', 'Away again, it is the new one that opens');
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

doorTest('forgetting this browser in one tab signs the others out', async ({ page, context, server, machine, tracker }) => {
  await signIn(page, server.url, machine.token);
  const other = tracker.attach(await context.newPage());
  await other.goto(`${server.url}/#/machines`);
  await other.locator('a.machine', { hasText: 'tower' }).waitFor();
  await page.evaluate(async () => {
    const { createHttpLink } = await import('/link/http.js');
    await createHttpLink().forget();
  });
  await other.getByLabel('Token', { exact: true }).waitFor();
  assert.equal(await other.locator('a.machine').count(), 0);
  assert.deepEqual(
    await other.evaluate(() => [localStorage.getItem('legion.token'), localStorage.getItem('legion.door')]),
    [null, null],
  );
});

doorTest('a new token entered while the machine is away is not taken', async ({ page, server, machine }) => {
  const proxy = await startProxy(server.url);
  try {
    await signIn(page, proxy.url, machine.token);
    await makeLink(page);
    proxy.state.down = true;
    const refused = await page.evaluate(() => window.link.setToken('lgn_wrong').then(() => null, (err) => err.code));
    assert.equal(refused, 'unreachable');
    assert.equal(await page.evaluate(() => localStorage.getItem('legion.token')), machine.token);
  } finally {
    await proxy.stop();
  }
});

doorTest('sends chosen files whole, and goes on after the machine was away', async ({ page, server, machine, tracker }) => {
  const proxy = await startProxy(server.url);
  const inbox = path.join(machine.user, 'inbox');
  const source = path.join(machine.root, 'source');
  fs.mkdirSync(source);
  fs.writeFileSync(path.join(source, 'small & odd #1.txt'), 'hello');
  fs.writeFileSync(path.join(source, 'large.bin'), crypto.randomBytes(24 * 1024 * 1024 + 7));
  fs.writeFileSync(path.join(inbox, 'large.bin'), 'already here');
  try {
    await signIn(page, proxy.url, machine.token);
    await makeLink(page);
    const names = fs.readdirSync(source);
    tracker.setStep('pick two files');
    const choosing = page.waitForEvent('filechooser');
    await page.evaluate(() => {
      window.sent = window.link.upload({ machine: 'tower', dir: '~/inbox' });
    });
    await (await choosing).setFiles(names.map((name) => path.join(source, name)));
    await page.evaluate(() => window.sent);
    tracker.setStep('lose the machine in the middle');
    await page.evaluate(
      () =>
        new Promise((resolve) => {
          window.link.onTransferEvent((list) => {
            if (list.some((item) => item.name === 'large.bin' && item.bytes_done > 0)) resolve();
          });
        }),
    );
    proxy.state.down = true;
    await new Promise((resolve) => setTimeout(resolve, 1_500));
    proxy.state.down = false;
    const items = await page.evaluate(async () => window.ended((await window.sent).ids));
    assert.deepEqual(items.map((item) => [item.state, item.error]), [['done', null], ['done', null]]);
    assert.equal(hashOf(path.join(inbox, 'large (2).bin')), hashOf(path.join(source, 'large.bin')));
    assert.equal(fs.readFileSync(path.join(inbox, 'small & odd #1.txt'), 'utf8'), 'hello');
    assert.equal(fs.readFileSync(path.join(inbox, 'large.bin'), 'utf8'), 'already here');
    assert.equal(fs.readdirSync(inbox).length, 3, 'No partial file stays behind');
  } finally {
    await proxy.stop();
  }
});

doorTest('takes dropped and pasted files through the share screen', async ({ page, server, machine, tracker }) => {
  await signIn(page, server.url, machine.token);
  await page.goto(`${server.url}/#/files/tower/~/inbox`);
  const hand = (type, names, { text = '', into = 'body' } = {}) =>
    page.evaluate(
      ([kind, list, plain, selector]) => {
        const data = new DataTransfer();
        for (const name of list) data.items.add(new File([name], name));
        if (plain) data.setData('text/plain', plain);
        const options = { bubbles: true, cancelable: true };
        const event =
          kind === 'paste'
            ? new ClipboardEvent(kind, { ...options, clipboardData: data })
            : new DragEvent(kind, { ...options, dataTransfer: data });
        // Firefox hands a made-up paste an empty transfer of its own.
        if (kind === 'paste' && !event.clipboardData?.types.length) {
          Object.defineProperty(event, 'clipboardData', { value: data });
        }
        document.querySelector(selector).dispatchEvent(event);
        return { taken: event.defaultPrevented, marked: document.documentElement.hasAttribute('data-files-over') };
      },
      [type, names, text, into],
    );

  tracker.setStep('text is left to the page');
  assert.deepEqual(await hand('dragover', [], { text: 'words' }), { taken: false, marked: false });
  assert.deepEqual(await hand('drop', [], { text: 'words' }), { taken: false, marked: false });

  tracker.setStep('drop files on the open folder');
  assert.deepEqual(await hand('dragover', ['a.txt']), { taken: true, marked: true });
  // A name like any other here. Windows would read a folder in it.
  const odd = process.platform === 'win32' ? 'c_d.txt' : 'c\\d.txt';
  assert.deepEqual(await hand('drop', ['a.txt', 'b.txt', 'c\\d.txt']), { taken: true, marked: false });
  await page.getByRole('button', { name: 'Send to tower' }).click();
  await page.getByRole('button', { name: 'Done' }).click();
  const inbox = path.join(machine.user, 'inbox');
  assert.deepEqual(fs.readdirSync(inbox).sort(), ['a.txt', 'b.txt', odd]);

  tracker.setStep('paste a picture, but not into a text field');
  await page.evaluate(() => document.body.append(Object.assign(document.createElement('input'), { id: 'field' })));
  assert.equal((await hand('paste', ['shot.png'], { into: '#field' })).taken, false);
  assert.equal((await hand('paste', ['shot.png'])).taken, true);
  await page.getByRole('button', { name: 'Send to tower' }).click();
  await page.getByRole('button', { name: 'Done' }).click();
  assert.equal(fs.readFileSync(path.join(inbox, 'shot.png'), 'utf8'), 'shot.png');
});

doorTest('sends a chosen folder with its tree', async ({ page, server, machine }) => {
  const trip = path.join(machine.root, 'trip');
  fs.mkdirSync(path.join(trip, 'day 1'), { recursive: true });
  fs.writeFileSync(path.join(trip, 'day 1', 'a.txt'), 'one');
  fs.writeFileSync(path.join(trip, 'b.txt'), 'two');
  // Names that are hard for some system on the way, the longest included.
  const odd = ['.env', `${'x'.repeat(251)}.txt`, `${'日'.repeat(83)}.txt`];
  if (process.platform !== 'win32') odd.push('Scan 10:20.pdf', 'c\\d.txt', 'CON', 'end.');
  for (const name of odd) fs.writeFileSync(path.join(trip, name), name);
  await signIn(page, server.url, machine.token);
  await makeLink(page);
  const choosing = page.waitForEvent('filechooser');
  await page.evaluate(() => {
    window.sent = window.link.upload({ machine: 'tower', dir: '~/inbox', folder: true });
  });
  await (await choosing).setFiles(trip);
  const items = await page.evaluate(async () => window.ended((await window.sent).ids));
  assert.deepEqual(items.map((item) => [item.name, item.state, item.error]), [['trip', 'done', null]]);
  const arrived = path.join(machine.user, 'inbox', 'trip');
  assert.equal(fs.readFileSync(path.join(arrived, 'day 1', 'a.txt'), 'utf8'), 'one');
  assert.equal(fs.readFileSync(path.join(arrived, 'b.txt'), 'utf8'), 'two');
  for (const name of odd) assert.equal(fs.readFileSync(path.join(arrived, name), 'utf8'), name);
  assert.equal(fs.readdirSync(arrived).length, odd.length + 2);
});
