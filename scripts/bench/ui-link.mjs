#!/usr/bin/env node
// What the interface's data layer costs while nothing much happens: native calls, bytes, timers,
// renders, DOM changes and processor time, with the real app link in front of the sample fleet.
// Time is the page's fake clock, so five minutes take seconds and the counts repeat exactly.
//
// Usage: node scripts/bench/ui-link.mjs [--root <checkout>] [--runs <n>] [--only <regex>] [--json]

import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { createRequire } from 'node:module';
import { fileURLToPath, pathToFileURL } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const argv = process.argv.slice(2);
const flag = (name, fallback) => (argv.includes(name) ? argv[argv.indexOf(name) + 1] : fallback);
const root = path.resolve(flag('--root', path.resolve(HERE, '..', '..')));
const runs = Number(flag('--runs', 3));
const only = new RegExp(flag('--only', '.'));
const UI_ROOT = path.join(root, 'apps', 'ui');
const testModules = [root, path.resolve(HERE, '..', '..')]
  .map((dir) => path.join(dir, 'apps', 'ui', 'test'))
  .find((dir) => fs.existsSync(path.join(dir, 'node_modules', 'playwright-core')));
const { chromium } = createRequire(pathToFileURL(path.join(testModules, 'x.js')))('playwright-core');
const browserPath = [
  process.env.LEGION_CHROME,
  '/usr/bin/google-chrome-stable',
  '/usr/bin/google-chrome',
  '/usr/local/bin/google-chrome',
  '/usr/bin/chromium',
  '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
].find((p) => p && fs.existsSync(p));

const MIME = { '.html': 'text/html', '.css': 'text/css', '.js': 'text/javascript', '.svg': 'image/svg+xml', '.woff2': 'font/woff2' };
const server = http.createServer((req, res) => {
  const { pathname } = new URL(req.url, 'http://x');
  const file = path.join(UI_ROOT, pathname === '/' ? 'index.html' : path.normalize(pathname));
  if (!file.startsWith(UI_ROOT) || !fs.existsSync(file)) {
    res.writeHead(404).end();
    return;
  }
  res.writeHead(200, { 'content-type': MIME[path.extname(file)] || 'application/octet-stream' });
  let text = fs.readFileSync(file);
  // How often the whole interface is drawn again.
  if (pathname === '/app.js') text = String(text).replace('function App() {', 'function App() { window.__count.renders += 1;');
  res.end(text);
});
await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
const base = `http://127.0.0.1:${server.address().port}`;

