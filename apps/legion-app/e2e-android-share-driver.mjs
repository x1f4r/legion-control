#!/usr/bin/env node
// Playwright CDP driver for apps/legion-app/e2e-android-share.sh (Share to Legion).
// Shares arrive the way they do from other apps: `am start` at the share target, or the debug-only
// ShareTestActivity for several files, a streamed source and a withdrawn grant. The screen is read
// and pressed over `adb forward` + the Chrome DevTools Protocol, and what lands is checked on the
// node by BLAKE3.

import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import fs from 'node:fs';
import net from 'node:net';
import path from 'node:path';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const require = createRequire(import.meta.url);
const { chromium } = require(path.resolve(HERE, '../ui/test/node_modules/playwright-core'));

const APP_ID = process.env.E2E_APP_ID || 'com.x1f4r.legion.debug';
const MAIN = `${APP_ID}/com.x1f4r.legion.MainActivity`;
const SHARE_TARGET = `${APP_ID}/com.x1f4r.legion.ShareTarget`;
const HELPER = `${APP_ID}/com.x1f4r.legion.ShareTestActivity`;

const SERIAL = requiredEnv('E2E_ADB_SERIAL');
const SHOTS_DIR = requiredEnv('E2E_SHOTS_DIR');
const RUN_DIR = requiredEnv('E2E_RUN_DIR');
const LEGION_BIN = requiredEnv('E2E_LEGION_BIN');
const SSHD_BIN = requiredEnv('E2E_SSHD_BIN');
const MODE = process.env.E2E_MODE || 'phone';
const DEVICE = MODE === 'tablet' ? 'tablet-e2e' : 'phone-e2e';

const NODES = {
  tower: {
    home: requiredEnv('E2E_NODE_A_HOME'),
    userHome: requiredEnv('E2E_USER_A_HOME'),
    port: Number(requiredEnv('E2E_PORT_A')),
    sshdCfg: requiredEnv('E2E_SSHD_A_CFG'),
    sshdLog: requiredEnv('E2E_SSHD_A_LOG'),
    pidFile: requiredEnv('E2E_SSHD_A_PIDFILE'),
  },
  pi: {
    home: requiredEnv('E2E_NODE_B_HOME'),
    userHome: requiredEnv('E2E_USER_B_HOME'),
    port: Number(requiredEnv('E2E_PORT_B')),
    sshdCfg: requiredEnv('E2E_SSHD_B_CFG'),
    sshdLog: requiredEnv('E2E_SSHD_B_LOG'),
    pidFile: requiredEnv('E2E_SSHD_B_PIDFILE'),
  },
};

const MB = 1024 * 1024;
let activePage = null;
let conn = null;
const skipped = [];
// Checks the brief asks for that this build does not meet yet; printed so a run never hides them.
const gaps = [];

function requiredEnv(name) {
  const value = process.env[name];
  if (!value) throw new Error(`Missing required environment variable: ${name}`);
  return value;
}

function log(msg) {
  process.stdout.write(`[share:${MODE}] ${msg}\n`);
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function adb(args, opts = {}) {
  return execFileSync('adb', ['-s', SERIAL, ...args], {
    encoding: opts.encoding ?? 'utf8',
    maxBuffer: 64 * 1024 * 1024,
    stdio: ['ignore', 'pipe', 'pipe'],
  });
}

function shell(command) {
  return adb(['shell', command]);
}

function quote(text) {
  return `'${String(text).replace(/'/g, `'\\''`)}'`;
}

// ---------------------------------------------------------------------------
// Nodes
// ---------------------------------------------------------------------------

function legionNode(name, args) {
  const node = NODES[name];
  return execFileSync(LEGION_BIN, args, {
    encoding: 'utf8',
    env: { ...process.env, HOME: node.userHome, LEGION_HOME: node.home },
    stdio: ['ignore', 'pipe', 'pipe'],
  });
}

function createInvite(name, role) {
  const node = NODES[name];
  const args = ['pair', '--name', DEVICE, '--role', role, '--host', '10.0.2.2', '--port', String(node.port), '--json'];
  if (role === 'owner') args.push('--allow-owner');
  const parsed = JSON.parse(legionNode(name, args));
  assert.ok(parsed.invite?.startsWith('legion-invite-'), 'unexpected invite');
  return parsed.invite;
}

function setDeviceRole(name, role) {
  const args = ['device.set', `name=${DEVICE}`, `role=${role}`, '--json'];
  if (role === 'owner') args.push('allow_owner=true');
  legionNode(name, args);
  log(`${DEVICE} is now ${role} on ${name}`);
}

function blake3(name, file) {
  const out = JSON.parse(legionNode(name, ['fs.hash', `path=${file}`, '--json']));
  const result = out.result ?? out;
  assert.ok(typeof result.hash === 'string', `fs.hash gave ${JSON.stringify(out)}`);
  return { hash: result.hash, size: Number(result.size) };
}

// Byte i of helper item n is (i * 31 + n) % 251, written to a file here so the node hashes both.
function expectedFile(n, size) {
  const file = path.join(RUN_DIR, `expected-${n}-${size}.bin`);
  if (fs.existsSync(file) && fs.statSync(file).size === size) return file;
  const fd = fs.openSync(file, 'w');
  const chunk = Buffer.alloc(4 * MB);
  for (let written = 0; written < size; ) {
    const len = Math.min(chunk.length, size - written);
    for (let k = 0; k < len; k += 1) chunk[k] = ((written + k) * 31 + n) % 251;
    fs.writeSync(fd, chunk, 0, len);
    written += len;
  }
  fs.closeSync(fd);
  return file;
}

function landed(name, rel) {
  return path.join(NODES[name].userHome, rel);
}

function assertSameFile(name, rel, expected) {
  const target = landed(name, rel);
  assert.ok(fs.existsSync(target), `${rel} did not land on ${name}`);
  const got = blake3(name, target);
  const want = blake3(name, expected);
  assert.equal(got.size, want.size, `${rel}: size`);
  assert.equal(got.hash, want.hash, `${rel}: BLAKE3`);
  log(`${rel} on ${name} matches by BLAKE3 (${got.hash.slice(0, 20)}…, ${got.size} bytes)`);
}

function assertHelperItem(name, rel, n, size) {
  assertSameFile(name, rel, expectedFile(n, size));
}

function listNames(name, rel) {
  const dir = landed(name, rel);
  return fs.existsSync(dir) ? fs.readdirSync(dir) : [];
}

// ---------------------------------------------------------------------------
// sshd control (P1)
// ---------------------------------------------------------------------------

function readPidFile(pidFile) {
  if (!fs.existsSync(pidFile)) return null;
  const n = Number(fs.readFileSync(pidFile, 'utf8').trim());
  return Number.isInteger(n) && n > 1 ? n : null;
}

function sessionPids(node) {
  const sshdPid = readPidFile(node.pidFile);
  const parents = new Map();
  const found = new Set();
  for (const entry of fs.readdirSync('/proc')) {
    if (!/^\d+$/.test(entry)) continue;
    const pid = Number(entry);
    if (pid === process.pid || pid === sshdPid) continue;
    try {
      const stat = fs.readFileSync(`/proc/${pid}/stat`, 'utf8');
      parents.set(pid, Number(stat.slice(stat.lastIndexOf(')') + 2).split(' ')[1]));
      if (fs.readFileSync(`/proc/${pid}/environ`, 'utf8').includes(`LEGION_HOME=${node.home}\0`)) found.add(pid);
    } catch {
      // Exited, or not ours.
    }
  }
  // sshd starts a process for a connection, and that one another: all below it belong to the machine.
  for (const pid of parents.keys()) {
    for (let up = parents.get(pid); up > 1; up = parents.get(up)) {
      if (up !== sshdPid) continue;
      found.add(pid);
      break;
    }
  }
  return [...found];
}

async function waitForPort(port, open, timeoutMs = 8000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const isOpen = await new Promise((resolve) => {
      const s = net.connect(port, '127.0.0.1');
      s.once('connect', () => {
        s.destroy();
        resolve(true);
      });
      s.once('error', () => resolve(false));
    });
    if (isOpen === open) return;
    await sleep(100);
  }
  throw new Error(`127.0.0.1:${port} did not become ${open ? 'open' : 'closed'}`);
}

async function stopNode(name) {
  const node = NODES[name];
  const pid = readPidFile(node.pidFile);
  for (const p of sessionPids(node)) {
    try {
      process.kill(p, 'SIGKILL');
    } catch {
      // Gone already.
    }
  }
  if (pid) {
    try {
      process.kill(pid, 'SIGTERM');
    } catch {
      // Gone already.
    }
  }
  fs.rmSync(node.pidFile, { force: true });
  await waitForPort(node.port, false);
  log(`${name} is off`);
}

async function startNode(name) {
  const node = NODES[name];
  const child = spawn(SSHD_BIN, ['-D', '-e', '-f', node.sshdCfg, '-E', node.sshdLog], { detached: true, stdio: 'ignore' });
  child.unref();
  fs.writeFileSync(node.pidFile, `${child.pid}\n`);
  await waitForPort(node.port, true);
  log(`${name} is on again`);
}

// ---------------------------------------------------------------------------
// WebView over CDP
// ---------------------------------------------------------------------------

function findFreePort() {
  return new Promise((resolve, reject) => {
    const server = net.createServer();
    server.unref();
    server.on('error', reject);
    server.listen(0, '127.0.0.1', () => {
      const { port } = server.address();
      server.close(() => resolve(port));
    });
  });
}

async function connectWebView(timeoutMs = 40000) {
  const deadline = Date.now() + timeoutMs;
  let socket = '';
  while (Date.now() < deadline && !socket) {
    let pid = '';
    try {
      pid = shell(`pidof ${APP_ID}`).trim().split(/\s+/)[0] || '';
    } catch {
      pid = '';
    }
    if (pid && shell('cat /proc/net/unix').includes(`webview_devtools_remote_${pid}`)) {
      socket = `webview_devtools_remote_${pid}`;
    } else {
      await sleep(300);
    }
  }
  assert.ok(socket, 'no WebView DevTools socket');
  const port = await findFreePort();
  adb(['forward', `tcp:${port}`, `localabstract:${socket}`]);
  let browser = null;
  let why = '';
  while (Date.now() < deadline && !browser) {
    try {
      const res = await fetch(`http://127.0.0.1:${port}/json`);
      const targets = await res.json();
      if (targets.some((t) => t.type === 'page' && /tauri\.localhost|^http:\/\/localhost/.test(t.url))) {
        // A WebView has no browser contexts, which Playwright's defaults try to set up.
        browser = await chromium.connectOverCDP(`http://127.0.0.1:${port}`, { noDefaults: true });
      } else {
        why = `pages: ${JSON.stringify(targets.map((t) => `${t.type} ${t.url}`))}`;
      }
    } catch (err) {
      // Not ready yet.
      why = err.message;
    }
    if (!browser) await sleep(250);
  }
  assert.ok(browser, `could not attach to the WebView: ${why}`);
  let page = null;
  while (Date.now() < deadline && !page) {
    for (const ctx of browser.contexts()) {
      for (const candidate of ctx.pages()) {
        if (/tauri\.localhost|^http:\/\/localhost/.test(candidate.url())) {
          // A recreated activity leaves the old page alive for a moment; marked pages never count.
          const ready = await candidate
            .evaluate(
              () => !window.__e2eStale && Boolean(document.querySelector('#root > *')) && document.visibilityState === 'visible',
            )
            .catch(() => false);
          if (ready) page = candidate;
        }
      }
    }
    if (!page) await sleep(250);
  }
  assert.ok(page, 'no Legion page in the WebView');
  page.on('console', (msg) => {
    if (msg.type() === 'error') log(`console.error: ${msg.text()}`);
  });
  page.on('pageerror', (err) => log(`pageerror: ${err.message}`));
  activePage = page;
  return {
    page,
    async close() {
      await browser.close().catch(() => {});
      try {
        adb(['forward', '--remove', `tcp:${port}`]);
      } catch {
        // Already removed.
      }
    },
  };
}

/** Marks the page an activity restart is about to replace, so `reconnect` waits for the new one. */
async function markStale(page) {
  await page.evaluate(() => {
    window.__e2eStale = true;
  });
}

async function reconnect() {
  if (conn) await conn.close();
  conn = await connectWebView();
  return conn.page;
}

