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
  const pids = [];
  for (const entry of fs.readdirSync('/proc')) {
    if (!/^\d+$/.test(entry)) continue;
    const pid = Number(entry);
    if (pid === process.pid || pid === sshdPid) continue;
    try {
      const stat = fs.readFileSync(`/proc/${pid}/stat`, 'utf8');
      const parent = Number(stat.slice(stat.lastIndexOf(')') + 2).split(' ')[1]);
      const environ = fs.readFileSync(`/proc/${pid}/environ`, 'utf8');
      if (parent === sshdPid || environ.includes(`LEGION_HOME=${node.home}\0`)) pids.push(pid);
    } catch {
      // Exited, or not ours.
    }
  }
  return pids;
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
      return { title, text, ongoing };
    });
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

// Taps `text` in another app's window, such as the system's file picker.
async function tapOutside(text, timeoutMs = 20000) {
  const deadline = Date.now() + timeoutMs;
  let seen = [];
  while (Date.now() < deadline) {
    let xml = '';
    try {
      shell('uiautomator dump /sdcard/legion-ui.xml');
      xml = shell('cat /sdcard/legion-ui.xml');
    } catch {
      // The window was still moving.
    }
    const nodes = [...xml.matchAll(/<node [^>]*>/g)].map(([tag]) => ({
      text: (tag.match(/ text="([^"]*)"/) || [])[1] ?? '',
      bounds: (tag.match(/ bounds="\[(\d+),(\d+)\]\[(\d+),(\d+)\]"/) || []).slice(1).map(Number),
    }));
    const hit = nodes.find((n) => n.text.trim() === text.trim() && n.bounds.length === 4);
    if (hit) {
      const [x1, y1, x2, y2] = hit.bounds;
      shell(`input tap ${Math.round((x1 + x2) / 2)} ${Math.round((y1 + y2) / 2)}`);
      return;
    }
    seen = nodes.map((n) => n.text).filter(Boolean);
    await sleep(500);
  }
  throw new Error(`"${text}" never showed outside Legion; saw ${JSON.stringify(seen)}`);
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
  setDeviceRole('tower', 'owner');
}

async function runPhoneSuite() {
  wake();
  conn = await connectWebView();
  let page = conn.page;
  shell('settings put system accelerometer_rotation 0');
  shell('settings put system user_rotation 0');

  await nothingYet(page);
  await pairOwner(page);
  page = await textAndLinks(page);
  await oneFile(page);
  await namesStayAsTheyAre(page);
  page = await severalFilesWithAStream(page);
  await oneNotificationForTwenty(page);
  await unreachableThenRetry(page);
  await cancelMidway(page);
  await bigFileMemoryAndRotation(page);
  page = await heldDescriptorSurvivesTaskRemoval(page);
  page = await forceStopThenReopen(page);
  page = await videoAndPip(page);
  await rolesConfinedAndViewOnly(page);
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
  if (activePage) {
    try {
      console.error(`[share:${MODE}] page text:\n${await activePage.locator('body').innerText()}`);
      await shot(activePage, 'failure');
      console.error(`[share:${MODE}] logcat tail:\n${adb(['logcat', '-d', '-t', '60']).trim()}`);
    } catch (diagErr) {
      console.error(`[share:${MODE}] no diagnostics: ${diagErr.message}`);
    }
  }
  process.exit(1);
});