// Runs in the page before the app: a Tauri shell whose machines are the sample fleet.
function installShell() {
  const count = { calls: {}, out: 0, in: 0, channels: 0, timers: 0, renders: 0, mutations: 0 };
  window.__count = count;
  for (const name of ['setTimeout', 'setInterval']) {
    const real = window[name];
    window[name] = (fn, ms, ...rest) =>
      real(
        typeof fn === 'function'
          ? (...a) => {
              if (!fn.__shell) count.timers += 1;
              return fn(...a);
            }
          : fn,
        ms,
        ...rest,
      );
  }
  const wait = (ms) =>
    new Promise((resolve) => {
      resolve.__shell = true;
      setTimeout(resolve, ms);
    });
  let sample = null;
  const fleet = () => (sample ||= import('/link/mock.js').then((m) => m.createMockLink('multi,desktop,large')));
  const local = new Set(['state', 'transfers', 'update_state']);
  const handlers = {
    state: async () => ({
      ready: true,
      nodes: ['tower', 'pi', 'studio'].map((node) => ({ node, principal: 'device:desktop', role: 'owner', via: 'ssh' })),
      routes: { tower: { kind: 'direct' }, pi: { kind: 'direct' }, studio: { kind: 'direct' } },
    }),
    tools: async ({ on }) => (await fleet()).tools({ on }),
    call: async ({ tool, args, on }) => {
      const answer = await (await fleet()).call(tool, args, { on });
      if (tool === 'sys.info' && answer?.cpu) {
        // A live machine never answers the same load twice.
        const n = (count.calls['sys.info'] || 0) % 7;
        return { ...answer, uptime_s: (answer.uptime_s || 0) + count.calls['sys.info'], cpu: { ...answer.cpu, usage_pct: 5 + n } };
      }
      return answer;
    },
    learn: async () => ({ report: { introducer: 'tower', added: [], updated: [], identity_changed: [], skipped: [] } }),
    transfers: async () => [],
    transfer_watch: async () => 1,
    update_state: async () => ({ phase: 'up_to_date', auto_update: true }),
    update_check: async () => ({ phase: 'up_to_date', auto_update: true, last_checked_at: new Date().toISOString() }),
    media_check_spec: async () => null,
  };
  window.__events = {};
  window.__TAURI__ = {
    event: {
      listen: async (name, fn) => {
        (window.__events[name] ||= []).push(fn);
        return () => {};
      },
    },
    core: {
      Channel: class {
        onmessage = null;
        constructor() {
          count.channels += 1;
        }
      },
      async invoke(command, payload = {}) {
        const key = command === 'call' ? payload.tool : command;
        count.calls[key] = (count.calls[key] || 0) + 1;
        count.out += JSON.stringify(payload).length;
        await wait(local.has(command) ? 1 : key === 'fs.thumb' ? 200 : 20);
        const reply = handlers[command] ? await handlers[command](payload) : null;
        const text = JSON.stringify(reply ?? null);
        count.in += text.length;
        return JSON.parse(text);
      },
    },
  };
  let hidden = false;
  Object.defineProperty(document, 'visibilityState', { get: () => (hidden ? 'hidden' : 'visible') });
  Object.defineProperty(document, 'hidden', { get: () => hidden });
  window.__setHidden = (next) => {
    hidden = next;
    document.dispatchEvent(new Event('visibilitychange'));
  };
  document.addEventListener('DOMContentLoaded', () => {
    new MutationObserver((list) => {
      count.mutations += list.length;
    }).observe(document.body, { subtree: true, childList: true, attributes: true, characterData: true });
  });
}

const total = (calls) => Object.values(calls).reduce((a, b) => a + b, 0);