function invoke(page, command, args = {}) {
  return page.evaluate(([c, a]) => window.__TAURI__.core.invoke(c, a), [command, args]);
}

// ---------------------------------------------------------------------------
// Screens and shots
// ---------------------------------------------------------------------------

let shotCount = 0;
async function shot(page, name) {
  await page.evaluate(() => document.activeElement?.blur?.()).catch(() => {});
  await sleep(450);
  fs.mkdirSync(SHOTS_DIR, { recursive: true });
  shotCount += 1;
  const file = path.join(SHOTS_DIR, `${MODE}-${String(shotCount).padStart(2, '0')}-${name}.png`);
  const png = adb(['exec-out', 'screencap', '-p'], { encoding: 'buffer' });
  assert.ok(png.length > 1000, `screenshot ${name} is empty`);
  fs.writeFileSync(file, png);
  log(`shot ${path.basename(file)}`);
}

// The page's own theme attribute, with the system night mode beside it so the status bar matches.
async function setTheme(page, theme) {
  shell(`cmd uimode night ${theme === 'dark' ? 'yes' : 'no'}`);
  await page.evaluate((t) => {
    if (t) document.documentElement.dataset.theme = t;
    else delete document.documentElement.dataset.theme;
  }, theme);
  await sleep(700);
}

// Light and dark of the same moment.
async function shots(page, name) {
  await setTheme(page, 'light');
  await shot(page, `${name}-light`);
  await setTheme(page, 'dark');
  await shot(page, `${name}-dark`);
  await setTheme(page, '');
}

async function shareOpen(page, timeoutMs = 20000) {
  await page.locator('.share-layer').waitFor({ state: 'visible', timeout: timeoutMs });
}

async function shareClosed(page, timeoutMs = 10000) {
  await page.locator('.share-layer').waitFor({ state: 'detached', timeout: timeoutMs });
}

async function cardTitle(page) {
  const [title] = await page.locator('.share-card-title').allTextContents().catch(() => []);
  return title ?? '';
}

async function waitCard(page, pattern, timeoutMs = 60000, { failOn = null } = {}) {
  const deadline = Date.now() + timeoutMs;
  let last = '';
  while (Date.now() < deadline) {
    last = await cardTitle(page);
    if (pattern.test(last)) return last;
    if (failOn && failOn.test(last)) throw new Error(`share screen said "${last}" while waiting for ${pattern}`);
    await sleep(200);
  }
  throw new Error(`share screen never said ${pattern}; last "${last}"`);
}

async function barLabels(page) {
  return (await page.locator('.share-bar button').allTextContents()).map((s) => s.trim());
}

async function press(page, label) {
  await page.locator('.share-bar button', { hasText: label }).first().click();
}

/** Where closing is all that is left, only the arrow at the top does it. */
async function close(page) {
  assert.deepEqual(await barLabels(page), []);
  await page.locator('.share-head').getByRole('button', { name: 'Close' }).click();
}

async function waitChoose(page) {
  await shareOpen(page);
  await page.locator('.share-machines[data-settled], [role="radiogroup"][data-settled]').first().waitFor({ timeout: 30000 });
}

async function pick(page, machine) {
  const radio = page.getByRole('radio', { name: new RegExp(`^${machine}\\b`) });
  await radio.click();
  assert.equal(await radio.getAttribute('aria-checked'), 'true', `${machine} is not selected`);
}

async function sendTo(page, machine) {
  await pick(page, machine);
  await page.locator('.share-bar button', { hasText: `Send to ${machine}` }).click();
}

// Each machine's status dot is centred on the first line of its name, at any text size.
async function dotsOnFirstLine(page, what) {
  const off = await page.evaluate(() =>
    [...document.querySelectorAll('.share-machine')].map((row) => {
      const dot = row.querySelector('.share-machine-dot').getBoundingClientRect();
      const range = document.createRange();
      range.selectNodeContents(row.querySelector('.share-machine-name'));
      const line = range.getClientRects()[0];
      return Math.abs(dot.top + dot.height / 2 - (line.top + line.height / 2));
    }),
  );
  assert.ok(off.length > 0 && off.every((d) => d <= 1), `${what}: status dots are off their line by ${off}`);
}

async function noSidewaysScroll(page, what) {
  const wide = await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
  assert.ok(wide <= 1, `${what}: page scrolls sideways by ${wide}px`);
}

function appInFront() {
  const out = shell('dumpsys activity activities');
  const line = out.split('\n').find((l) => /topResumedActivity|mResumedActivity|ResumedActivity:/.test(l)) || '';
  return line.includes(APP_ID);
}

async function waitAppLeft(timeoutMs = 8000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (!appInFront()) return;
    await sleep(200);
  }
  throw new Error('Legion stayed in front after leaving the share screen');
}

// ---------------------------------------------------------------------------
// Sharing in
// ---------------------------------------------------------------------------

function wake() {
  shell('input keyevent KEYCODE_WAKEUP');
  if (/isKeyguardShowing=true/.test(shell('dumpsys window'))) {
    shell('input keyevent KEYCODE_MENU');
    shell('wm dismiss-keyguard');
  }
}

function shareText(text) {
  wake();
  shell(`am start -a android.intent.action.SEND -t text/plain --es android.intent.extra.TEXT ${quote(text)} -n ${SHARE_TARGET}`);
}

function shareFiles({ count = 3, size = 200000, pipe = -1, prefix = '', names = [], single = false } = {}) {
  const extras = [`--ei count ${count}`, `--el size ${size}`];
  if (pipe >= 0) extras.push(`--ei pipe ${pipe}`);
  if (prefix) extras.push(`--es prefix ${prefix}`);
  if (names.length) extras.push(`--es names ${quote(names.join('|'))}`);
  if (single) extras.push('--ez single true');
  wake();
  shell(`am start -n ${HELPER} ${extras.join(' ')}`);
}

function launchApp() {
  shell(`am start -n ${MAIN}`);
}

function pssKb() {
  const out = shell(`dumpsys meminfo ${APP_ID}`);
  const m = out.match(/TOTAL PSS:\s+(\d+)/) || out.match(/^\s*TOTAL\s+(\d+)/m);
  return m ? Number(m[1]) : 0;
}

async function transferBy(page, name) {
  const list = await invoke(page, 'transfers');
  return (list || []).find((t) => t.name === name || t.name.startsWith(name.replace(/\.[^.]+$/, '')));
}

async function waitTransfer(page, name, test, timeoutMs, label) {
  const deadline = Date.now() + timeoutMs;
  let last = null;
  while (Date.now() < deadline) {
    last = await transferBy(page, name);
    if (last && test(last)) return last;
    await sleep(250);
  }
  throw new Error(`${label}: ${JSON.stringify(last)}`);
}

function notificationsOfApp() {
  const out = shell('dumpsys notification --noredact');
  const records = out.split(/\n\s*NotificationRecord\(/).slice(1);
  return records
    .filter((r) => r.includes(`pkg=${APP_ID}`))
    .map((r) => {
      const title = (r.match(/android\.title=String \(([^)]*)\)/) || [])[1] || '';
      const text = (r.match(/android\.text=String \(([^)]*)\)/) || [])[1] || '';
      const ongoing = /flags=0x[0-9a-f]*/.test(r) && /ONGOING_EVENT|FOREGROUND_SERVICE/.test(r);
      const actions = [...r.matchAll(/\[\d+\] "([^"]*)" -> PendingIntent/g)].map((m) => m[1]);
      return { title, text, ongoing, actions };
    });
}

/**
 * Removes what earlier steps left. Android folds many notifications of one app into a group, and a
 * tap on the folded group opens the app and not the notification.
 */
function clearNotifications() {
  const had = notificationsOfApp().length;
  const said = shell(`su 0 service call notification 1 s16 ${APP_ID} i32 0`);
  const left = notificationsOfApp().filter((n) => !n.ongoing);
  log(`cleared notifications: ${had}, then ${left.length}`);
  assert.deepEqual(left, [], `Android kept the notifications: ${said}`);
}

// ---------------------------------------------------------------------------
// Phone suite
// ---------------------------------------------------------------------------

async function pairOwner(page) {
  await page.getByRole('heading', { name: /Pair this device/i }).waitFor({ state: 'visible', timeout: 20000 });
  const invite = createInvite('tower', 'owner');
  const nameInput = page.locator('label.field:has-text("Name this device") input');
  await nameInput.waitFor({ state: 'visible', timeout: 15000 });
  await nameInput.fill(DEVICE);
  const inviteBox = page.locator('textarea[placeholder*="invite"]');
  if (!(await inviteBox.isVisible().catch(() => false))) {
    await page.getByRole('button', { name: 'Paste invite' }).click();
  }
  await inviteBox.fill(invite);
  await inviteBox.blur();
  await sleep(300);
  await page.getByRole('button', { name: /^Pair (with tower|device)$/ }).click();
  for (const machine of ['tower', 'pi']) {
    await page.locator('a.machine', { hasText: machine }).first().waitFor({ state: 'visible', timeout: 45000 });
  }
  log('paired with tower; pi came through the fleet');
}

async function nothingYet(page) {
  log('Before pairing: files show E2, text shows E1');
  shareFiles({ count: 2, prefix: 'early' });
  await shareOpen(page);
  await waitCard(page, /^No machines yet$/);
  assert.deepEqual(await barLabels(page), ['Pair a machine']);
  await shots(page, 'e2-no-machines');
  await press(page, 'Pair a machine');
  await shareClosed(page);
  await page.getByRole('heading', { name: /Pair this device/i }).waitFor({ state: 'visible', timeout: 15000 });
}

async function textAndLinks(page) {
  log('Text and a link, warm: E1, then Close and Back return to the app shared from');
  shareText('Notes from the call about the backup plan');
  await shareOpen(page);
  await waitCard(page, /^Nothing to send$/);
  assert.match(await page.locator('.share-summary-sub').textContent(), /^Text/);
  await shots(page, 'e1-text');
  await close(page);
  await shareClosed(page);
  await waitAppLeft();
  assert.equal(await invoke(page, 'share_pending'), null, 'a closed share is still held');

  shareText('https://files.example/reports/q3.pdf');
  await shareOpen(page);
  await waitCard(page, /^Nothing to send$/);
  assert.equal((await page.locator('.share-summary-name .share-plain').textContent()).trim(), 'files.example');
  await shot(page, 'e1-link');
  shell('input keyevent KEYCODE_BACK');
  await shareClosed(page);
  await waitAppLeft();

  log('Text, cold: Legion starts from the share');
  shell(`am force-stop ${APP_ID}`);
  shareText('Cold start: a list of things to bring');
  page = await reconnect();
  await shareOpen(page, 30000);
  await waitCard(page, /^Nothing to send$/);
  await shot(page, 'e1-text-cold');
  await close(page);
  await shareClosed(page);
  return page;
}