async function openPage(browser, { hash, phone = false }) {
  const context = await browser.newContext({ viewport: phone ? { width: 390, height: 844 } : { width: 1180, height: 760 } });
  const page = await context.newPage();
  page.on('pageerror', (err) => console.error('page error:', err.message));
  await page.clock.install({ time: new Date('2026-01-05T10:00:00Z') });
  await page.addInitScript(installShell);
  await page.goto(`${base}/${hash}`);
  // Loading modules takes real time, which the fake clock does not know about.
  await page.waitForFunction(() => window.__count.calls.state);
  for (let i = 0; i < 40; i += 1) {
    await page.clock.runFor(100);
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  const cdp = await context.newCDPSession(page);
  await cdp.send('Performance.enable');
  return { context, page, cdp };
}

async function read({ page, cdp }, { gc = false } = {}) {
  if (gc) for (let i = 0; i < 3; i += 1) await cdp.send('HeapProfiler.collectGarbage');
  const { metrics } = await cdp.send('Performance.getMetrics');
  const m = Object.fromEntries(metrics.map((x) => [x.name, x.value]));
  const c = await page.evaluate(() => JSON.parse(JSON.stringify(window.__count)));
  return { ...c, task: m.TaskDuration * 1000, layouts: m.LayoutCount, heap: m.JSHeapUsedSize, listeners: m.JSEventListeners, nodes: m.Nodes };
}

async function measure(env, act) {
  const a = await read(env, { gc: true });
  await act(env);
  const b = await read(env, { gc: true });
  const calls = {};
  for (const [k, v] of Object.entries(b.calls)) if (v - (a.calls[k] || 0)) calls[k] = v - (a.calls[k] || 0);
  const out = { requests: total(calls) };
  for (const k of ['in', 'out', 'channels', 'timers', 'renders', 'mutations', 'task', 'layouts', 'heap', 'listeners', 'nodes']) out[k] = Math.round(b[k] - a[k]);
  out.calls = calls;
  return out;
}

const run = (ms) => (env) => env.page.clock.runFor(ms);
const MINUTES_5 = 5 * 60_000;
const go = async ({ page }, hash, ms = 2000) => {
  await page.evaluate((h) => {
    window.location.hash = h;
  }, hash);
  await page.clock.runFor(ms);
};
const scrollToEnd = async ({ page }) => {
  for (let i = 0; i < 90; i += 1) {
    await page.evaluate(() => {
      let el = document.querySelector('.vlist-item')?.parentElement;
      while (el && !(el.scrollHeight > el.clientHeight + 2 && /auto|scroll/.test(getComputedStyle(el).overflowY))) el = el.parentElement;
      el ||= document.scrollingElement;
      el.scrollTop = Math.min(el.scrollHeight, el.scrollTop + 5000);
    });
    await page.clock.runFor(60);
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
};

const session = async (e) => {
  for (let i = 0; i < 20; i += 1) {
    for (const h of ['#/machines', '#/machines/tower', '#/machines/pi', '#/files/tower/~', '#/activity', '#/settings', '#/machines']) await go(e, h, 20_000);
    await e.page.clock.runFor(40_000);
  }
};

const SCENES = {
  'boot': { hash: '#/machines', boot: true },
  'machines 5 min': { hash: '#/machines', act: run(MINUTES_5) },
  'phone machines 5 min': { hash: '#/machines', phone: true, act: run(MINUTES_5) },
  'overview 5 min': { hash: '#/machines/tower', act: run(MINUTES_5) },
  'folder 5 min': { hash: '#/files/tower/~', act: run(MINUTES_5) },
  'machines hidden 5 min': { hash: '#/machines', act: async (e) => { await e.page.evaluate(() => window.__setHidden(true)); await run(MINUTES_5)(e); } },
  'overview hidden 5 min': { hash: '#/machines/tower', act: async (e) => { await e.page.evaluate(() => window.__setHidden(true)); await run(MINUTES_5)(e); } },
  'folder hidden 5 min': { hash: '#/files/tower/~', act: async (e) => { await e.page.evaluate(() => window.__setHidden(true)); await run(MINUTES_5)(e); } },
  'folder glance away': {
    hash: '#/files/tower/~',
    act: async (e) => {
      await e.page.evaluate(() => window.__setHidden(true));
      await run(10_000)(e);
      await e.page.evaluate(() => window.__setHidden(false));
      await run(3000)(e);
    },
  },
  'switch machines x12': {
    hash: '#/machines/tower',
    act: async (e) => { for (let i = 0; i < 4; i += 1) for (const n of ['pi', 'studio', 'tower']) await go(e, `#/machines/${n}`); },
  },
  'open 5000 items': { hash: '#/files/tower/~', act: (e) => go(e, '#/files/tower//home/me/Archive5000') },
  'scroll 5000 items': { hash: '#/files/tower//home/me/Archive5000', act: scrollToEnd },
  // The first hour fills caches; what the second adds is what a long session leaks.
  'session hour 2': { hash: '#/machines', warm: session, act: session },
};

const median = (list) => [...list].sort((a, b) => a - b)[Math.floor(list.length / 2)];
const browser = await chromium.launch({ executablePath: browserPath, headless: true });
const results = {};
for (const [name, scene] of Object.entries(SCENES)) {
  if (!only.test(name)) continue;
  const list = [];
  for (let i = 0; i < runs; i += 1) {
    const env = await openPage(browser, scene);
    if (scene.boot) {
      const r = await read(env);
      list.push({ requests: total(r.calls), ...r, calls: r.calls });
    } else {
      await scene.warm?.(env);
      list.push(await measure(env, scene.act));
    }
    if (process.env.SHOT) await env.page.screenshot({ path: path.join(process.env.SHOT, `${name.replaceAll(' ', '-')}.png`) });
    await env.context.close();
  }
  const row = {};
  for (const k of Object.keys(list[0])) row[k] = k === 'calls' ? list[0].calls : Math.round(median(list.map((r) => r[k])));
  results[name] = row;
  if (!argv.includes('--json')) {
    const { calls, ...figures } = row;
    console.log(`${name}: ${Object.entries(figures).map(([k, v]) => `${k}=${v}`).join(' ')}`);
    console.log(`  ${Object.entries(calls).sort((a, b) => b[1] - a[1]).map(([k, v]) => `${k} ${v}`).join(', ')}`);
  }
}
if (argv.includes('--json')) console.log(JSON.stringify(results, null, 2));
await browser.close();
server.close();