async function oneFile(page) {
  log('One file from shared storage, the way the brief shares it with am');
  const name = 'notes-2041.txt';
  const local = path.join(RUN_DIR, name);
  fs.writeFileSync(local, Array.from({ length: 4000 }, (_, i) => `line ${i} of the shared notes\n`).join(''));
  adb(['push', local, `/sdcard/Download/${name}`]);
  let uri = '';
  for (let attempt = 0; attempt < 40 && !uri; attempt += 1) {
    const rows = shell(`content query --uri content://media/external/file --projection _id --where "_display_name='${name}'"`);
    const id = (rows.match(/_id=(\d+)/) || [])[1];
    if (id) uri = `content://media/external/file/${id}`;
    else await sleep(500);
  }
  assert.ok(!fs.existsSync(landed('tower', 'Downloads')), 'Downloads should not exist on tower yet');
  if (uri) {
    shell('logcat -c');
    wake();
    shell(`am start -a android.intent.action.SEND -t text/plain --eu android.intent.extra.STREAM ${uri} --grant-read-uri-permission -n ${SHARE_TARGET}`);
    await shareOpen(page);
    let outcome = '';
    for (const deadline = Date.now() + 30000; !outcome && Date.now() < deadline; ) {
      if (await page.locator('.share-machines[data-settled]').count()) outcome = 'choose';
      else if (/^Nothing to send$/.test(await cardTitle(page))) outcome = 'unreadable';
      else await sleep(200);
    }
    assert.ok(outcome, 'the shared file neither reached the picker nor showed E1');
    if (outcome === 'choose') {
      await sendTo(page, 'tower');
      await waitCard(page, /^Sent to tower$/, 60000, { failOn: /^Couldn't|^This |can no longer be read/ });
      assertSameFile('tower', `Downloads/${name}`, local);
      await press(page, 'Done');
      await shareClosed(page);
      return;
    }
    const refused = /assuming permission denied/.test(adb(['logcat', '-d']));
    assert.ok(refused, 'the MediaStore file was unreadable for a reason other than the refused shell grant');
    skipped.push('one MediaStore file through am (Android refuses the shell\'s grant on this image: "caller is holding WM lock"); Legion showed E1, as it should for an unreadable file');
    await close(page);
    await shareClosed(page);
  } else {
    skipped.push('one MediaStore file through am (MediaStore never listed it)');
  }

  log('One file with a real grant (SEND, one stream): the default folder is created');
  shareFiles({ count: 1, size: 150000, prefix: 'single', single: true });
  await waitChoose(page);
  assert.match((await page.locator('.share-folder .share-machine-name').textContent()).trim(), /\bDownloads$/);
  await pick(page, 'tower');
  await shots(page, 'choose-one');
  await press(page, 'Send to tower');
  await waitCard(page, /^Sent to tower$/, 60000, { failOn: /^Couldn't|^This |can no longer be read/ });
  await shots(page, 'done-one');
  assertHelperItem('tower', 'Downloads/single-1.bin', 0, 150000);
  log('the default folder was created by the first send');
  await press(page, 'Done');
  await shareClosed(page);
}

/** What another app's window shows, such as the system's file picker; empty while it moves. */
function outside() {
  let xml = '';
  try {
    shell('rm -f /sdcard/legion-ui.xml; uiautomator dump /sdcard/legion-ui.xml');
    xml = shell('cat /sdcard/legion-ui.xml');
  } catch {
    // The window was still moving.
  }
  return [...xml.matchAll(/<node [^>]*>/g)].map(([tag]) => {
    const [x1, y1, x2, y2] = (tag.match(/ bounds="\[(\d+),(\d+)\]\[(\d+),(\d+)\]"/) || [0, 0, 0, 0, 0]).slice(1).map(Number);
    return {
      text: (tag.match(/ text="([^"]*)"/) || [])[1] ?? '',
      id: (tag.match(/ resource-id="([^"]*)"/) || [])[1] ?? '',
      x: Math.round((x1 + x2) / 2),
      y: Math.round((y1 + y2) / 2),
    };
  });
}

/** Taps `text` in another app's window; until it shows, `reveal` may bring it out. */
async function tapOutside(text, timeoutMs = 20000, reveal = () => {}) {
  const deadline = Date.now() + timeoutMs;
  let nodes = [];
  while (Date.now() < deadline) {
    nodes = outside();
    const hit = nodes.find((n) => n.text.trim() === text.trim() && n.y > 0);
    if (hit) {
      shell(`input tap ${hit.x} ${hit.y}`);
      return;
    }
    reveal(nodes);
    await sleep(500);
  }
  throw new Error(`"${text}" never showed outside Legion; saw ${JSON.stringify(nodes.map((n) => n.text).filter(Boolean))}`);
}

async function uploadedNotification(name) {
  const deadline = Date.now() + 15000;
  let titles = [];
  while (Date.now() < deadline) {
    titles = notificationsOfApp().map((n) => n.title);
    if (titles.includes(`Uploaded ${name}`)) return;
    await sleep(500);
  }
  throw new Error(`no "Uploaded ${name}" notification; titles ${JSON.stringify(titles)}`);
}

async function namesStayAsTheyAre(page) {
  log('Files keep their own names: a leading dot, a colon, spaces around');
  const names = ['.env', 'Scan 10:20.pdf', ' spaced out .txt '];
  shareFiles({ names, size: 40000 });
  await waitChoose(page);
  await shot(page, 'choose-names');
  await sendTo(page, 'tower');
  await waitCard(page, /^Sent to tower$/, 60000, { failOn: /^Couldn't|^This |can no longer be read/ });
  log(`on tower: ${JSON.stringify(listNames('tower', 'Downloads'))}`);
  names.forEach((name, i) => assertHelperItem('tower', `Downloads/${name}`, i, 40000));
  await press(page, 'Done');
  await shareClosed(page);

  log('The same names in the "Uploaded" notification');
  const dir = landed('tower', 'named');
  fs.mkdirSync(dir);
  for (const [i, name] of names.entries()) {
    const uri = `content://com.x1f4r.sharetest.files/file/${i}/40000/${encodeURIComponent(name)}`;
    await invoke(page, 'transfer_upload_test_files', { machine: 'tower', dir, files: [{ name, uri, size: 40000 }] });
    await uploadedNotification(name);
    assertHelperItem('tower', `named/${name}`, i, 40000);
  }

  log('A file with spaces in its name, chosen in the system picker');
  const picked = ' picked  by hand.txt';
  const local = path.join(RUN_DIR, 'picked.txt');
  fs.writeFileSync(local, 'chosen in the system picker\n'.repeat(50));
  adb(['push', local, '/data/local/tmp/picked.txt']);
  shell(`cp /data/local/tmp/picked.txt ${quote(`/sdcard/Download/${picked}`)}`);
  shell('content call --uri content://media --method scan_volume --arg external_primary');
  // Done went back to the app shared from, and Android opens no picker for an app behind another one.
  launchApp();
  for (const deadline = Date.now() + 10000; !appInFront(); await sleep(200)) {
    assert.ok(Date.now() < deadline, 'Legion did not come to the front');
  }
  const upload = invoke(page, 'transfer_upload', { machine: 'tower', dir, handles: null });
  upload.catch(() => {});
  await tapOutside(picked);
  const result = await upload;
  assert.equal(result?.ids?.length, 1, `unexpected upload result: ${JSON.stringify(result)}`);
  await uploadedNotification(picked);
  assertSameFile('tower', `named/${picked}`, local);
}

async function severalFilesWithAStream(page) {
  log('Three files, one served through a pipe');
  const size = 3 * MB;
  shareFiles({ count: 3, size, pipe: 1 });
  await waitChoose(page);
  assert.equal(await page.getByRole('radio', { name: /^tower\b/ }).getAttribute('aria-checked'), 'true', 'last machine is not preselected');
  await dotsOnFirstLine(page, 'choose');
  await shots(page, 'choose-three');

  // A new text size reaches the page where it is, without a new activity.
  log('Larger text');
  const textSize = () =>
    page.locator('.share-title').evaluate((el) => parseFloat(getComputedStyle(el).fontSize));
  const usual = await textSize();
  shell('settings put system font_scale 2.0');
  await sleep(2500);
  assert.ok((await textSize()) > usual * 1.5, 'the page did not follow the larger text');
  await waitChoose(page);
  await noSidewaysScroll(page, 'choose at 200% text');
  await dotsOnFirstLine(page, 'choose at 200% text');
  await shot(page, 'choose-three-large-text');
  shell('settings put system font_scale 1.0');
  await sleep(2500);
  assert.equal(await textSize(), usual);

  // A new display size recreates the activity: the held share must come back in the new page.
  log('Another display size');
  for (const density of ['480', 'reset']) {
    await markStale(page);
    shell(`wm density ${density}`);
    await sleep(2500);
    page = await reconnect();
    await waitChoose(page);
  }
  assert.equal(await page.getByRole('radio', { name: /^tower\b/ }).getAttribute('aria-checked'), 'true', 'the choice was lost');

  await press(page, 'Send to tower');
  await waitCard(page, /^Sent to tower$/, 90000, { failOn: /^Couldn't|^This |can no longer be read/ });
  await shot(page, 'done-three');
  assertHelperItem('tower', 'Downloads/IMG_2041.jpg', 0, size);
  assertHelperItem('tower', 'Downloads/clip-2.mp4', 1, size);
  assertHelperItem('tower', 'Downloads/IMG_2043.jpg', 2, size);
  await press(page, 'Done');
  await shareClosed(page);

  log('The same name again lands beside it');
  shareFiles({ count: 1, size: 100000, single: true });
  await waitChoose(page);
  await sendTo(page, 'tower');
  await waitCard(page, /^Sent to tower$/, 60000, { failOn: /^Couldn't|^This |can no longer be read/ });
  const detail = (await page.locator('.share-card-detail').textContent()).trim();
  assert.equal(detail, 'IMG_2041.jpg already existed there.');
  await shots(page, 'done-renamed');
  assertHelperItem('tower', 'Downloads/IMG_2041 (2).jpg', 0, 100000);
  assertHelperItem('tower', 'Downloads/IMG_2041.jpg', 0, size);
  await press(page, 'Done');
  await shareClosed(page);
  return page;
}

async function bigFileMemoryAndRotation(page) {
  const freeKb = Number((shell('df -k /data | tail -1').trim().split(/\s+/)[3]) || 0);
  const size = freeKb > 3 * 1024 * 1024 ? 1024 * MB : 256 * MB;
  if (size < 1024 * MB) skipped.push(`1 GB memory check ran with ${size / MB} MB (emulator has ${Math.round(freeKb / 1024)} MB free)`);
  log(`A ${size / MB} MB file: memory stays flat, Preparing and Sending, rotate mid-send`);
  shareFiles({ count: 1, size, prefix: 'big' });
  await waitChoose(page);
  const base = pssKb();
  let peak = base;
  const sampler = setInterval(() => {
    try {
      peak = Math.max(peak, pssKb());
    } catch {
      // Sampling is best effort.
    }
  }, 1000);
  try {
    await sendTo(page, 'tower');
    await waitCard(page, /^Preparing$/, 60000);
    await shots(page, 'preparing');
    await waitCard(page, /^Sending to tower$/, 300000);
    await page.waitForFunction(() => Number(document.querySelector('.share-progress')?.getAttribute('aria-valuenow') || 0) > 2, null, { timeout: 120000 }).catch(() => {});
    await shots(page, 'sending');
    shell('settings put system accelerometer_rotation 0');
    shell('settings put system user_rotation 1');
    await sleep(2000);
    await noSidewaysScroll(page, 'sending, landscape');
    await shot(page, 'sending-landscape');
    shell('settings put system user_rotation 0');
    await sleep(1500);
    await waitCard(page, /^Sent to tower$/, 900000, { failOn: /^Couldn't|^This |can no longer be read/ });
  } finally {
    clearInterval(sampler);
  }
  const grewMb = (peak - base) / 1024;
  log(`PSS ${Math.round(base / 1024)} MB before, ${Math.round(peak / 1024)} MB at most (+${grewMb.toFixed(1)} MB)`);
  assert.ok(grewMb <= 32, `memory grew by ${grewMb.toFixed(1)} MB while sending`);
  assertHelperItem('tower', 'Downloads/big-1.bin', 0, size);
  await press(page, 'Done');
  await shareClosed(page);
}

async function oneNotificationForTwenty(page) {
  log('Twenty files: exactly one completion notification');
  shareFiles({ count: 20, size: 20000, prefix: 'batch' });
  await waitChoose(page);
  await sendTo(page, 'tower');
  await waitCard(page, /^Sent to tower$/, 90000, { failOn: /^Couldn't|^This |can no longer be read/ });
  assert.match(await page.locator('.share-card-line').textContent(), /^20 items/);
  await press(page, 'Done');
  await shareClosed(page);
  await sleep(2500);
  const mine = notificationsOfApp();
  const done = mine.filter((n) => n.title === 'Sent to tower' && /^20 items/.test(n.text));
  const perFile = mine.filter((n) => /batch-\d+\.bin/.test(`${n.title} ${n.text}`));
  log(`notifications from Legion: ${JSON.stringify(mine)}`);
  assert.equal(done.length, 1, 'expected one "Sent to tower · 20 items" notification');
  assert.equal(perFile.length, 0, 'a file of the batch got its own notification');
  for (let i = 1; i <= 20; i += 1) assertHelperItem('tower', `Downloads/batch-${i}.bin`, i - 1, 20000);
}

async function unreachableThenRetry(page) {
  log('tower is off: P1, then on again and Try again completes');
  await stopNode('tower');
  shareFiles({ count: 2, size: 500000, prefix: 'retry' });
  await waitChoose(page);
  await sendTo(page, 'tower');
  await waitCard(page, /^Couldn't reach tower$/, 240000, { failOn: /^Sent to/ });
  assert.deepEqual(await barLabels(page), ['Cancel', 'Try again']);
  await shots(page, 'p1-unreachable');
  await startNode('tower');
  await press(page, 'Try again');
  await waitCard(page, /^Sent to tower$/, 180000, { failOn: /can no longer be read/ });
  await shot(page, 'p1-retried-done');
  assertHelperItem('tower', 'Downloads/retry-1.bin', 0, 500000);
  assertHelperItem('tower', 'Downloads/retry-2.bin', 1, 500000);
  await press(page, 'Done');
  await shareClosed(page);
}

async function cancelMidway(page) {
  log('Cancel mid-way leaves nothing under the name on the node');
  const size = 400 * MB;
  shareFiles({ count: 1, size, prefix: 'cancel' });
  await waitChoose(page);
  await sendTo(page, 'tower');
  await waitTransfer(page, 'cancel-1.bin', (t) => t.phase === 'sending' && t.bytes_done > 4 * MB, 300000, 'never started sending');
  await press(page, 'Cancel');
  await shareClosed(page);
  await waitTransfer(page, 'cancel-1.bin', (t) => t.state === 'cancelled', 30000, 'never cancelled');
  await sleep(1500);
  const names = listNames('tower', 'Downloads');
  assert.ok(!names.some((n) => /^cancel-1( \(\d+\))?\.bin$/.test(n)), `a cancelled file is on the node: ${names}`);
  // The node keeps an upload's resumable `<name>.legion-part` when the sender goes away, and
  // nothing lets a sender say "discard it" yet. Until that exists this is recorded, not passed.
  const part = names.find((n) => n === 'cancel-1.bin.legion-part');
  if (part) {
    const listed = JSON.stringify(JSON.parse(legionNode('tower', ['fs.list', 'path=~/Downloads', '--json']))).includes(part);
    log(`left resumable part ${part}${listed ? ', and fs.list shows it' : ''}`);
    gaps.push(`Cancel leaves ${part} on the node until it can discard an abandoned upload`);
  } else {
    log('no part file left');
  }
}

const active = (t) => ['queued', 'running', 'paused', 'cancelling'].includes(t.state);

/** Uploads `names`, all the same made-up file of `size` bytes, into `dir`; gives the ids. */
async function uploadMadeUp(page, dir, names, size, { machine = 'tower', kind = 'file' } = {}) {
  const files = names.map((name) => ({
    name,
    uri: `content://com.x1f4r.sharetest.files/${kind}/0/${size}/${encodeURIComponent(name)}`,
    size,
  }));
  const { ids } = await invoke(page, 'transfer_upload_test_files', { machine, dir, files });
  assert.equal(ids.length, names.length);
  return ids;
}

async function cancelNearTheEnd(page) {
  log('Cancel near the end: done if the file is there, cancelled if it is not');
  launchApp();
  const dir = landed('tower', 'late');
  fs.mkdirSync(dir);
  const size = 60 * MB;
  const ends = [];
  for (const share of [0.5, 0.97, 1, 1]) {
    const name = `late-${ends.length + 1}.bin`;
    const [id] = await uploadMadeUp(page, dir, [name], size);
    // Watched and cancelled inside the page: a round trip through adb would come too late.
    const ended = await page.evaluate(
      async ([want, enough]) => {
        const { invoke: call } = window.__TAURI__.core;
        const until = Date.now() + 60_000;
        for (;;) {
          const t = (await call('transfers')).find((each) => each.id === want);
          if (Date.now() > until) return { ...t, late: 'never sent that much' };
          if (t.state === 'done' || t.state === 'failed') return { ...t, early: true };
          if (t.phase === 'sending' && t.bytes_done >= enough) break;
        }
        await call('transfer_control', { id: want, action: 'cancel' }).catch(() => {});
        for (;;) {
          const t = (await call('transfers')).find((each) => each.id === want);
          if (!['running', 'cancelling'].includes(t.state)) return t;
          if (Date.now() > until) return { ...t, late: 'never ended' };
          await new Promise((next) => setTimeout(next, 50));
        }
      },
      [id, Math.floor(size * share)],
    );
    assert.ok(!ended.late, `${name} ${ended.late}: ${JSON.stringify(ended)}`);
    await sleep(1000);
    const there = fs.existsSync(path.join(dir, name));
    ends.push(`${share * 100}%: ${ended.state}${ended.early ? ' before the cancel' : ''}, file ${there ? 'there' : 'not there'}`);
    assert.equal(ended.state, there ? 'done' : 'cancelled', ends.join('; '));
    if (there) assertHelperItem('tower', `late/${name}`, 0, size);
  }
  log(ends.join('; '));
}

/** The processes that serve tower's connections, without sshd itself. */
function servingPids(name) {
  const bin = fs.realpathSync(LEGION_BIN);
  return sessionPids(NODES[name]).filter((pid) => {
    try {
      return fs.readlinkSync(`/proc/${pid}/exe`).replace(/ \(deleted\)$/, '') === bin;
    } catch {
      return false;
    }
  });
}

/** Holds processes still, so that they neither answer nor hang up, until the returned function is called. */
function hold(pids) {
  const held = [...pids];
  for (const pid of held) process.kill(pid, 'SIGSTOP');
  return () => {
    for (const pid of held.splice(0)) {
      try {
        process.kill(pid, 'SIGCONT');
      } catch {
        // Gone already.
      }
    }
  };
}

/** A machine that takes connections and says nothing: what it serves, and its door. */
function holdMachine(name) {
  return hold([readPidFile(NODES[name].pidFile), ...sessionPids(NODES[name])]);
}

/**
 * Uploads `size` bytes to `file` on tower and holds tower still just before the end, so that the
 * phone has sent everything and only the answer is missing. `go` lets tower continue.
 */
async function heldAtTheEnd(page, file, size) {
  const [id] = await uploadMadeUp(page, path.dirname(file), [path.basename(file)], size);
  const part = `${file}.legion-part`;
  const until = Date.now() + 120_000;
  // Without a pause: the last megabyte takes a few milliseconds.
  for (;;) {
    const there = fs.statSync(part, { throwIfNoEntry: false });
    if (there && there.size >= size - MB) break;
    assert.ok(Date.now() < until, `${part} never grew: ${there?.size}`);
  }
  const go = hold(servingPids('tower'));
  try {
    assert.ok(!fs.existsSync(file), 'tower was held too late');
    await waitTransfer(page, path.basename(file), (t) => t.id === id && t.bytes_done >= size, 20000, 'not all was sent');
  } catch (err) {
    go();
    throw err;
  }
  return { id, go };
}

async function stoppedWithoutAnAnswer(page) {
  log('Paused, failed or cancelled when only the answer is missing');
  launchApp();
  const dir = landed('tower', 'answer');
  fs.mkdirSync(dir);
  const size = 40 * MB;
  const control = (id, action) => invoke(page, 'transfer_control', { id, action });
  const state = async (id) => (await invoke(page, 'transfers')).find((t) => t.id === id);
  const ended = async (id, timeoutMs = 20000) => {
    const from = Date.now();
    let t = await state(id);
    while (active(t)) {
      assert.ok(Date.now() - from < timeoutMs, `never ended: ${JSON.stringify(t)}`);
      await sleep(100);
      t = await state(id);
    }
    return { ...t, took: Date.now() - from };
  };
  const honest = async (what, file, t) => {
    await sleep(1000);
    const there = fs.existsSync(file);
    log(`${what}: ${t.state}${t.unsure ? ', unsure' : ''} after ${t.took} ms, file ${there ? 'there' : 'not there'}`);
    assert.equal(t.state, there ? 'done' : 'cancelled', `${what}: ${JSON.stringify(t)}`);
    if (there) assertHelperItem('tower', path.relative(NODES.tower.userHome, file), 0, size);
  };

  // Paused, tower finishes meanwhile, then cancelled.
  let file = path.join(dir, 'paused.bin');
  let { id, go } = await heldAtTheEnd(page, file, size);
  try {
    await control(id, 'pause');
  } finally {
    go();
  }
  await sleep(3000);
  log(`paused: ${(await state(id)).state}, file ${fs.existsSync(file) ? 'there' : 'not there'}`);
  if (active(await state(id))) await control(id, 'cancel');
  await honest('paused, then cancelled', file, await ended(id));

  // The phone loses its network and tower finishes. The upload waits; then it is cancelled, or the network is back.
  for (const then of ['cancelled', 'back']) {
    file = path.join(dir, `cut-off-${then}.bin`);
    ({ id, go } = await heldAtTheEnd(page, file, size));
    shell('cmd connectivity airplane-mode enable');
    try {
      await sleep(1000);
      go();
      for (const until = Date.now() + 15000; !fs.existsSync(file) && Date.now() < until; ) await sleep(200);
      log(`cut off: file ${fs.existsSync(file) ? 'there' : 'not there'}`);
      const waits = await waitTransfer(page, path.basename(file), (t) => t.id === id && t.state === 'queued' && t.waiting, 400000, 'does not wait');
      log(`cut off: waits${waits.unsure ? ', unsure' : ''}`);
      await page.evaluate(() => { window.location.hash = '#/activity'; });
      await sleep(1000);
      await shots(page, `cut-off-${then}`);
      if (then === 'cancelled') {
        await control(id, 'cancel');
        const t = await ended(id, 30000);
        log(`cancelled while it waits: ${t.state}${t.unsure ? ', unsure' : ''} after ${t.took} ms`);
        assert.equal(t.state, 'cancelled');
        assert.equal(Boolean(t.unsure), fs.existsSync(file), 'the file is there, and nothing says that it may be');
      }
    } finally {
      go();
      shell('cmd connectivity airplane-mode disable');
    }
    await page.evaluate(() => { window.location.hash = '#/machines'; });
    const notice = page.getByText('No machine can be reached right now.');
    for (const until = Date.now() + 60000; (await notice.count()) && Date.now() < until; ) await sleep(250);
    if (then === 'back') await honest('the network is back', file, await ended(id, 90000));
  }
  assert.deepEqual(listNames('tower', 'answer').filter((n) => / \(\d+\)/.test(n)), [], 'a file was sent twice');

  // Cancelled while tower says nothing at all.
  file = path.join(dir, 'silent.bin');
  ({ id, go } = await heldAtTheEnd(page, file, size));
  let silent;
  try {
    const pressed = Date.now();
    await control(id, 'cancel');
    silent = { ...(await ended(id)), took: Date.now() - pressed };
  } finally {
    go();
  }
  log(`no answer: ${silent.state}${silent.unsure ? ', unsure' : ''} after ${silent.took} ms`);
  assert.ok(silent.state === 'cancelled' && silent.unsure, JSON.stringify(silent));
  assert.ok(silent.took < 8000, `took ${silent.took} ms`);
  await page.evaluate(() => { window.location.hash = '#/activity'; });
  await page.getByText(/may have arrived/).first().waitFor({ timeout: 10000 });
  await shots(page, 'may-have-arrived');
}

/** Waits for a notification of Legion's that passes `test`. */
async function waitNotification(test, timeoutMs, what) {
  const until = Date.now() + timeoutMs;
  for (;;) {
    const all = notificationsOfApp();
    const hit = all.find(test);
    if (hit) return hit;
    assert.ok(Date.now() < until, `${what}: ${JSON.stringify(all)}`);
    await sleep(500);
  }
}

const runs = () => {
  try {
    return shell(`pidof ${APP_ID}`).trim() !== '';
  } catch {
    return false;
  }
};

/** Ends Legion's process the way Android does for memory: its notifications stay. */
async function endInTheBackground() {
  shell('cmd statusbar collapse');
  shell('input keyevent KEYCODE_HOME');
  for (const until = Date.now() + 90000; runs(); ) {
    assert.ok(Date.now() < until, 'Android never ended Legion');
    await sleep(2000);
    shell(`am kill ${APP_ID}`);
    await sleep(500);
  }
}

/** Presses `label` in the drawer, on the notification called `title`, which may have to be unfolded. */
async function pressInDrawer(label, title) {
  shell('cmd statusbar expand-notifications');
  await sleep(1500);
  await tapOutside(label, 30000, (nodes) => {
    const row = nodes.find((n) => n.text === title);
    const unfold = nodes
      .filter((n) => n.id === 'android:id/expand_button')
      .sort((a, b) => Math.abs(a.y - row?.y) - Math.abs(b.y - row?.y))[0];
    if (row && unfold) shell(`input tap ${unfold.x} ${unfold.y}`);
  });
}

/** After a press that reached nobody: says so without buttons, and a tap opens Legion. */
async function opensToContinue(title, shotName) {
  const asks = await waitNotification((n) => n.text === 'Open Legion to go on.', 15000, 'does not ask to open Legion');
  assert.equal(asks.title, title);
  assert.deepEqual(asks.actions, [], 'buttons that do nothing are still there');
  adbShot(shotName);
  await pressInDrawer('Open Legion to go on.', title);
  const page = await reconnect();
  await sleep(2000);
  assert.ok(!notificationsOfApp().some((n) => n.text === 'Open Legion to go on.'), 'still asks after Legion opened');
  return page;
}

async function buttonsAfterAndroidEndedLegion(page) {
  log('The buttons of a notification after Android ended Legion');
  launchApp();
  // Only the notifications of this step.
  clearNotifications();
  const dir = landed('tower', 'ended');
  fs.mkdirSync(dir);
  for (const button of ['Resume', 'Cancel']) {
    const [id] = await uploadMadeUp(page, dir, [`${button.toLowerCase()}.bin`], 400 * MB);
    await waitTransfer(page, `${button.toLowerCase()}.bin`, (t) => t.id === id && t.phase === 'sending', 120000, 'never sent');
    shell(`run-as ${APP_ID} am broadcast --user 0 -n ${APP_ID}/com.x1f4r.legion.TransferActionReceiver -a com.x1f4r.legion.TRANSFER_PAUSE`);
    const isPaused = (n) => n.actions.includes('Resume') && n.actions.includes('Cancel');
    const paused = await waitNotification(isPaused, 20000, 'no paused notification');
    await endInTheBackground();
    await waitNotification(isPaused, 1000, 'the paused notification went with Legion');
    await pressInDrawer(button, paused.title);
    page = await opensToContinue(paused.title, `asks-to-open-${button.toLowerCase()}`);
    const again = await waitNotification(isPaused, 15000, 'the paused notification did not come back');
    log(`${button}: "${paused.title}" asked to open Legion, then came back as "${again.title}"`);
    const t = (await invoke(page, 'transfers')).find((each) => each.id === id);
    assert.equal(t.state, 'paused');
    await invoke(page, 'transfer_control', { id, action: 'cancel' });
  }

  await stopNode('tower');
  shareFiles({ count: 1, size: 500000, prefix: 'ended' });
  await waitChoose(page);
  await sendTo(page, 'tower');
  await waitCard(page, /^Couldn't reach tower$/, 240000, { failOn: /^Sent to/ });
  const canRetry = (n) => n.actions.includes('Try again');
  shell('input keyevent KEYCODE_HOME');
  const first = await waitNotification(canRetry, 15000, 'no Try again');
  // Legion still runs: it tries again, and the notification goes until that has failed too.
  await pressInDrawer('Try again', first.title);
  for (const until = Date.now() + 10000; notificationsOfApp().some(canRetry); await sleep(200)) {
    assert.ok(Date.now() < until, 'Try again did nothing while Legion ran');
  }
  const second = await waitNotification(canRetry, 240000, 'did not say that it failed again');
  assert.equal(second.title, first.title);
  await endInTheBackground();
  await pressInDrawer('Try again', first.title);
  page = await opensToContinue(first.title, 'asks-to-open-try-again');
  await startNode('tower');
  await shareOpen(page, 30000);
  // The permission to read the file went with the process, so trying again would lead nowhere.
  await waitCard(page, /^This file can no longer be read$/, 15000);
  assert.deepEqual(await barLabels(page), []);
  assert.ok(!/Nothing was lost/.test(await page.locator('.share').innerText()), 'says that nothing was lost');
  await shots(page, 'reopened-after-try-again');
  await close(page);
  await shareClosed(page);
  // Closing a share goes back to where it came from, here the home screen.
  launchApp();
  await sleep(1500);
  return page;
}

async function cancelAllFromTheNotification(page) {
  log('Cancel in the notification ends every upload at once');
  const dir = landed('tower', 'all');
  fs.mkdirSync(dir);
  const names = Array.from({ length: 12 }, (_, i) => `all-${i + 1}.bin`);
  const ids = await uploadMadeUp(page, dir, names, 200 * MB);
  const mine = async () => (await invoke(page, 'transfers')).filter((t) => ids.includes(t.id));
  for (const deadline = Date.now() + 60000; !(await mine()).some((t) => t.phase === 'sending'); await sleep(200)) {
    assert.ok(Date.now() < deadline, 'nothing was being sent');
  }
  shell('cmd statusbar expand-notifications');
  await sleep(1500);
  adbShot('notification-sending');
  const sending = shell('dumpsys notification --noredact').split(/\n\s*NotificationRecord\(/).find((r) => r.includes(`pkg=${APP_ID}`) && r.includes('Sending 12 items to tower'));
  assert.match(sending || '', /"Cancel" -> PendingIntent/, 'the notification offers no Cancel');
  // The moving bar keeps uiautomator from finding the button, so its broadcast is sent as Legion.
  shell(`run-as ${APP_ID} am broadcast --user 0 -n ${APP_ID}/com.x1f4r.legion.TransferActionReceiver -a com.x1f4r.legion.TRANSFER_CANCEL`);
  const pressed = Date.now();
  while ((await mine()).some(active)) {
    assert.ok(Date.now() - pressed < 20000, `still active: ${JSON.stringify((await mine()).filter(active))}`);
    await sleep(100);
  }
  const took = Date.now() - pressed;
  shell('cmd statusbar collapse');
  const all = await mine();
  const done = all.filter((t) => t.state === 'done').map((t) => t.name);
  log(`${all.length - done.length} cancelled, ${done.length} done, nothing left after ${took} ms`);
  assert.ok(all.every((t) => t.state === 'cancelled' || t.state === 'done'), JSON.stringify(all));
  assert.ok(done.length < names.length, 'all were done before the press');
  await sleep(1000);
  const there = listNames('tower', 'all').filter((n) => names.includes(n));
  assert.deepEqual(there.sort(), done.sort(), 'what is listed as done is not what is there');
  launchApp();
  await page.evaluate(() => { window.location.hash = '#/activity'; });
  await sleep(1500);
  await shots(page, 'activity-after-cancel');
}

/** The whole screen, with what is not the page: the keyboard, the notifications. */
function adbShot(name) {
  shotCount += 1;
  const file = `${MODE}-${String(shotCount).padStart(2, '0')}-${name}.png`;
  fs.writeFileSync(path.join(SHOTS_DIR, file), adb(['exec-out', 'screencap', '-p'], { encoding: 'buffer' }));
  log(`shot ${file}`);
}

async function keyboardCoversNoField(page) {
  log('Upright and on its side: the field to type in shows over the keyboard, and no bar lies on it');
  const keyboard = () => /mInputShown=true/.test(shell('dumpsys input_method'));
  // The bar lies at the bottom; a wide window has the same links in a column at the side.
  const bar = () =>
    page.locator('nav.nav[aria-label="Main"]').evaluateAll((all) => all.some((el) => el.offsetWidth > el.offsetHeight));
  const sheet = ':is([role="dialog"], dialog[open])';
  const fromFilesMenu = (item) => async () => {
    await page.getByRole('button', { name: 'More', exact: true }).first().click();
    await page.locator(sheet).getByText(item, { exact: true }).first().click();
    return page.locator(sheet).getByRole('textbox').first();
  };
  const fields = [
    ['#/machines/tower/command', 'command', async () => page.getByRole('textbox', { name: 'Command' }).first()],
    ['#/machines/tower/files', 'search', async () => page.getByRole('searchbox', { name: 'Search in Home' }).or(page.getByRole('textbox', { name: 'Search in Home' })).first()],
    ['#/machines/tower/files', 'new folder', fromFilesMenu('New folder')],
    ['#/machines/tower/files', 'go to folder', fromFilesMenu('Go to folder')],
  ];
  const faults = [];
  shell('settings put secure show_ime_with_hard_keyboard 1');
  launchApp();
  for (const [size, rotation] of [['reset', 0], ['1080x1920', 1], ['reset', 1]]) {
    shell(`wm size ${size}`);
    shell(`settings put system user_rotation ${rotation}`);
    await sleep(3000);
    page = await reconnect();
    const wide = await page.evaluate(() => `${innerWidth}x${innerHeight}`);
    for (const [hash, label, open] of fields) {
      const what = `${label} at ${wide}`;
      await page.evaluate((h) => { window.location.hash = h; }, hash);
      await sleep(1000);
      const field = await open();
      await field.waitFor({ timeout: 20000 });
      await sleep(600);
      if (rotation) assert.equal(await bar(), false, `${what}: the bar at the bottom shows`);
      const at = await field.evaluate((el) => {
        const box = el.getBoundingClientRect();
        return [(box.left + box.width / 2) * devicePixelRatio, (box.top + box.height / 2) * devicePixelRatio];
      });
      // It may be open already, over the field.
      if (!keyboard()) shell(`input tap ${at.map(Math.round).join(' ')}`);
      for (const deadline = Date.now() + 8000; !keyboard(); await sleep(300)) {
        assert.ok(Date.now() < deadline, `${what}: the keyboard did not open`);
      }
      await sleep(1200);
      adbShot(`keyboard-${label.replaceAll(' ', '-')}-${wide}`);
      const room = await field.evaluate((el) => {
        const box = el.getBoundingClientRect();
        // Android lays the keyboard over the page, which stays as high as it was.
        const keys = parseFloat(getComputedStyle(document.documentElement).getPropertyValue('--ime-inset-bottom')) || 0;
        return { top: Math.round(box.top), bottom: Math.round(box.bottom), keyboardFrom: Math.round(innerHeight - keys), keys: Math.round(keys), focus: document.activeElement === el };
      });
      const fine = room.focus && room.keys > 50 && room.top >= 0 && room.bottom <= room.keyboardFrom + 1;
      log(`${fine ? 'seen' : 'COVERED'}: ${what}: ${JSON.stringify(room)}`);
      if (!fine) faults.push(`${what}: ${JSON.stringify(room)}`);
      if (await bar()) faults.push(`${what}: the bar shows with the keyboard`);
      shell('input keyevent KEYCODE_BACK');
      await sleep(800);
      for (let presses = 0; (await page.locator(sheet).count()) && presses < 3; presses += 1) {
        shell('input keyevent KEYCODE_BACK');
        await sleep(800);
      }
    }
  }
  shell('settings put system user_rotation 0');
  shell('settings put secure show_ime_with_hard_keyboard 0');
  await sleep(1500);
  assert.deepEqual(faults, [], 'the keyboard covers the field');
  return reconnect();
}

async function sidewaysMenusAndCutout(page) {
  log('On its side, the cutout left and right: menus, sheets and the column stay clear');
  launchApp();
  const faults = [];
  // What can be read or pressed in `root` and lies under the status bar, the cutout or the gesture bar.
  const under = (root) =>
    page.evaluate((selector) => {
      const css = getComputedStyle(document.documentElement);
      const inset = (side) => parseFloat(css.getPropertyValue(`--safe-area-inset-${side}`)) || 0;
      const safe = { top: inset('top'), left: inset('left'), right: innerWidth - inset('right'), bottom: innerHeight - inset('bottom') };
      const box = document.querySelector(selector);
      if (!box) return { missing: selector };
      const bad = [...box.querySelectorAll('button, a, input, h1, h2, p, label')]
        .filter((el) => el.checkVisibility() && el.getClientRects().length)
        .map((el) => ({ what: (el.ariaLabel || el.textContent || el.placeholder || el.tagName).trim().slice(0, 40), at: el.getBoundingClientRect() }))
        .filter(({ at }) => at.width > 1 && at.bottom > 0 && at.top < innerHeight)
        // The edge of a button's 44 points may reach under the bar; its sign does not.
        .filter(({ at }) => at.top < safe.top - 5 || at.left < safe.left - 1 || at.right > safe.right + 1)
        .map(({ what, at }) => `${what} (${[at.left, at.top, at.right, at.bottom].map(Math.round)})`);
      return { safe, bad };
    }, root);
  const check = async (what, root) => {
    const got = await under(root);
    log(`${what}: ${JSON.stringify(got)}`);
    if (got.missing || got.bad.length) faults.push(`${what}: ${JSON.stringify(got.missing ? got : got.bad)}`);
    adbShot(what.replace(/[ ,]+/g, '-'));
  };
  const open = ':is([role="dialog"], dialog[open])';
  const leave = async () => {
    // The first press may only put the keyboard away.
    for (let presses = 0; (await page.locator(open).count()) && presses < 3; presses += 1) {
      shell('input keyevent KEYCODE_BACK');
      await sleep(1200);
    }
    assert.equal(await page.locator(open).count(), 0, 'Back does not close it');
  };
  for (const [rotation, side] of [[1, 'left'], [3, 'right']]) {
    shell(`settings put system user_rotation ${rotation}`);
    await sleep(2500);
    page = await reconnect();
    await page.evaluate(() => { window.location.hash = '#/machines/tower/files'; });
    const more = page.getByRole('button', { name: 'More', exact: true }).first();
    await more.waitFor({ timeout: 20000 });
    await sleep(800);
    await check(`cutout ${side}, column`, 'nav.nav[aria-label="Main"]');
    await check(`cutout ${side}, page`, '#root');
    await more.click();
    await page.locator(open).first().waitFor({ timeout: 8000 });
    await sleep(500);
    await check(`cutout ${side}, files menu`, open);
    await page.locator(open).getByText('New folder', { exact: true }).first().click();
    await page.locator(open).getByRole('textbox').first().waitFor({ timeout: 8000 });
    await sleep(800);
    await check(`cutout ${side}, new folder sheet`, open);
    await leave();
    await page.evaluate(() => { window.location.hash = '#/machines/tower'; });
    const power = page.getByRole('button', { name: /^Power,/ }).first();
    await power.waitFor({ timeout: 20000 });
    await power.click();
    await page.locator(open).first().waitFor({ timeout: 8000 });
    await sleep(500);
    await check(`cutout ${side}, power menu`, open);
    await leave();
  }
  shell('settings put system user_rotation 0');
  await sleep(1500);
  assert.deepEqual(faults, [], 'something lies under the status bar or the cutout');
  return reconnect();
}

async function airplaneMode(page) {
  log('Airplane mode: one notice, no machine is called off, and all is back after it');
  launchApp();
  await page.evaluate(() => { window.location.hash = '#/machines'; });
  await page.locator('a.machine', { hasText: 'tower' }).first().waitFor();
  const notice = page.getByText('No machine can be reached right now.');
  const offSeen = [];
  const watch = async (until, timeoutMs, what) => {
    const from = Date.now();
    while (!(await until())) {
      const off = await page.locator('.machine.off').allInnerTexts();
      if (off.length) offSeen.push(...off.map((text) => text.replace(/\s+/g, ' ')));
      assert.ok(Date.now() - from < timeoutMs, `${what}: ${(await page.locator('body').innerText()).slice(0, 600)}`);
      await sleep(250);
    }
    return Date.now() - from;
  };
  shell('cmd connectivity airplane-mode enable');
  try {
    const cut = await watch(async () => (await notice.count()) > 0, 90000, 'no notice');
    await watch(((from) => () => Date.now() - from > 20000)(Date.now()), 30000, 'while cut off');
    assert.equal(await notice.count(), 1, 'the notice shows more than once');
    await shots(page, 'airplane-mode');
    log(`notice after ${cut} ms`);
  } finally {
    shell('cmd connectivity airplane-mode disable');
  }
  const back = await watch(async () => (await notice.count()) === 0, 90000, 'the notice stayed');
  log(`back after ${back} ms; called off meanwhile: ${JSON.stringify([...new Set(offSeen)])}`);
  assert.deepEqual(offSeen, [], 'a machine was called off');
  await shot(page, 'airplane-mode-over');
}

async function commandWaitsForAMachine(page) {
  log('A command for a machine that is off (made-up machines): Back keeps it waiting, Cancel and Stop waiting call it off');
  const real = page.url().split('#')[0];
  for (const how of ['Cancel', 'Stop waiting']) {
    await page.goto(`${real}?mock=wake-never&way=${how.length}#/machines/laptop/command`);
    const line = page.getByRole('textbox', { name: 'Command' });
    await line.fill('echo hello');
    await line.press('Enter');
    const sheet = page.getByRole('dialog');
    await sheet.getByRole('button', { name: 'Wake it and continue' }).click();
    await sheet.getByRole('heading', { name: 'Waking laptop…' }).waitFor();
    await shot(page, 'waking');
    if (how === 'Cancel') {
      shell('input keyevent KEYCODE_BACK');
      await sheet.waitFor({ state: 'hidden' });
      await page.getByText('Runs when laptop is on').waitFor();
      assert.equal(await page.getByRole('button', { name: 'Run', exact: true }).count(), 0);
      await shot(page, 'waits');
    }
    await page.getByRole('button', { name: how, exact: true }).click();
    await page.getByRole('button', { name: 'Run', exact: true }).waitFor();
    assert.equal(await sheet.count(), 0);
    assert.equal(await page.getByText('Runs when laptop is on').count(), 0);
  }
  await page.goto(`${real}#/machines`);
  await page.locator('a.machine', { hasText: 'tower' }).first().waitFor({ timeout: 30000 });
}

async function heldDescriptorSurvivesTaskRemoval(page) {
  log('Remove the task mid-transfer: the held file keeps sending');
  const size = 200 * MB;
  shareFiles({ count: 1, size, prefix: 'held' });
  await waitChoose(page);
  await sendTo(page, 'tower');
  await waitTransfer(page, 'held-1.bin', (t) => t.bytes_done > 2 * MB || t.phase === 'sending', 300000, 'never started');
  await page.locator('.share-head').getByRole('button', { name: 'Hide' }).click();
  await shareClosed(page);
  const recents = shell('dumpsys activity recents');
  const task = (recents.split('\n').find((l) => l.includes(APP_ID) && /Task\{[0-9a-f]+ #\d+/.test(l)) || '').match(/Task\{[0-9a-f]+ #(\d+)/);
  assert.ok(task, 'could not find Legion in recents');
  let removed = false;
  for (const cmd of [`am stack remove ${task[1]}`, `cmd activity task remove ${task[1]}`, `am task remove ${task[1]}`]) {
    try {
      const out = shell(cmd);
      if (!/Unknown|Error|usage/i.test(out)) {
        removed = true;
        log(`removed task ${task[1]} with "${cmd}"`);
        break;
      }
    } catch {
      // Try the next form.
    }
  }
  if (!removed) {
    skipped.push('task removal (no am command removed the task on this image)');
    log('no command removed the task; skipping');
  }
  const target = landed('tower', 'Downloads/held-1.bin');
  const deadline = Date.now() + 600000;
  while (Date.now() < deadline && !(fs.existsSync(target) && fs.statSync(target).size === size)) await sleep(1000);
  assertHelperItem('tower', 'Downloads/held-1.bin', 0, size);
  launchApp();
  return reconnect();
}

async function forceStopThenReopen(page) {
  log('Force-stop mid-send, reopen: P5');
  shareFiles({ count: 2, size: 150 * MB, prefix: 'gone' });
  await waitChoose(page);
  await sendTo(page, 'tower');
  await waitCard(page, /^(Preparing|Sending to tower)$/, 60000);
  shell(`am force-stop ${APP_ID}`);
  await sleep(1000);
  launchApp();
  page = await reconnect();
  await shareOpen(page, 30000);
  await waitCard(page, /^These files can no longer be read$/, 120000);
  await shots(page, 'p5-withdrawn');
  const names = listNames('tower', 'Downloads');
  assert.ok(!names.some((n) => /^gone-\d( \(\d+\))?\.bin$/.test(n)), `a withdrawn file landed: ${names}`);
  await close(page);
  await shareClosed(page);
  launchApp();
  await sleep(1500);
  assert.equal(await invoke(page, 'share_pending'), null, 'a closed P5 comes back');
  return page;
}

/** Whether Legion's task is in picture-in-picture: the task says so, or the page shrank to it. */
async function inPictureInPicture(page) {
  const task = shell('dumpsys activity activities')
    .split('\n')
    .find((l) => l.includes(APP_ID) && /Task\{/.test(l));
  if (task && /mode=pinned/.test(task)) return true;
  return page.evaluate(() => window.innerWidth < 320).catch(() => false);
}

async function videoAndPip(page) {
  const video = landed('tower', 'Videos/clip.mp4');
  if (!fs.existsSync(video)) {
    skipped.push('video and picture-in-picture (no test video)');
    return page;
  }
  log('Share while a video plays, then from picture-in-picture');
  await page.evaluate((dir) => {
    window.location.hash = `#/files/tower/${dir}`;
  }, path.dirname(video));
  await page.locator('a.file-row[data-entry-path$="/clip.mp4"]').click();
  const player = page.locator('video').first();
  await player.waitFor({ state: 'attached', timeout: 20000 });
  await page.evaluate(() => {
    const v = document.querySelector('video');
    v.muted = true;
    return v.play();
  });
  await page.waitForFunction(() => !document.querySelector('video')?.paused, null, { timeout: 15000 });
  shareFiles({ count: 1, size: 100000, prefix: 'video' });
  await waitChoose(page);
  assert.equal(await page.evaluate(() => document.querySelector('video')?.paused ?? true), true, 'the video kept playing under the share screen');
  await shot(page, 'over-video');
  await press(page, 'Send to tower').catch(async () => sendTo(page, 'tower'));
  await waitCard(page, /^Sent to tower$/, 60000);
  await press(page, 'Done');
  await shareClosed(page);

  // Picture-in-picture starts on its own when Legion is left with a video playing.
  launchApp();
  await sleep(1000);
  await page.evaluate(() => {
    const v = document.querySelector('video');
    v.muted = true;
    return v.play();
  });
  await page.waitForFunction(() => !document.querySelector('video')?.paused, null, { timeout: 15000 });
  await sleep(1000);
  shell('input keyevent KEYCODE_HOME');
  let pip = false;
  for (let i = 0; i < 20 && !pip; i += 1) {
    await sleep(500);
    pip = await inPictureInPicture(page);
  }
  if (!pip) {
    skipped.push('sharing from picture-in-picture (the video did not go into picture-in-picture when Legion was left)');
    log('the video did not go into picture-in-picture; sharing from the background instead');
  } else {
    const small = await page.evaluate(() => ({ w: window.innerWidth, h: window.innerHeight }));
    log(`in picture-in-picture at ${small.w}x${small.h}`);
  }
  shareFiles({ count: 1, size: 100000, prefix: 'pip' });
  await waitChoose(page);
  await sleep(1500);
  const box = await page.evaluate(() => ({ w: window.innerWidth, h: window.innerHeight }));
  log(`share screen ${pip ? 'from picture-in-picture' : 'from the background'} is ${box.w}x${box.h}`);
  await shot(page, 'from-pip');
  assert.ok(box.w >= 320 && !(await inPictureInPicture(page)), `the share screen stayed in the small window (${box.w}x${box.h})`);
  await sendTo(page, 'tower');
  await waitCard(page, /^Sent to tower$/, 60000);
  await press(page, 'Done');
  await shareClosed(page);
  return page;
}

async function rolesConfinedAndViewOnly(page) {
  log('An editor confined to ~/projects defaults inside it; a forced send to ~/Downloads is P2');
  setDeviceRole('tower', 'editor');
  launchApp();
  await page.reload();
  await page.locator('#root > *').waitFor({ timeout: 20000 });
  shareFiles({ count: 1, size: 50000, prefix: 'confined' });
  await waitChoose(page);
  await pick(page, 'tower');
  await page.waitForFunction(() => document.querySelector('.share-folder .share-machine-name')?.textContent.trim().endsWith('projects'), null, { timeout: 20000 });
  await shots(page, 'choose-confined');
  await press(page, 'Send to tower');
  await waitCard(page, /^Sent to tower$/, 60000);
  assertHelperItem('tower', 'projects/confined-1.bin', 0, 50000);
  await press(page, 'Done');
  await shareClosed(page);

  shareFiles({ count: 1, size: 50000, prefix: 'forced' });
  await waitChoose(page);
  const pending = await invoke(page, 'share_pending');
  await invoke(page, 'share_send', { id: pending.id, machine: 'tower', dir: '~/Downloads' });
  await page.reload();
  await shareOpen(page, 30000);
  await waitCard(page, /^This phone can't add files to Downloads on tower$/, 60000);
  assert.equal((await page.locator('.share-card-line').textContent()).trim(), 'Its access there: Change files.');
  await shots(page, 'p2-denied');
  assert.ok(!listNames('tower', 'Downloads').some((n) => n.startsWith('forced-')), 'a refused file landed');
  await press(page, 'Cancel');
  await shareClosed(page);

  log('View only: M4, and nothing can be sent there');
  setDeviceRole('tower', 'observer');
  await page.reload();
  await page.locator('#root > *').waitFor({ timeout: 20000 });
  shareFiles({ count: 1, size: 50000, prefix: 'observer' });
  await shareOpen(page);
  // pi is reached through tower, so tower's role can make pi view only too: then the screen is E3
  // with no rows rather than an M4 row beside a writable one.
  const towerRow = page.getByRole('radio', { name: /^tower, look only from this phone$/ });
  const everywhere = page.locator('.share-card-title', { hasText: /^No machine can take files from this phone$/ });
  await towerRow.or(everywhere).first().waitFor({ timeout: 30000 });
  // tower answers first; pi's answer can still turn the list into the final screen.
  await sleep(3000);
  if (await towerRow.count()) {
    assert.equal(await towerRow.getAttribute('aria-disabled'), 'true');
    await towerRow.click({ force: true });
    assert.notEqual(await towerRow.getAttribute('aria-checked'), 'true', 'a view-only machine was selected');
    await shots(page, 'm4-view-only');
  } else {
    assert.equal((await page.locator('.share-card-line').textContent()).trim(), 'It may only look at your machines.');
    assert.deepEqual(await barLabels(page), []);
    await shots(page, 'e3-view-only-everywhere');
    log('tower\'s observer role holds for pi behind it as well: E3, and the M4 row is left to the browser tests');
  }
  assert.ok(!(await barLabels(page)).includes('Send to tower'), 'Send to a view-only machine is offered');
  await page.locator('.share-head button').click();
  await shareClosed(page);

  log('The open app follows a role that changes, without a restart');
  launchApp();
  await page.evaluate(() => { window.location.hash = '#/machines/tower/files'; });
  const sheet = page.locator(':is([role="dialog"], dialog[open])');
  const offersNewFolder = async () => {
    await page.getByRole('button', { name: 'More', exact: true }).first().click();
    await sheet.first().waitFor({ timeout: 8000 });
    await sleep(500);
    const there = (await sheet.getByText('New folder', { exact: true }).count()) > 0;
    shell('input keyevent KEYCODE_BACK');
    await sheet.first().waitFor({ state: 'hidden', timeout: 8000 });
    return there;
  };
  for (const [role, may] of [['observer', false], ['owner', true], ['observer', false], ['owner', true]]) {
    setDeviceRole('tower', role);
    const from = Date.now();
    while ((await offersNewFolder()) !== may) {
      assert.ok(Date.now() - from < 45000, `${role}: New folder is ${may ? 'missing' : 'still offered'}`);
      await sleep(1000);
    }
    log(`${role}: New folder ${may ? 'offered' : 'gone'} after ${Date.now() - from} ms`);
  }
}

async function silentMachineHoldsNobodyUp(page) {
  log('pi goes silent in the middle of its uploads: tower still gets its file, and pi goes on later');
  launchApp();
  for (const name of ['pi', 'tower']) fs.mkdirSync(landed(name, 'both'), { recursive: true });
  const list = async (ids) => (await invoke(page, 'transfers')).filter((t) => ids.includes(t.id));
  const until = async (ids, test, timeoutMs, what) => {
    const from = Date.now();
    for (;;) {
      const mine = await list(ids);
      if (test(mine)) return Date.now() - from;
      assert.ok(Date.now() - from < timeoutMs, `${what}: ${JSON.stringify(mine)}`);
      await sleep(200);
    }
  };
  const size = 80 * MB;
  const names = ['a.bin', 'b.bin', 'c.bin', 'd.bin'];
  const toPi = await uploadMadeUp(page, landed('pi', 'both'), names, size, { machine: 'pi' });
  await until(toPi, (all) => all.some((t) => t.phase === 'sending' && t.bytes_done > MB), 120000, 'pi got nothing');
  const go = holdMachine('pi');
  let toTower;
  try {
    toTower = await uploadMadeUp(page, landed('tower', 'both'), ['t.bin'], 20 * MB);
    const took = await until(toTower, ([t]) => t.state === 'done', 180000, 'tower waited for pi');
    log(`tower had its file after ${took} ms`);
    await until(toPi, (all) => all.every((t) => t.waiting), 60000, 'not all for pi say that they wait');
    await page.evaluate(() => { window.location.hash = '#/activity'; });
    await page.getByText('Waiting for pi').first().waitFor({ timeout: 10000 });
    await sleep(500);
    await shots(page, 'waiting-for-pi');
    // One of them is given up while nobody answers.
    await invoke(page, 'transfer_control', { id: toPi[3], action: 'cancel' });
    const gone = await until([toPi[3]], ([t]) => t.state === 'cancelled', 15000, 'could not be cancelled');
    log(`cancelled one for pi after ${gone} ms`);
  } finally {
    go();
  }
  const rest = toPi.slice(0, 3);
  const took = await until(rest, (all) => all.every((t) => !active(t)), 300000, 'pi was not gone on with');
  log(`pi had the others ${took} ms after it was back`);
  const ends = await list(rest);
  assert.ok(ends.every((t) => t.state === 'done'), JSON.stringify(ends));
  assertHelperItem('tower', 'both/t.bin', 0, 20 * MB);
  for (const name of names.slice(0, 3)) assertHelperItem('pi', `both/${name}`, 0, size);
  assert.ok(!listNames('pi', 'both').includes('d.bin'), 'the cancelled file arrived');
}

async function silentForLong(page) {
  log('pi says nothing for minutes: Legion waits without its service, and goes on at once when it is opened or the network changes');
  launchApp();
  clearNotifications();
  const dir = landed('pi', 'long');
  fs.mkdirSync(dir, { recursive: true });
  const size = 80 * MB;
  const list = async (ids) => (await invoke(page, 'transfers')).filter((t) => ids.includes(t.id));
  const service = () => /TransferForegroundService[\s\S]{0,1500}isForeground=true/.test(shell(`dumpsys activity services ${APP_ID}`));
  const sizeOf = (file) => fs.statSync(file, { throwIfNoEntry: false })?.size ?? 0;
  const asks = (n) => n.text === 'Open Legion to go on.';
  const frozen = () => {
    const lines = shell('logcat -d -b events').split('\n').filter((l) => /am_(un)?freeze/.test(l) && l.includes(APP_ID));
    return /am_freeze/.test(lines.at(-1) || '');
  };
  for (const how of ['tapped', 'ended', 'network']) {
    shell('logcat -c');
    const names = [1, 2, 3].map((n) => `${how}-${n}.bin`);
    const arrived = () => names.slice(0, 2).map((name) => path.join(dir, name)).reduce((sum, file) => sum + Math.max(sizeOf(file), sizeOf(`${file}.legion-part`)), 0);
    const all = () => names.slice(0, 2).every((name) => fs.existsSync(path.join(dir, name)));
    const ids = await uploadMadeUp(page, dir, names, size, { machine: 'pi' });
    for (const from = Date.now(); arrived() < 2 * MB; await sleep(100)) assert.ok(Date.now() - from < 120000, 'pi got nothing');
    // The last one is paused by the person, and stays so.
    await invoke(page, 'transfer_control', { id: ids[2], action: 'pause' });
    const go = holdMachine('pi');
    try {
      if (how !== 'network') shell('input keyevent KEYCODE_HOME');
      const from = Date.now();
      await sleep(4000);
      const sending = notificationsOfApp().find((n) => n.ongoing);
      log(`${how}: service ${service()}, ${JSON.stringify(sending)}`);
      assert.match(sending?.title || '', /^Sending 2 items to pi$/, 'the one that is paused is counted');
      while (service()) {
        assert.ok(Date.now() - from < 240000, 'the service never ended');
        await sleep(2000);
      }
      const waits = await waitNotification(asks, 10000, 'does not ask to open Legion');
      log(`the service ended after ${Date.now() - from} ms: ${JSON.stringify(waits)}`);
      shell('cmd statusbar expand-notifications');
      await sleep(1500);
      adbShot(`silent-${how}`);
      shell('cmd statusbar collapse');
      if (how === 'ended') await endInTheBackground();
      if (how === 'tapped') {
        // Android freezes it a while after the service ended; until then Legion goes on by itself.
        for (const until = Date.now() + 90000; !frozen() && Date.now() < until;) await sleep(1000);
        log(`${frozen() ? 'frozen' : 'still not frozen'} ${Date.now() - from} ms after Legion was left`);
      }
    } finally {
      go();
    }
    const had = arrived();
    if (how === 'tapped') {
      await sleep(5000);
      const more = arrived() - had;
      const asking = notificationsOfApp().find(asks);
      log(`5 s after pi was back: ${more} bytes more, frozen ${frozen()}, ${JSON.stringify(asking)}`);
      // It may have gone on by itself. Then there is nothing to ask for.
      assert.ok(asking || more > 0, 'nothing goes on and nothing asks to open Legion');
      if (asking) await pressInDrawer('Open Legion to go on.', asking.title);
      else launchApp();
    } else if (how === 'ended') {
      launchApp();
    } else {
      shell('svc wifi disable');
    }
    const from = Date.now();
    while (arrived() <= had && !all()) {
      assert.ok(Date.now() - from < 45000, `${how}: nothing goes on`);
      await sleep(50);
    }
    const first = Date.now() - from;
    while (!all()) {
      assert.ok(Date.now() - from < 180000, `${how}: never done`);
      await sleep(200);
    }
    log(`${how}: went on after ${first} ms, was done after ${Date.now() - from} ms`);
    if (how === 'network') shell('svc wifi enable');
    assert.ok(first < 12000, `${how}: went on only after ${first} ms`);
    if (how !== 'network') page = await reconnect();
    await sleep(1500);
    assert.ok(!notificationsOfApp().some(asks), 'still asks to open Legion');
    const refused = shell('logcat -d').split('\n').filter((l) => /ForegroundServiceStartNotAllowed|startForegroundService\(\) not allowed/.test(l));
    assert.deepEqual(refused, [], 'Android refused the service');
    for (const name of names.slice(0, 2)) assertHelperItem('pi', `long/${name}`, 0, size);
    const [third] = await list([ids[2]]);
    assert.equal(third.state, 'paused', 'what the person paused did not stay paused');
    await invoke(page, 'transfer_control', { id: ids[2], action: 'cancel' });
    launchApp();
    await sleep(3000);
  }
  return page;
}

async function cancelWhileAStreamIsSkipped(page) {
  log('Cancel while a resumed upload reads past what the machine has already');
  launchApp();
  const dir = landed('tower', 'stream');
  fs.mkdirSync(dir);
  const size = 900 * MB;
  const [id] = await uploadMadeUp(page, dir, ['stream.bin'], size, { kind: 'pipe' });
  const state = async () => (await invoke(page, 'transfers')).find((t) => t.id === id);
  const until = async (test, timeoutMs, what) => {
    const from = Date.now();
    for (;;) {
      const t = await state();
      if (test(t)) return Date.now() - from;
      assert.ok(Date.now() - from < timeoutMs, `${what}: ${JSON.stringify(t)}`);
      await sleep(50);
    }
  };
  await until((t) => t.phase === 'sending' && t.bytes_done > size * 0.6, 400000, 'never sent that much');
  await invoke(page, 'transfer_control', { id, action: 'pause' });
  await until((t) => t.state === 'paused', 15000, 'never paused');
  const part = path.join(dir, 'stream.bin.legion-part');
  const there = () => fs.statSync(part, { throwIfNoEntry: false })?.size;
  // What was on its way still arrives.
  await sleep(1500);
  const had = there();
  await invoke(page, 'transfer_control', { id, action: 'resume' });
  await until((t) => t.state === 'running', 15000, 'never went on');
  await sleep(700);
  log(`skipping: ${JSON.stringify(await state())}; the machine has ${had}, then ${there()}`);
  assert.equal(there(), had, 'it had read past that part already, so this did not test it');
  await invoke(page, 'transfer_control', { id, action: 'cancel' });
  const took = await until((t) => t.state === 'cancelled', 20000, 'never cancelled');
  log(`cancelled after ${took} ms`);
  assert.ok(took < 6000, `took ${took} ms`);
  assert.ok(!fs.existsSync(path.join(dir, 'stream.bin')), 'a cancelled file is there');
}

/** What Android's own controls know of Legion's music. */
function music() {
  const out = shell('dumpsys media_session');
  const mine = out.split(/\n(?= {4}\S)/).find((part) => part.includes(`package=${APP_ID}`)) || '';
  const st = mine.match(/state=PlaybackState \{state=(?:[A-Z_]+\()?(\d+)\)?, position=(-?\d+)/) || [];
  return {
    state: { 1: 'stopped', 2: 'paused', 3: 'playing', 6: 'loading', 7: 'error' }[st[1]] || st[1] || 'none',
    position: Number(st[2] ?? -1),
    title: (mine.match(/description=([^,\n]*)/) || [])[1] || '',
  };
}

async function musicFromOutside(page) {
  log('Music from the lock screen and the notification: Next, Pause and a place in the song, also while it loads');
  const dir = landed('tower', 'Songs');
  fs.mkdirSync(dir);
  try {
    for (const n of [1, 2, 4, 5]) {
      execFileSync('ffmpeg', ['-loglevel', 'error', '-f', 'lavfi', '-i', `sine=frequency=${200 * n}`, '-t', '180', '-b:a', '128k', path.join(dir, `song-${n}.mp3`)]);
    }
  } catch (err) {
    skipped.push(`music from outside (no songs: ${err.message})`);
    return;
  }
  // Nothing in it is sound.
  fs.writeFileSync(path.join(dir, 'song-3.mp3'), Buffer.alloc(300_000, 'no song '));
  const until = async (test, timeoutMs, what) => {
    const from = Date.now();
    for (;;) {
      const now = music();
      if (test(now)) {
        log(`${what}: ${JSON.stringify(now)} after ${Date.now() - from} ms`);
        return now;
      }
      assert.ok(Date.now() - from < timeoutMs, `${what}: ${JSON.stringify(now)}`);
      await sleep(250);
    }
  };
  const key = (name) => shell(`cmd media_session dispatch ${name}`);
  launchApp();
  await page.evaluate((d) => { window.location.hash = `#/files/tower/${d}`; }, dir);
  await page.locator('a.file-row[data-entry-path$="/song-1.mp3"]').click();
  await until((m) => m.state === 'paused' && /song-1/.test(m.title), 30000, 'opened');
  await page.getByRole('button', { name: 'Play', exact: true }).first().click();
  await until((m) => m.state === 'playing' && /song-1/.test(m.title), 30000, 'plays');
  await sleep(1500);
  await shots(page, 'music');

  // Locked, as in a pocket.
  shell('input keyevent KEYCODE_SLEEP');
  await sleep(1500);
  key('next');
  await until((m) => m.state === 'playing' && /song-2/.test(m.title), 20000, 'next while locked');
  key('pause');
  await until((m) => m.state === 'paused', 5000, 'pause while locked');
  wake();
  shell('wm dismiss-keyguard');
  await sleep(1000);

  // The bar in the notification; it stands still only while the song is paused.
  shell('cmd statusbar expand-notifications');
  await sleep(2000);
  adbShot('music-notification');
  const xml = (() => {
    shell('uiautomator dump /sdcard/legion-ui.xml');
    return shell('cat /sdcard/legion-ui.xml');
  })();
  const barTag = (xml.match(/<node [^>]*media_progress_bar[^>]*>/) || [])[0] || '';
  const [x1, y1, x2, y2] = (barTag.match(/bounds="\[(\d+),(\d+)\]\[(\d+),(\d+)\]"/) || []).slice(1).map(Number);
  const seekTo = (share) => shell(`input tap ${Math.round(x1 + (x2 - x1) * share)} ${Math.round((y1 + y2) / 2)}`);
  if (x1 === undefined) {
    skipped.push('a place in the song from the notification (no bar found)');
  } else {
    seekTo(0.5);
    await until((m) => m.position > 70000 && m.position < 110000, 8000, 'half way, from the notification');
  }
  key('play');
  await until((m) => m.state === 'playing', 8000, 'plays on');

  // The next song is asked for, and its machine says nothing for a while.
  let go = holdMachine('tower');
  try {
    key('next');
    await sleep(300);
    key('pause');
    await until((m) => m.state === 'paused' && /song-3/.test(m.title) && m.position < 1000, 1500, 'paused while song 3 loads');
    await sleep(2500);
    log(`later: ${JSON.stringify(music())}`);
  } finally {
    go();
  }
  await sleep(4000);
  log(`song 3 is broken: ${JSON.stringify(music())}`);
  assert.notEqual(music().state, 'playing', 'plays although it was paused while it loaded');
  shell('cmd statusbar collapse');
  await sleep(700);
  await shots(page, 'music-broken-song');
  key('next');
  await until((m) => /song-4/.test(m.title) && ['playing', 'paused'].includes(m.state), 20000, 'next after the broken one');
  key('play');
  await until((m) => m.state === 'playing' && /song-4/.test(m.title), 10000, 'song 4 plays');

  if (x1 !== undefined) {
    shell('cmd statusbar expand-notifications');
    await sleep(1500);
  }
  go = holdMachine('tower');
  try {
    key('next');
    await until((m) => ['playing', 'loading'].includes(m.state) && /song-5/.test(m.title) && m.position < 1000, 1500, 'song 5 loads');
    adbShot('music-loads');
    if (x1 !== undefined) {
      seekTo(0.5);
      await until((m) => /song-5/.test(m.title) && m.position > 60000 && m.position < 110000, 1500, 'half way while song 5 loads');
    }
    await sleep(2000);
    log(`later: ${JSON.stringify(music())}`);
    adbShot('music-waits');
  } finally {
    go();
  }
  const five = await until((m) => m.state === 'playing' && /song-5/.test(m.title), 30000, 'song 5 plays');
  log(`song 5 starts at ${five.position} ms`);
  key('pause');
  await until((m) => m.state === 'paused', 5000, 'paused again');

  log('Legion was swiped away: a tap on its music opens the song');
  await page.evaluate(() => { window.location.hash = '#/machines'; });
  shell('cmd statusbar collapse');
  shell('input keyevent KEYCODE_HOME');
  await sleep(1000);
  shell('cmd statusbar expand-notifications');
  await sleep(1500);
  await tapOutside(music().title, 20000);
  page = await reconnect();
  await sleep(2500);
  adbShot('music-opened-from-notification');
  const shown = await page.evaluate(() => `${location.hash} ${document.body.innerText.slice(0, 300)}`);
  log(`opened: ${shown.replaceAll('\n', ' | ')}`);
  assert.match(shown, /song-5/, 'the song is not what opened');
  // Paused music keeps Legion running for ten minutes; the next steps want it gone.
  key('stop');
  await until((m) => !/song/.test(m.title), 8000, 'stopped');
  return page;
}

async function notificationOpensItsPlace(page) {
  log('Legion is not running: a tap on "Sent to tower" opens the folder it was sent to');
  launchApp();
  clearNotifications();
  await page.evaluate(() => { window.location.hash = '#/settings'; });
  shareFiles({ count: 2, size: 60000, prefix: 'place' });
  await waitChoose(page);
  await sendTo(page, 'tower');
  await waitCard(page, /^Sent to tower$/, 60000);
  await press(page, 'Done');
  await shareClosed(page);
  await waitNotification((n) => n.title === 'Sent to tower', 15000, 'no notification');
  await endInTheBackground();
  await pressInDrawer('Sent to tower', 'Sent to tower');
  page = await reconnect();
  await page.locator('a.file-row[data-entry-path$="/place-1.bin"]').waitFor({ timeout: 30000 });
  log(`opened ${await page.evaluate(() => location.hash)}`);
  await shots(page, 'opened-from-notification');
  // Back leads to Legion's own pages and not straight out of a page with nothing behind it.
  shell('input keyevent KEYCODE_BACK');
  await sleep(1500);
  log(`Back: in front ${appInFront()}, ${await page.evaluate(() => location.hash)}`);
  launchApp();
  await sleep(1000);
  return page;
}

async function runPhoneSuite() {
  wake();
  conn = await connectWebView();
  let page = conn.page;
  shell('settings put system accelerometer_rotation 0');
  shell('settings put system user_rotation 0');
  // A slow emulator's own "isn't responding" would lie over the page.
  shell('settings put global hide_error_dialogs 1');

  const scenarios = [
    textAndLinks,
    oneFile,
    namesStayAsTheyAre,
    severalFilesWithAStream,
    oneNotificationForTwenty,
    unreachableThenRetry,
    cancelMidway,
    cancelAllFromTheNotification,
    airplaneMode,
    commandWaitsForAMachine,
    bigFileMemoryAndRotation,
    heldDescriptorSurvivesTaskRemoval,
    forceStopThenReopen,
    buttonsAfterAndroidEndedLegion,
    videoAndPip,
    rolesConfinedAndViewOnly,
    cancelNearTheEnd,
    stoppedWithoutAnAnswer,
    sidewaysMenusAndCutout,
    keyboardCoversNoField,
    cancelWhileAStreamIsSkipped,
    musicFromOutside,
    notificationOpensItsPlace,
    silentMachineHoldsNobodyUp,
    silentForLong,
  ];
  // E2E_ONLY="airplaneMode,cancelNearTheEnd" runs only these, after pairing.
  const only = (process.env.E2E_ONLY || '').split(',').filter(Boolean);
  assert.deepEqual(only.filter((name) => !scenarios.some((run) => run.name === name)), [], 'unknown E2E_ONLY');
  await nothingYet(page);
  await pairOwner(page);
  for (const run of scenarios) {
    if (only.length && !only.includes(run.name)) continue;
    page = (await run(page)) || page;
  }
}

async function runTabletSuite() {
  wake();
  conn = await connectWebView();
  const page = conn.page;
  await pairOwner(page);
  log('Tablet: the share screen is a centred 480 column');
  shareFiles({ count: 3, size: 200000, prefix: 'tablet' });
  await waitChoose(page);
  const box = await page.locator('.share').boundingBox();
  const width = await page.evaluate(() => window.innerWidth);
  assert.ok(Math.abs(box.width - 480) <= 1, `column is ${box.width} wide`);
  assert.ok(Math.abs(box.x + box.width / 2 - width / 2) <= 1, 'column is not centred');
  await shots(page, 'tablet-choose');
  await sendTo(page, 'tower');
  await waitCard(page, /^Sent to tower$/, 60000);
  await shots(page, 'tablet-done');
  for (let i = 1; i <= 3; i += 1) assertHelperItem('tower', `Downloads/tablet-${i}.bin`, i - 1, 200000);
  await press(page, 'Done');
}

async function main() {
  if (MODE === 'phone') await runPhoneSuite();
  else if (MODE === 'tablet') await runTabletSuite();
  else throw new Error(`Unknown E2E_MODE: ${MODE}`);
  if (skipped.length) log(`not run here: ${skipped.join('; ')}`);
  if (gaps.length) log(`known gaps: ${gaps.join('; ')}`);
  log('passed');
  if (conn) await conn.close();
}

main().catch(async (err) => {
  console.error(`[share:${MODE}] FAILED:`, err);
  try {
    fs.writeFileSync(path.join(SHOTS_DIR, `${MODE}-logcat.txt`), adb(['logcat', '-d']));
    console.error(`[share:${MODE}] crashes:\n${adb(['logcat', '-d', '-b', 'crash', '-t', '80']).trim()}`);
  } catch (diagErr) {
    console.error(`[share:${MODE}] no log: ${diagErr.message}`);
  }
  if (activePage) {
    try {
      console.error(`[share:${MODE}] page text:\n${await activePage.locator('body').innerText()}`);
      await shot(activePage, 'failure');
    } catch (diagErr) {
      console.error(`[share:${MODE}] no diagnostics: ${diagErr.message}`);
    }
  }
  process.exit(1);
});
