// End-to-end browser test for the Legion v2 web interface served by a real `legion serve`.
// Drives headless Chromium/Chrome at 390x844 (phone) and 1100x720 (wide) against a real two-node
// fleet reached through a local `command = [...]` pipe, verifying zero console/CSP errors.

import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import zlib from 'node:zlib';
import {
  browserTest,
  launchBrowser,
  LEGION_BIN,
  playAndWaitForTime,
  REPO_ROOT,
  seekAndWait,
  setTheme,
  startLegionServer,
  startStaticUiServer,
  TEST_DIR,
  waitForImageLoaded,
  waitForLayoutSettled,
  waitForMediaReady,
} from './browser-helpers.mjs';
import { pictureContainerSet } from './picture-containers.mjs';
import './activity-browser.mjs';
import './door-browser.mjs';
import './contrast-browser.mjs';
import './files-browser.mjs';
import './folder-navigation-browser.mjs';
import './text-reader-browser.mjs';
import './links-after-rename-browser.mjs';
import './live-refresh-browser.mjs';
import './long-names-browser.mjs';
import './machine-browser.mjs';
import './manage-browser.mjs';
import './machine-overview-browser.mjs';
import './player-background-browser.mjs';
import './player-browser.mjs';
import './player-pip-browser.mjs';
import './share-browser.mjs';
import './split-view-browser.mjs';
import './start-browser.mjs';
import './shell-browser.mjs';
import './ui-craft-browser.mjs';

const SHOTS_DIR = process.env.LEGION_UI_SHOTS_DIR || '';

function makeWorkRoot() {
  const base =
    process.env.LEGION_TEST_CACHE ||
    (process.env.RUNNER_TEMP
      ? path.join(process.env.RUNNER_TEMP, 'legion-ui-test')
      : path.join(os.homedir(), '.cache', 'legion-ui-test'));
  fs.mkdirSync(base, { recursive: true });
  return fs.mkdtempSync(path.join(base, 'run-'));
}

function runLegion(args, legionHome, userHome) {
  const env = { ...process.env, LEGION_HOME: legionHome, HOME: userHome, USERPROFILE: userHome };
  delete env.XDG_CONFIG_HOME;
  delete env.XDG_STATE_HOME;
  return execFileSync(LEGION_BIN, args, { env, encoding: 'utf8' });
}

function startServer(legionHome, userHome, options = {}) {
  return startLegionServer(legionHome, userHome, options);
}

function setupFleet(root) {
  const towerHome = path.join(root, 'tower-legion');
  const towerUser = path.join(root, 'tower-user');
  const piHome = path.join(root, 'pi-legion');
  const piUser = path.join(root, 'pi-user');
  const sampleDir = path.join(towerUser, 'docs');

  for (const dir of [
    path.join(towerHome, 'config'),
    path.join(towerHome, 'state'),
    sampleDir,
    path.join(piHome, 'config'),
    path.join(piHome, 'state'),
    piUser,
  ]) {
    fs.mkdirSync(dir, { recursive: true });
  }

  fs.writeFileSync(
    path.join(sampleDir, 'hello.txt'),
    'Hello from Legion real server preview.\nSecond line of text.\n',
  );

  const policy = [
    'default = "owner"',
    '',
    '[principals.ui]',
    'role = "operator"',
    '',
    '[roles.operator]',
    'allow = ["effect:read", "effect:write", "effect:exec", "effect:destroy", "effect:power"]',
    'deny = ["effect:admin"]',
    '',
  ].join('\n');

  fs.writeFileSync(
    path.join(towerHome, 'config', 'node.toml'),
    'name = "tower"\nsystem = "linux"\nbusy = "none"\n',
  );
  fs.writeFileSync(path.join(towerHome, 'config', 'policy.toml'), policy);

  const probeCmd = [process.execPath, '-e', "console.log('1239887 worker'); process.exit(0)"];
  fs.writeFileSync(
    path.join(piHome, 'config', 'node.toml'),
    [
      'name = "pi"',
      'system = "linux"',
      '',
      '[[busy.probes]]',
      'name = "agents"',
      `run = ${JSON.stringify(probeCmd)}`,
      '',
    ].join('\n'),
  );
  fs.writeFileSync(path.join(piHome, 'config', 'policy.toml'), policy);

  const helperCmd = [process.execPath, path.join(TEST_DIR, 'rpc-helper.mjs'), LEGION_BIN, piHome, piUser];
  fs.writeFileSync(
    path.join(towerHome, 'config', 'fleet.toml'),
    `[machines.tower]\nssh = "tower.example"\n\n[machines.pi]\ncommand = ${JSON.stringify(helperCmd)}\n`,
  );

  const tokenOut = JSON.parse(
    runLegion(['token.add', 'name=ui', 'principal=ui', '--json'], towerHome, towerUser),
  );
  assert.ok(tokenOut.token && tokenOut.token.startsWith('lgn_'));

  return { towerHome, towerUser, piHome, piUser, token: tokenOut.token };
}

async function dispatchSwipe(page, selector, { startX, startY, endX, endY }) {
  await page.evaluate(
    ({ sel, sx, sy, ex, ey }) => {
      const target = document.querySelector(sel);
      if (!target) throw new Error(`Swipe target not found: ${sel}`);
      const opts = (x, y) => ({
        bubbles: true,
        cancelable: true,
        pointerId: 1,
        pointerType: 'touch',
        button: 0,
        clientX: x,
        clientY: y,
      });
      target.dispatchEvent(new PointerEvent('pointerdown', opts(sx, sy)));
      target.dispatchEvent(new PointerEvent('pointermove', opts((sx + ex) / 2, (sy + ey) / 2)));
      target.dispatchEvent(new PointerEvent('pointerup', opts(ex, ey)));
    },
    { sel: selector, sx: startX, sy: startY, ex: endX, ey: endY },
  );
  await waitForLayoutSettled(page, 2);
}

const CATALOG_TOOL_RE =
  /\b(?:power|fs|fav|sync|exec|job|svc|proj|fleet|sys|meta|device|token|config|net|env)\.[a-z_]+\b/g;

async function assertNoToolNames(page, label) {
  const text = await page.locator('body').innerText();
  const matches = [...new Set(text.match(CATALOG_TOOL_RE) || [])];
  assert.deepEqual(matches, [], `Tool name(s) leaked in plain mode (${label}): ${matches.join(', ')}\n---\n${text}`);
}

async function maybeShot(page, name) {
  if (!SHOTS_DIR) return;
  fs.mkdirSync(SHOTS_DIR, { recursive: true });
  await page.screenshot({ path: path.join(SHOTS_DIR, `${name}.png`) });
}

/**
 * One scene against its own `legion serve` with the two-node fleet. `open` makes a page whose
 * errors fail the test at the end. The scenes share nothing, so they run side by side.
 */
function servedTest(name, run) {
  browserTest(name, { timeout: 150_000 }, async (_t, tracker) => {
    assert.ok(fs.existsSync(LEGION_BIN), `Release binary not found at ${LEGION_BIN}`);
    const root = makeWorkRoot();
    const fleet = setupFleet(root);
    const server = await startServer(fleet.towerHome, fleet.towerUser);
    tracker.setServerStderr(server.getStderr);
    const browser = await launchBrowser();
    const consoleErrors = [];
    const pageErrors = [];
    const open = async (label, viewport = { width: 390, height: 844 }) => {
      const ctx = await browser.newContext({ viewport, colorScheme: 'dark' });
      return tracker.attach(await ctx.newPage(), { label, collectConsole: consoleErrors, collectPage: pageErrors });
    };

    try {
      await run({ fleet, server, tracker, open });
      assert.deepEqual(pageErrors, [], `Uncaught page errors: ${pageErrors.join('\n')}`);
      assert.deepEqual(consoleErrors, [], `Console/CSP errors: ${consoleErrors.join('\n')}`);
    } finally {
      await browser.close();
      await server.stop();
      fs.rmSync(root, { recursive: true, force: true });
    }
  });
}

servedTest('real legion serve v2 UI end-to-end on phone (390x844) and desktop (1100x720)', async ({ fleet, server, tracker, open }) => {
  // ── Phone viewport (390x844) ───────────────────────────────────────────────────────────────
  tracker.setStep('phone viewport real serve login and navigation');
  const page = await open('real-phone');
  await page.goto(server.url, { waitUntil: 'domcontentloaded' });
  await page.getByRole('heading', { name: 'Connect to tower' }).waitFor();
  assert.equal(await page.locator('.wordmark').count(), 0, 'No wordmark in header');
  await maybeShot(page, 'real-phone-dark-start');
  await setTheme(page, 'light');
  await maybeShot(page, 'real-phone-light-start');
  await setTheme(page, 'dark');

  // Enter token and connect.
  await page.getByText("The token's role decides what this browser may do.").waitFor();
  await page.getByLabel('Token', { exact: true }).fill(fleet.token);
  await page.getByRole('button', { name: 'Connect' }).click();

  // Machines appear with labelled Processor / Memory / Storage, no wordmark/role chip/refresh button.
  await page.getByText('2 are on').waitFor({ timeout: 15_000 });
  assert.equal(await page.locator('.wordmark').count(), 0);
  assert.equal(await page.locator('header.top .chip').count(), 0);
  assert.equal(await page.locator('button[aria-label="Refresh"]').count(), 0);
  await page.locator('header.top a[aria-label="Settings"]').waitFor();
  assert.equal(await page.locator('nav.nav a').count(), 3, 'The bottom bar has three places');

  const towerCard = page.locator('a.machine', { hasText: 'tower' });
  await towerCard.waitFor();
  // Each figure names itself to someone who listens; seen, the legend above the list names all three.
  await towerCard.getByText(/^Processor \d+%$/).waitFor();
  await towerCard.getByText(/^Memory \d+%$/).waitFor();
  await towerCard.getByText(/^Storage \d+%$/).waitFor();

  const piCard = page.locator('a.machine', { hasText: 'pi' });
  await piCard.waitFor();
  await piCard.getByText('Busy with agents').waitFor({ timeout: 5_000 });
  const piCardText = await piCard.innerText();
  assert.ok(!piCardText.includes('[object Object]'), `raw object in pi card: ${piCardText}`);
  assert.ok(!piCardText.includes('1239887'), `raw probe detail leaked into card: ${piCardText}`);
  await maybeShot(page, 'real-phone-dark-machines');
  await setTheme(page, 'light');
  await maybeShot(page, 'real-phone-light-machines');
  await setTheme(page, 'dark');

  // Pull-to-refresh gesture on Machines list works without error.
  await dispatchSwipe(page, 'main.main', { startX: 195, startY: 160, endX: 195, endY: 280 });
  await page.getByText('2 are on').waitFor({ timeout: 10_000 });

  // Horizontal swipe across root places: Machines -> Files -> Activity -> Files -> Machines.
  await dispatchSwipe(page, 'main.main', { startX: 300, startY: 360, endX: 100, endY: 365 });
  await page.locator('header.top h1', { hasText: 'Files' }).waitFor();
  await dispatchSwipe(page, 'main.main', { startX: 300, startY: 360, endX: 100, endY: 365 });
  await page.locator('header.top h1', { hasText: 'Activity' }).waitFor();
  await dispatchSwipe(page, 'main.main', { startX: 100, startY: 360, endX: 300, endY: 365 });
  await page.locator('header.top h1', { hasText: 'Files' }).waitFor();
  await dispatchSwipe(page, 'main.main', { startX: 100, startY: 360, endX: 300, endY: 365 });
  await page.locator('header.top h1', { hasText: 'Machines' }).waitFor();

  // Open busy machine (pi): the bottom bar keeps its three places, the sections are tabs.
  await piCard.click();
  await page.getByRole('tab', { name: 'Overview' }).waitFor();
  assert.deepEqual(
    await page.getByRole('tab').allInnerTexts(),
    ['Overview', 'Files', 'Command', 'Services', 'Projects', 'Activity'],
  );
  assert.equal(await page.locator('nav.nav a').count(), 3, 'The bottom bar stays the same inside a machine');
  await page.getByText('agents: busy: 1239887 worker').waitFor({ timeout: 5_000 });
  await assertNoToolNames(page, 'real phone pi overview');
  await page.getByRole('button', { name: 'Power, pi' }).click();
  await page.locator('dialog.menu').getByRole('button', { name: 'Shut down' }).waitFor();
  await assertNoToolNames(page, 'real phone pi power');

  // Dry-run refusal on busy pi in plain mode: neutral notice, plain sentence, collapsed "More", no commands.
  await page.getByRole('button', { name: 'Sleep', exact: true }).click();
  const piDialog = page.getByRole('dialog');
  await piDialog.waitFor();
  await piDialog.getByRole('button', { name: 'Try it (dry run)' }).click();
  await piDialog.locator('.notice.neutral', { hasText: 'It would refuse right now:' }).waitFor({ timeout: 10_000 });
  assert.equal(await piDialog.locator('.notice.bad').count(), 0, 'Dry-run refusal must use neutral notice, not red error');
  assert.equal(await piDialog.locator('pre.out').count(), 0, 'Plain dry-run refusal must not show raw commands');
  const moreDetails = piDialog.locator('details.more');
  await moreDetails.waitFor();
  assert.equal(await moreDetails.getAttribute('open'), null, 'Dry-run refusal details should start collapsed');
  await assertNoToolNames(page, 'real phone pi dry-run refusal sheet');
  await maybeShot(page, 'real-phone-dark-power-refusal-plain');
  await piDialog.getByRole('button', { name: 'Cancel' }).click();
  await piDialog.waitFor({ state: 'hidden' });
  await page.getByText('agents: busy: 1239887 worker').waitFor({ timeout: 5_000 });

  // Back to Machines and open tower.
  await page.locator('header.top button[aria-label="Back"]').click();
  await page.locator('a.machine', { hasText: 'tower' }).click();
  await page.locator('.ov-rows').waitFor();
  assert.equal(
    await page.locator('.older-note').count(),
    0,
    'Current real node must not show an older-Legion note on Machine Overview',
  );
  await assertNoToolNames(page, 'real phone tower overview');
  await maybeShot(page, 'real-phone-dark-machine-overview');
  await setTheme(page, 'light');
  await maybeShot(page, 'real-phone-light-machine-overview');
  await setTheme(page, 'dark');

  // Horizontal swipe across machine parts: Overview -> Files; opens same Files browser at tower.
  await dispatchSwipe(page, 'main.main', { startX: 300, startY: 360, endX: 100, endY: 362 });
  await page.locator('[role=tab][aria-selected="true"]', { hasText: 'Files' }).waitFor();
  await page.locator('.list a.row', { hasText: 'docs' }).waitFor();
  assert.equal(
    await page.locator('.older-note').count(),
    0,
    'Current real node must not show an older-Legion note at Files root',
  );
  await page.locator('.list a.row', { hasText: 'docs' }).click();
  await page.locator('.list a.row', { hasText: 'hello.txt' }).click();
  await page.locator('.viewer pre.viewer-text').getByText('Hello from Legion real server preview.').waitFor();
  await assertNoToolNames(page, 'real phone tower files');
  await maybeShot(page, 'real-phone-dark-machine-files');
  await page.locator('.viewer-top button[aria-label="Close"]').click();
  await page.locator('.viewer').waitFor({ state: 'hidden' });

  // Real node omits move capability on fs.transfer: Send to another machine offers only Copy.
  await page.locator('.list a.row', { hasText: 'hello.txt' }).click();
  await page.locator('.viewer').waitFor();
  await page.locator('.viewer-bar button', { hasText: 'Send to' }).click();
  const realSendSheet = page.locator('.sheet');
  await realSendSheet.waitFor();
  await tracker.waitForFn(
    page,
    () => document.activeElement?.classList?.contains('sheet'),
    null,
    'real Send to sheet focus',
  );
  await realSendSheet.getByRole('button', { name: 'Copy to pi' }).waitFor();
  assert.equal(
    await realSendSheet.getByRole('button', { name: 'Move', exact: true }).count(),
    0,
    'Real node without move capability must offer only Copy when sending to another machine',
  );
  await page.keyboard.press('Escape');
  await realSendSheet.waitFor({ state: 'hidden' });
  await page.locator('.viewer-top button[aria-label="Close"]').click();
  await page.locator('.viewer').waitFor({ state: 'hidden' });
  await page.goto(`${server.url}/#/machines/tower/power`, { waitUntil: 'domcontentloaded' });
  await page.locator('dialog.menu').waitFor();
  await page.getByRole('button', { name: 'Sleep', exact: true }).waitFor();
  await page.getByRole('button', { name: 'Restart', exact: true }).waitFor();
  await page.getByRole('button', { name: 'Shut down', exact: true }).waitFor();
  await assertNoToolNames(page, 'real phone tower power');
  await maybeShot(page, 'real-phone-dark-machine-power');

  await page.getByRole('button', { name: 'Sleep', exact: true }).click();
  const towerPlainDialog = page.getByRole('dialog');
  await towerPlainDialog.waitFor();
  await towerPlainDialog.getByRole('button', { name: 'Try it (dry run)' }).click();
  await towerPlainDialog
    .locator('.notice.neutral', { hasText: /tower would go to sleep\.|It would refuse right now:/ })
    .waitFor({ timeout: 10_000 });
  assert.equal(await towerPlainDialog.locator('.notice.bad').count(), 0, 'Plain dry run must not use red error style');
  assert.equal(await towerPlainDialog.locator('pre.out').count(), 0, 'Plain dry run must not show raw commands');
  assert.ok(!(await towerPlainDialog.innerText()).includes('Dry run commands'));
  await assertNoToolNames(page, 'real phone tower plain dry-run sheet');
  await maybeShot(page, 'real-phone-dark-power-sheet-plain');
  await towerPlainDialog.getByRole('button', { name: 'Cancel' }).click();
  await towerPlainDialog.waitFor({ state: 'hidden' });

  // Command (docked at bottom with "Keep running after I leave" and a name for the task).
  await page.getByRole('tab', { name: 'Command' }).click();
  await page.locator('.dock input[aria-label="Command"]').waitFor();
  await page.locator('.dock input[aria-label="Command"]').fill('echo hello-stream-one; sleep 0.15; echo hello-stream-two');
  await page.locator('.dock button[type="submit"]').click();
  // The time it took replaces "Running" once the command is over.
  await page.locator('.run-meta:not([role=status])', { hasText: /\d/ }).waitFor({ timeout: 10_000 });
  assert.match(await page.locator('.run-cmd').innerText(), /^echo hello-stream-one/);
  const runOut = await page.locator('pre.out').innerText();
  assert.match(runOut, /^hello-stream-one\n/);
  assert.match(runOut, /\nhello-stream-two/);
  assert.equal(await page.locator('.run-meta.failed').count(), 0);
  await maybeShot(page, 'real-phone-dark-machine-command');

  // Start a named background job using "Keep running after I leave" and a name.
  await page.getByLabel(/Keep running after I leave/i).check();
  await page.getByLabel('Name for background task').fill('Stream check');
  await page.locator('.dock input[aria-label="Command"]').fill('echo job-live-line; sleep 30');
  await page.locator('.dock button[type="submit"]').click();
  await page.getByRole('button', { name: 'Follow output' }).click();
  await page.getByText('Stream check').first().waitFor({ timeout: 10_000 });
  // What it prints is on the page at once, and the command behind it only with Technical details.
  await page.getByRole('region', { name: 'Output' }).waitFor();
  assert.ok(!(await page.locator('main.main').innerText()).includes('sleep 30'));
  await page.locator('pre.out').getByText('job-live-line').waitFor({ timeout: 10_000 });
  await maybeShot(page, 'real-phone-dark-activity-detail');
  await page.getByRole('button', { name: 'Stop', exact: true }).click();
  await page.locator('.state', { hasText: 'Stopped' }).first().waitFor({ timeout: 10_000 });

  // Start an unnamed background job to verify raw commands/exit codes stay hidden in plain Activity.
  await page.goto(`${server.url}/#/machines/tower/command`, { waitUntil: 'domcontentloaded' });
  await page.getByLabel(/Keep running after I leave/i).check();
  await page.getByLabel('Name for background task').fill('');
  await page.locator('.dock input[aria-label="Command"]').fill('echo secret-shell-cmd-token');
  await page.locator('.dock button[type="submit"]').click();
  await page.locator('.run-job', { hasText: 'Started Command' }).waitFor({ timeout: 10_000 });

  // Activity screen in plain mode: shows "Stream check" and "Command", NO raw shell command, NO exit 0.
  await page.goto(`${server.url}/#/activity`, { waitUntil: 'domcontentloaded' });
  await page.getByText('Stream check').first().waitFor({ timeout: 10_000 });
  await page.getByText('Command').first().waitFor({ timeout: 10_000 });
  const plainActivityText = await page.locator('main.main').innerText();
  assert.ok(!plainActivityText.includes('secret-shell-cmd-token'), `Raw command leaked in plain Activity: ${plainActivityText}`);
  assert.ok(!plainActivityText.includes('job-live-line'), `Raw command leaked in plain Activity: ${plainActivityText}`);
  assert.ok(!/\bexit \d+\b/i.test(plainActivityText), `Exit code leaked in plain Activity: ${plainActivityText}`);
  await assertNoToolNames(page, 'real phone plain activity');
  await maybeShot(page, 'real-phone-dark-activity-plain');

  // "Jump to" finds every action, and no tools while Technical details is off.
  await page.getByRole('button', { name: 'Jump to', exact: true }).click();
  const jumpField = page.getByRole('combobox', { name: 'Jump to' });
  await jumpField.fill('tools');
  await page.locator('.jump [role=status]').waitFor();
  await jumpField.fill('restart tower');
  await page.getByRole('option', { name: 'Restart tower', exact: true }).waitFor();
  await assertNoToolNames(page, 'real phone plain actions');
  await maybeShot(page, 'real-phone-dark-actions');
  await jumpField.press('Escape');
  await jumpField.waitFor({ state: 'detached' });

  // Settings via top-right gear: turn Technical details on, inspect Appearance live, check This browser.
  await page.locator('header.top a[aria-label="Settings"]').click();
  await page.locator('header.top h1', { hasText: 'Settings' }).waitFor();
  await maybeShot(page, 'real-phone-dark-settings');

  // Left-edge swipe back from Settings works on non-Android browsers.
  await dispatchSwipe(page, 'main.main', { startX: 12, startY: 360, endX: 180, endY: 362 });
  await page.locator('header.top h1', { hasText: 'Machines' }).waitFor();

  // On a phone the appearance controls are on Settings itself: live accent/text changes, no reload.
  await page.locator('header.top a[aria-label="Settings"]').click();
  await page.getByRole('button', { name: 'Blue' }).click();
  assert.equal(await page.evaluate(() => document.documentElement.dataset.accent), 'blue');
  await page.getByRole('button', { name: 'Large' }).click();
  assert.equal(await page.evaluate(() => document.documentElement.dataset.text), 'large');
  await maybeShot(page, 'real-phone-dark-appearance');
  await page.getByRole('button', { name: 'Green' }).click();
  await page.getByRole('button', { name: 'Medium' }).click();

  // Technical details is a switch on the same screen.
  await page.getByLabel(/Technical details/i).check();

  // Activity in technical mode NOW shows raw command and exit 0.
  await page.goto(`${server.url}/#/activity`, { waitUntil: 'domcontentloaded' });
  await page.getByText('echo secret-shell-cmd-token').first().waitFor({ timeout: 10_000 });
  await page.locator('.state', { hasText: 'exit 0' }).first().waitFor({ timeout: 10_000 });
  await maybeShot(page, 'real-phone-dark-activity-tech');

  // Technical mode adds All tools -> fan-out meta.version & power.restart dry-run + sheet.
  await page.getByRole('button', { name: 'Jump to', exact: true }).click();
  await page.getByRole('option', { name: 'All tools' }).click();
  await page.getByLabel('Search tools').fill('token.add');
  await page.locator('a.row.off', { hasText: 'token.add' }).waitFor();
  await page.getByLabel('Search tools').fill('meta.version');
  await page.locator('a.row', { hasText: 'meta.version' }).first().click();
  await page.locator('#tool-target-on').selectOption('all');
  await page.getByRole('button', { name: 'Run', exact: true }).click();
  await page.locator('.label', { hasText: /^pi$/i }).waitFor({ timeout: 10_000 });
  await page.locator('.label', { hasText: /^tower$/i }).waitFor();

  await page.goto(`${server.url}/#/actions/all/power.restart`, { waitUntil: 'domcontentloaded' });
  await page.getByRole('button', { name: 'Try it (dry run)' }).click();
  await page.locator('dl.kv').getByText('restart').first().waitFor({ timeout: 10_000 });
  await page.getByRole('button', { name: 'Restart tower', exact: true }).click();
  const dialog = page.getByRole('dialog');
  await dialog.waitFor();
  await dialog.getByRole('heading', { name: 'Restart tower now?' }).waitFor();
  await maybeShot(page, 'real-phone-dark-power-sheet');
  await dialog.getByRole('button', { name: 'Cancel' }).click();
  await dialog.waitFor({ state: 'hidden' });

  const powerStatus = JSON.parse(
    runLegion(['power.status', '--json'], fleet.towerHome, fleet.towerUser),
  );
  assert.equal(powerStatus.pending, undefined);

  // Settings -> Connections: Forget this browser opens calm confirmation sheet.
  await page.goto(`${server.url}/#/settings/device`, { waitUntil: 'domcontentloaded' });
  const forgetBtn = page.getByRole('button', { name: 'Forget this browser' });
  await forgetBtn.waitFor();
  assert.ok(!(await forgetBtn.getAttribute('class')).includes('danger'));
  await forgetBtn.click();
  const forgetDialog = page.getByRole('dialog');
  await forgetDialog.waitFor();
  await forgetDialog.getByRole('button', { name: 'Cancel' }).click();
  await forgetDialog.waitFor({ state: 'hidden' });

  await page.context().close();

  // ── Wide desktop viewport (1100x720) ───────────────────────────────────────────────────────
  tracker.setStep('wide desktop real serve login and navigation');
  const wide = await open('real-wide', { width: 1100, height: 720 });

  // One-time #token= URL fragment login removes the token from the address bar immediately.
  await wide.goto(`${server.url}/#token=${encodeURIComponent(fleet.token)}`, {
    waitUntil: 'domcontentloaded',
  });
  await wide.locator('.split-left .split-label-text', { hasText: /^2 on$/ }).waitFor({ timeout: 15_000 });
  assert.ok(!wide.url().includes(fleet.token), `token leaked in URL: ${wide.url()}`);

  // Rail has 3 root places + Settings at the foot.
  await wide.locator('nav.nav a.last', { hasText: 'Settings' }).waitFor();
  await wide.locator('.split h2.pane-title', { hasText: 'tower' }).waitFor();
  await maybeShot(wide, 'real-wide-dark-machines');
  await setTheme(wide, 'light');
  await maybeShot(wide, 'real-wide-light-machines');
  await setTheme(wide, 'dark');

  await wide.locator('nav.nav a', { hasText: 'Activity' }).click();
  await wide.getByText('Stream check').first().waitFor({ timeout: 10_000 });
  await maybeShot(wide, 'real-wide-dark-activity');

  await wide.getByRole('button', { name: 'Jump to', exact: true }).click();
  await wide.getByRole('option', { name: 'Check machines' }).waitFor();
  await maybeShot(wide, 'real-wide-dark-actions');
  await wide.keyboard.press('Escape');
  await wide.locator('.jump').waitFor({ state: 'detached' });

  await wide.locator('nav.nav a.last', { hasText: 'Settings' }).click();
  await wide.getByText('Forget this browser').waitFor();
  const paneWidth = await wide.locator('.settings-pane').evaluate((el) => el.getBoundingClientRect().width);
  assert.ok(paneWidth <= 561, `Expected wide Settings reading column <= 560px, got ${paneWidth}`);
  await maybeShot(wide, 'real-wide-dark-settings');
});

// Mock mode checks (v2 full suite: off vs last-on, plain vs tech, QR invite, limited, multi)
const mockViewports = SHOTS_DIR
  ? [
      ['phone', { width: 390, height: 844 }],
      ['wide', { width: 1100, height: 720 }],
    ]
  : [['phone', { width: 390, height: 844 }]];

for (const [label, viewport] of mockViewports) {
  servedTest(`mock mode checks (${label})`, async ({ server, tracker, open }) => {
    const p = await open(`mock-${label}`, viewport);

    // Default mock: 3 on, 2 off (laptop, last on 14 days ago, with Wake; nas without).
    await p.goto(`${server.url}/?mock`, { waitUntil: 'domcontentloaded' });
    if (label === 'wide') {
      await p.locator('.split-left .split-label-text', { hasText: /^3 on$/ }).waitFor();
      await p.locator('.split-left p.label', { hasText: /^2 off$/ }).waitFor();
    } else {
      await p.getByText('3 are on, 2 are off').waitFor();
    }
    await p.locator('a.machine', { hasText: 'tower' }).getByText('2 things running').waitFor();
    await p.locator('a.machine', { hasText: 'studio' }).getByText('Busy with agents').waitFor();
    await p.locator('a.machine', { hasText: 'pi' }).getByText('Idle').waitFor();
    const laptopRow = p.locator('.machine.off', { hasText: 'laptop' });
    await laptopRow.getByText('14 days ago').waitFor();
    await laptopRow.getByRole('button', { name: 'Wake' }).waitFor();
    const nasRow = p.locator('.machine.off', { hasText: 'nas' });
    await nasRow.getByText('Off').waitFor();
    assert.equal(await nasRow.getByRole('button', { name: 'Wake' }).count(), 0);
    await setTheme(p, 'dark');
    await assertNoToolNames(p, `mock ${label} machines`);
    await maybeShot(p, `mock-${label}-dark-machines`);
    if (SHOTS_DIR) {
      await setTheme(p, 'light');
      await maybeShot(p, `mock-${label}-light-machines`);
      await setTheme(p, 'dark');
    }

    // Offline Wake button opens the shared wake sheet directly in the waking state.
    await laptopRow.getByRole('button', { name: 'Wake' }).click();
    const wakeDialog = p.getByRole('dialog');
    await wakeDialog.waitFor();
    await wakeDialog.getByRole('heading', { name: 'Waking laptop…' }).waitFor();
    await wakeDialog.getByText('The wake signal has already been sent.').waitFor();
    await assertNoToolNames(p, `mock ${label} wake sheet`);
    await wakeDialog.getByRole('button', { name: 'Stop waiting', exact: true }).click();
    await wakeDialog.waitFor({ state: 'hidden' });
    await p.locator('.machine.off', { hasText: 'laptop' }).getByText('Waking…').waitFor();
    assert.equal(
      await p.locator('.machine.off', { hasText: 'laptop' }).getByRole('button', { name: 'Wake' }).count(),
      0,
      'Wake button should hide while waiting for machine to answer',
    );
    await maybeShot(p, `mock-${label}-dark-wake-sent`);

    // Mock idle machine (pi) Power dry run in plain mode: one plain sentence, no commands.
    await p.goto(`${server.url}/?mock#/machines/pi/power`, { waitUntil: 'domcontentloaded' });
    await p.getByRole('button', { name: 'Sleep', exact: true }).click();
    const piSleepDialog = p.getByRole('dialog');
    await piSleepDialog.waitFor();
    await piSleepDialog.getByRole('button', { name: 'Try it (dry run)' }).click();
    await piSleepDialog.locator('.notice.neutral', { hasText: 'pi would go to sleep.' }).waitFor();
    assert.equal(await piSleepDialog.locator('pre.out').count(), 0, 'Plain dry run must not show commands');
    assert.ok(!(await piSleepDialog.innerText()).includes('Dry run commands'));
    await assertNoToolNames(p, `mock ${label} pi plain dry-run sheet`);
    await maybeShot(p, `mock-${label}-dark-power-sheet-plain`);
    await piSleepDialog.getByRole('button', { name: 'Cancel' }).click();
    await piSleepDialog.waitFor({ state: 'hidden' });

    // Activity plain vs technical, and Stop on a running row.
    await p.goto(`${server.url}/?mock#/activity`, { waitUntil: 'domcontentloaded' });
    await p.getByText('Photo backup').first().waitFor();
    await p.getByText('Tests for website').first().waitFor();
    await p.getByText('Restart').first().waitFor();
    const mockPlainAct = await p.locator('main.main').innerText();
    assert.ok(!mockPlainAct.includes('rsync -av'), `Raw command leaked: ${mockPlainAct}`);
    assert.ok(!mockPlainAct.includes('npm test'), `Raw command leaked: ${mockPlainAct}`);
    assert.ok(!/\bexit \d+\b/i.test(mockPlainAct), `Exit code leaked: ${mockPlainAct}`);
    await assertNoToolNames(p, `mock ${label} activity plain`);
    await maybeShot(p, `mock-${label}-dark-activity-plain`);
    if (SHOTS_DIR) {
      await setTheme(p, 'light');
      await maybeShot(p, `mock-${label}-light-activity-plain`);
      await setTheme(p, 'dark');
    }

    // What runs can be stopped from its row on every screen size, and the first press only asks.
    const backupRow = p.locator('.act', { hasText: 'Photo backup' }).first();
    await backupRow.getByRole('button', { name: 'Stop', exact: true }).click();
    await backupRow.getByRole('button', { name: 'Stop, press again' }).waitFor();
    await p.keyboard.press('Escape');
    await backupRow.getByRole('button', { name: 'Stop', exact: true }).waitFor();
    assert.match(await backupRow.locator('.state').innerText(), /^\d+:\d\d$/);

    // The address of the former Actions page opens the same index as "Jump to".
    await p.goto(`${server.url}/?mock#/actions`, { waitUntil: 'domcontentloaded' });
    await p.getByRole('combobox', { name: 'Jump to' }).fill('sleep');
    await p.getByRole('option', { name: 'Sleep tower' }).waitFor();
    await assertNoToolNames(p, `mock ${label} actions plain`);
    await maybeShot(p, `mock-${label}-dark-actions`);
    if (SHOTS_DIR) {
      await setTheme(p, 'light');
      await maybeShot(p, `mock-${label}-light-actions`);
      await setTheme(p, 'dark');
    }

    // Mock Connections (single machine): a quiet hint to pair a second one.
    await p.goto(`${server.url}/?mock=update#/settings/connections`, { waitUntil: 'domcontentloaded' });
    await p.getByText('Pair with a second machine so this device still works when tower is off.').waitFor();
    await assertNoToolNames(p, `mock ${label} connections single`);
    await maybeShot(p, `mock-${label}-dark-connections-single`);

    // Mock Connections (multi) + Let a device in (plain wording + square SVG QR code).
    await p.goto(`${server.url}/?mock=multi#/settings/connections`, { waitUntil: 'domcontentloaded' });
    await p.getByText(/^Machines this (phone|computer) can use$/).waitFor();
    await p.getByText('Devices that can use tower').waitFor();
    await p.getByText('My phone').waitFor();
    assert.equal(await p.getByText(/Pair with a second machine so this device still works/).count(), 0);
    await maybeShot(p, `mock-${label}-dark-connections`);

    await p.getByRole('link', { name: 'Let a device in' }).click();
    await p.getByText('Same access as').waitFor();
    const inviteFormText = await p.locator('main.main').innerText();
    assert.ok(!inviteFormText.includes('policy.toml'), `Jargon leaked in plain invite screen: ${inviteFormText}`);
    await p.getByRole('button', { name: 'Make invite' }).click();
    const qrSvg = p.locator('.qr-box svg path');
    await qrSvg.waitFor();
    const qrD = await qrSvg.getAttribute('d');
    assert.ok(qrD && qrD.length > 200, 'Expected non-trivial SVG QR path');
    const qrBoxWidth = await p.locator('.qr-box').evaluate((el) => el.getBoundingClientRect().width);
    assert.ok(qrBoxWidth <= 320, `Expected square QR box <= 320px wide, got ${qrBoxWidth}`);
    await p.getByText(/^Once, until \d/).waitFor();
    await p.getByText('Do everything except change permissions').waitFor();
    assert.ok(!(await p.locator('main.main').innerText()).includes('for phone (operator)'));
    await assertNoToolNames(p, `mock ${label} invite qr`);
    await maybeShot(p, `mock-${label}-dark-invite-qr`);
    if (SHOTS_DIR) {
      await setTheme(p, 'light');
      await maybeShot(p, `mock-${label}-light-invite-qr`);
      await setTheme(p, 'dark');
    }

    // Mock Technical details mode.
    await p.goto(`${server.url}/?mock=tech#/activity`, { waitUntil: 'domcontentloaded' });
    await p.getByText('rsync -av /home/me/photos/ nas:/volume1/photos/').first().waitFor();
    await p.locator('.state', { hasText: 'exit 1' }).first().waitFor();
    await maybeShot(p, `mock-${label}-dark-activity-tech`);

    // Empty Activity state.
    await p.goto(`${server.url}/?mock=empty#/activity`, { waitUntil: 'domcontentloaded' });
    await p.getByText('Nothing has run yet').waitFor();
    await p.getByText('Commands, transfers and power actions show up here.').waitFor();
    await assertNoToolNames(p, `mock ${label} activity empty`);
    await maybeShot(p, `mock-${label}-dark-activity-empty`);

    // A limited role finds what it may do and nothing it may not.
    await p.goto(`${server.url}/?mock=limited#/actions`, { waitUntil: 'domcontentloaded' });
    const limitedField = p.getByRole('combobox', { name: 'Jump to' });
    await limitedField.fill('tower');
    await p.getByRole('option', { name: 'Files on tower' }).waitFor();
    assert.equal(await p.getByRole('option', { name: /^(Sleep|Restart|Shut down|Run a command)/ }).count(), 0);
    await limitedField.fill('');
    await assertNoToolNames(p, `mock ${label} actions limited`);
    await maybeShot(p, `mock-${label}-dark-actions-limited`);

    // A role with no actions at all still finds the places.
    await p.goto(`${server.url}/?mock=none#/actions`, { waitUntil: 'domcontentloaded' });
    await p.getByRole('option', { name: 'Settings', exact: true }).waitFor();
    assert.equal(await p.getByRole('option', { name: /machine|Copy|Update/ }).count(), 0);
    await assertNoToolNames(p, `mock ${label} actions empty`);
    await maybeShot(p, `mock-${label}-dark-actions-empty`);

    // Mock pairing start screen.
    await p.goto(`${server.url}/?mock=pair`, { waitUntil: 'domcontentloaded' });
    await p.getByRole('heading', { name: 'Pair this device' }).waitFor();
    await tracker.waitForFn(
      p,
      () => {
        const el = document.querySelector('label.field input');
        return el && el.value === 'My phone';
      },
      null,
      'pair screen prefilled device name My phone',
    );
    await maybeShot(p, `mock-${label}-dark-start-pair`);

    if (SHOTS_DIR) {
      await p.goto(`${server.url}/?mock#/machines/tower`, { waitUntil: 'domcontentloaded' });
      await p.locator('.ov-rows').waitFor();
      await setTheme(p, 'dark');
      await maybeShot(p, `mock-${label}-dark-overview`);
      await setTheme(p, 'light');
      await maybeShot(p, `mock-${label}-light-overview`);
      await setTheme(p, 'dark');

      await p.goto(`${server.url}/?mock#/machines/tower/command`, { waitUntil: 'domcontentloaded' });
      await p.locator('input[aria-label="Command"]').fill('df -h /');
      await p.locator('form.prompt button[type="submit"]').click();
      await p.locator('pre.out').getByText('/dev/nvme0n1p5').waitFor();
      await maybeShot(p, `mock-${label}-dark-command`);
      await setTheme(p, 'light');
      await maybeShot(p, `mock-${label}-light-command`);
      await setTheme(p, 'dark');

      await p.goto(`${server.url}/?mock#/settings`, { waitUntil: 'domcontentloaded' });
      await p.getByText('Technical details').waitFor();
      await maybeShot(p, `mock-${label}-dark-settings`);
      await setTheme(p, 'light');
      await maybeShot(p, `mock-${label}-light-settings`);
      await setTheme(p, 'dark');

      await p.goto(`${server.url}/?mock#/settings/appearance`, { waitUntil: 'domcontentloaded' });
      await p.getByText('Accent').waitFor();
      await maybeShot(p, `mock-${label}-dark-appearance`);
      await setTheme(p, 'light');
      await maybeShot(p, `mock-${label}-light-appearance`);
    }
  });
}

browserTest(
  'fast start with an offline dual-boot machine paints immediately and keeps known-off machines calm on reload',
  { timeout: 120_000 },
  async (_t, tracker) => {
    assert.ok(fs.existsSync(LEGION_BIN), `Release binary not found at ${LEGION_BIN}`);
    const root = makeWorkRoot();
    const fleet = setupFleet(root);

    const hangCmd = [process.execPath, '-e', 'setInterval(() => {}, 60000)'];
    fs.appendFileSync(
      path.join(fleet.towerHome, 'config', 'fleet.toml'),
      [
        '',
        '[machines.dead]',
        '[[machines.dead.systems]]',
        'name = "linux"',
        `command = ${JSON.stringify(hangCmd)}`,
        '[[machines.dead.systems]]',
        'name = "windows"',
        `command = ${JSON.stringify(hangCmd)}`,
        '',
      ].join('\n'),
    );

    const server = await startServer(fleet.towerHome, fleet.towerUser);
    tracker.setServerStderr(server.getStderr);
    const browser = await launchBrowser();

    const consoleErrors = [];
    const pageErrors = [];

    try {
      const ctx = await browser.newContext({
        viewport: { width: 390, height: 844 },
        colorScheme: 'dark',
      });
      const page = tracker.attach(await ctx.newPage(), {
        label: 'fast-start',
        collectConsole: consoleErrors,
        collectPage: pageErrors,
      });

      tracker.setStep('connect and verify progressive paint before dead dual-boot probe times out');
      await page.goto(server.url, { waitUntil: 'domcontentloaded' });
      await page.getByLabel('Token', { exact: true }).fill(fleet.token);

      await page.getByRole('button', { name: 'Connect' }).click();

      // This node paints immediately while the never-seen offline machine `dead` is still being probed.
      await tracker.waitForLocator(page.locator('a.machine', { hasText: 'tower' }), 'tower machine card');
      await tracker.waitForLocator(
        page.locator('.machine.asking', { hasText: 'dead' }),
        'dead machine shown as Checking while probing',
      );
      assert.equal(
        await page.locator('.machine.off', { hasText: 'dead' }).count(),
        0,
        'tower must paint before the hung dual-boot probe settles dead to Off',
      );
      await tracker.waitForLocator(page.locator('a.machine', { hasText: 'pi' }), 'pi machine card');

      // Full list settles to "2 are on, 1 is off" with dead calmly under Off.
      tracker.setStep('wait for dead machine to settle to Off');
      const deadRow = page.locator('.machine.off', { hasText: 'dead' });
      await tracker.waitForLocator(deadRow, 'dead machine settled to Off', { timeout: 20_000 });
      await tracker.waitForLocator(page.getByText('2 are on, 1 is off'), '2 are on, 1 is off summary');
      const deadRowText = await deadRow.innerText();
      assert.match(deadRowText, /Off/);
      assert.ok(
        !deadRowText.includes("None of dead's systems answered"),
        `raw dual-boot error leaked into list row: ${deadRowText}`,
      );

      // Persistent cache stores non-secret machine metadata (no token).
      const cachedRaw = await page.evaluate(() => localStorage.getItem('legion.cache.fleet'));
      assert.ok(cachedRaw, 'expected legion.cache.fleet in localStorage');
      assert.ok(!cachedRaw.includes(fleet.token), 'token must never be written to fleet cache');
      const cached = JSON.parse(cachedRaw);
      assert.equal(cached.value.node, 'tower');
      assert.equal(cached.value.machines.length, 3);

      // Return visit keeps known-off `dead` calmly under Off (NEVER flips it back to Checking…).
      // Observe every DOM mutation from document start across reload rather than relying on a wall-clock race.
      tracker.setStep('reload and verify dead never flashes Checking');
      await page.addInitScript(() => {
        window.__SAW_DEAD_ASKING__ = false;
        const scan = () => {
          for (const el of document.querySelectorAll('.machine.asking')) {
            if (el.textContent?.includes('dead')) {
              window.__SAW_DEAD_ASKING__ = true;
            }
          }
        };
        const obs = new MutationObserver(scan);
        if (document.documentElement) {
          obs.observe(document.documentElement, { subtree: true, childList: true, attributes: true, characterData: true });
        } else {
          document.addEventListener('DOMContentLoaded', () => {
            scan();
            obs.observe(document.documentElement, { subtree: true, childList: true, attributes: true, characterData: true });
          });
        }
      });
      await page.reload({ waitUntil: 'domcontentloaded' });
      await tracker.waitForLocator(page.locator('.machine.off', { hasText: 'dead' }), 'cached dead row under Off after reload');
      await waitForLayoutSettled(page, 2);
      assert.equal(
        await page.evaluate(() => Boolean(window.__SAW_DEAD_ASKING__)),
        false,
        'Known-off machine must never flip back to asking/checking on reload',
      );
      assert.equal(
        await page.locator('.machine.asking', { hasText: 'dead' }).count(),
        0,
        'Known-off machine must not flip back to asking/checking on reload',
      );

      // Forgetting this browser via Settings -> Connections clears the persistent fleet cache too.
      tracker.setStep('forget browser clears fleet cache');
      await page.locator('header.top a[aria-label="Settings"]').click();
      await page.locator('a.row', { hasText: 'Connections' }).click();
      await page.getByRole('button', { name: 'Forget this browser' }).click();
      const dialog = page.getByRole('dialog');
      await dialog.waitFor();
      await dialog.getByRole('button', { name: 'Forget this browser' }).click();
      await tracker.waitForLocator(
        page.getByRole('heading', { name: 'Connect to tower' }),
        'Connect screen after Forget this browser',
      );
      const afterForget = await page.evaluate(() => localStorage.getItem('legion.cache.fleet'));
      assert.equal(afterForget, null, 'fleet cache should be cleared on forget');

      await ctx.close();
      assert.deepEqual(pageErrors, [], `Uncaught page errors: ${pageErrors.join('\n')}`);
      assert.deepEqual(consoleErrors, [], `Console/CSP errors: ${consoleErrors.join('\n')}`);
    } finally {
      await browser.close();
      await server.stop();
      fs.rmSync(root, { recursive: true, force: true });
    }
  },
);

// Every page below starts from its own `?mock=` address.
function fleetConnectionsTest(name, run) {
  servedTest(`fleet connections: ${name}`, async ({ server, open }) => {
    await run({ p: await open('fleet-connections'), server });
  });
}

fleetConnectionsTest('paired machines, a changed identity, and Review', async ({ p, server }) => {
  // 1. Pairing from StartView shows plain fleet sync summary on Machines ONLY (not repeated on Connections).
  await p.goto(`${server.url}/?mock=pair`, { waitUntil: 'domcontentloaded' });
  await p.getByRole('button', { name: 'Paste invite' }).click();
  await p.locator('textarea').fill('legion-invite-1.mock.test');
  await p.getByRole('button', { name: 'Pair device' }).click();
  await p.getByText('Paired with tower and shared with pi.').waitFor({ timeout: 5000 });
  await p.getByText('studio did not answer and will get this device at the next sync.').waitFor();
  await assertNoToolNames(p, 'post-pair sync summary plain');

  await p.locator('header.top a[aria-label="Settings"]').click();
  await p.locator('a.row', { hasText: 'Connections' }).click();
  await p.getByText('Machines this phone can use').waitFor();
  assert.equal(
    await p.getByText('Paired with tower and shared with pi.').count(),
    0,
    'Pairing sync notice must appear only on the screen the user landed on, not repeated on Connections',
  );

  // 2. Settings -> Connections lists every machine once with how it is reached; one that needs a
  //    look says so first (NEVER an inline Accept button on the list!).
  const machineRow = (name) => p.locator(`a.row[href="#/settings/connections/node/${name}"]`);
  await p.goto(`${server.url}/?mock=fleet,enrol#/settings/connections`, { waitUntil: 'domcontentloaded' });
  await machineRow('tower').getByText('Used first').waitFor();
  await machineRow('pi').getByText('Direct').waitFor();
  await machineRow('studio').getByText('Not shared yet').waitFor();
  await machineRow('nas').getByText('Through tower').waitFor();
  await machineRow('mini').getByText('Identity changed').waitFor();
  assert.equal(
    await p.locator('a.row[href*="/node/"]').first().getAttribute('href'),
    '#/settings/connections/node/mini',
    'The machine that needs a look comes first',
  );
  assert.equal(
    await p.getByRole('button', { name: 'Accept new identity' }).count(),
    0,
    'Connections list must never show an inline Accept button',
  );
  // The devices let in, in plain mode, shows plain access wording, NEVER `device:...`.
  const connectionsText = await p.locator('main.main').innerText();
  assert.ok(
    !connectionsText.includes('device:my-phone'),
    `Raw device principal leaked in plain Connections: ${connectionsText}`,
  );
  await assertNoToolNames(p, 'fleet connections plain');

  // Open a learned machine's connection page (`pi`) in plain mode and assert zero tool names.
  await p.locator('a.row[href="#/settings/connections/node/pi"]').click();
  await p.getByText('Learned from').waitFor();
  await p.getByText('tower').first().waitFor();
  await assertNoToolNames(p, 'learned machine connection page plain');
  await p.locator('header.top button[aria-label="Back"]').click();

  // A machine that does not know this device yet: say so, and share the device list from here.
  await machineRow('studio').click();
  await p.getByText('studio does not know this device yet').waitFor();
  await p.getByRole('button', { name: 'Share device list' }).click();
  await p.getByText('tower shared its device list with studio.').waitFor();
  const syncCall = await p.evaluate(() => window.__LEGION_MOCK_CALLS__.find((c) => c.tool === 'fleet.sync'));
  assert.deepEqual(syncCall, {
    tool: 'fleet.sync',
    args: { direction: 'push', documents: ['devices.toml'], machines: ['studio'] },
    on: 'tower',
  });

  // Open the identity-changed machine (`mini`): verify old & new fingerprints AND changed
  // address/port are displayed BEFORE Accept new identity, then accept cleanly.
  await machineRow('mini').click();
  await p.getByText('Fingerprint', { exact: true }).waitFor();
  await p.getByText('SHA256:oldMiniKey1111111111111111111111111111111').waitFor();
  await p.getByText('SHA256:newMiniKey2222222222222222222222222222222').waitFor();
  await p.getByText(/Was\s*mini\.example\.net/).waitFor();
  await p.getByText(/Now\s*mini-new\.example\.net/).waitFor();
  await p.getByText(/Now\s*2222$/).waitFor();
  await assertNoToolNames(p, 'identity-changed connection page plain');

  await p.getByRole('button', { name: 'Accept new identity' }).click();
  await p.getByText('Identity changed', { exact: true }).waitFor({ state: 'hidden' });
  await p.getByText('Direct', { exact: true }).waitFor();
});

fleetConnectionsTest('identity reports that offer no Accept, a reserved name, and the sync hint', async ({ p, server }) => {
  // Paired machine with an identity-change report is informational only (no Accept button).
  await p.goto(`${server.url}/?mock=fleet,pairedchg#/settings/connections/node/tower`, {
    waitUntil: 'domcontentloaded',
  });
  await p.getByText('Identity changed', { exact: true }).waitFor();
  await p.getByText('SHA256:oldTowerKey').waitFor();
  await p.getByRole('link', { name: 'Pair again' }).waitFor();
  assert.equal(
    await p.getByRole('button', { name: 'Accept new identity' }).count(),
    0,
    'Directly paired machine must never offer Accept new identity',
  );
  await p.getByRole('button', { name: 'Dismiss' }).waitFor();
  await assertNoToolNames(p, 'paired identity-changed page plain');

  // Conflicting reports on a learned machine block Accept new identity.
  await p.goto(`${server.url}/?mock=fleet,conflict#/settings/connections/node/mini`, {
    waitUntil: 'domcontentloaded',
  });
  await p.getByText('Conflicting reports').waitFor();
  assert.equal(
    await p.getByRole('button', { name: 'Accept new identity' }).count(),
    0,
    'Conflicting reports must block Accept new identity',
  );
  await assertNoToolNames(p, 'conflicting identity-changed page plain');

  // A paired machine stored under `local` (the name kept for this computer) is flagged on the
  // list, and its page says why and offers one Forget connection.
  await p.goto(`${server.url}/?mock=reservedlocal#/settings/connections`, { waitUntil: 'domcontentloaded' });
  await p.locator('a.row', { hasText: 'Name not allowed' }).click();
  await p.locator('.notice', { hasText: 'This machine uses the name kept for this computer' }).waitFor();
  assert.equal(await p.getByRole('button', { name: 'Use this machine first' }).count(), 0);
  assert.equal(await p.getByRole('button', { name: 'Forget connection' }).count(), 1);
  await p.getByRole('button', { name: 'Forget connection' }).click();
  await p.locator('.sheet').getByRole('button', { name: 'Forget connection' }).click();
  await p.getByText('Machines this').waitFor();
  await p.getByText('Name not allowed').waitFor({ state: 'hidden' });
  await assertNoToolNames(p, 'reserved-name connection plain');

  // 3. Technical mode shows the exact fleet.sync hint for unsynced machines.
  await p.goto(`${server.url}/?mock=fleet,tech#/settings/connections/node/studio`, { waitUntil: 'domcontentloaded' });
  await p.locator('.notice').getByText('legion fleet.sync').waitFor();
});

fleetConnectionsTest('inviting a device, its role, and where it was delivered', async ({ p, server }) => {
  // 4. "Let a device in", the primary `device.roles` path: offers node-supplied role
  //    descriptions, owner-strength switch, and reports fleet delivery.
  await p.goto(`${server.url}/?mock=fleet,enrol#/settings/connections/invite`, { waitUntil: 'domcontentloaded' });
  const role = (name) => p.getByRole('radiogroup', { name: 'Access' }).getByRole('radio', { name });
  await role(/^Look only\s*Read status and files, change nothing$/).waitFor();
  assert.equal(await role(/^Look only/).isChecked(), true, 'The least access is chosen first');
  await p.getByText('Name for this device').waitFor();
  await assertNoToolNames(p, 'fleet invite plain observer via device.roles');

  // Selecting owner reveals the Allow full owner access switch and disables Make invite until ticked.
  await p.locator('label.field input[type="text"]').fill('tablet');
  await role(/^Everything/).check();
  await p.getByText('Allow full owner access').waitFor();
  const makeBtn = p.getByRole('button', { name: 'Make invite' });
  assert.equal(await makeBtn.isDisabled(), true, 'Owner invite must stay disabled until Allow full owner access is ticked');
  await p.locator('label.row-switch input[type="checkbox"]').check();
  assert.equal(await makeBtn.isDisabled(), false);

  // Switch back to operator and create invite; auto-enrol completes and shows fleet delivery.
  await role(/^Operate\s*Read, change files, and run commands, as strong as this account$/).check();
  assert.equal(await p.getByText('Allow full owner access').count(), 0);
  await makeBtn.click();
  await p.getByText('tablet is paired.').waitFor({ timeout: 5000 });
  await p.getByText('Received by pi and tower. laptop, nas and studio will get it at the next sync.').waitFor();
  await assertNoToolNames(p, 'fleet invite paired delivery plain');

  // 5. Fallback policy.toml path (`noroles`): still loads roles and plain descriptions from live policy.
  await p.goto(`${server.url}/?mock=fleet,noroles#/settings/connections/invite`, {
    waitUntil: 'domcontentloaded',
  });
  await role(/^Look only\s*Read status and files, change nothing$/).waitFor();
  await assertNoToolNames(p, 'fleet invite fallback policy.toml plain');

  // 6. Refusal path (`noroles,denyread`): says plainly this device may not see the roles.
  await p.goto(`${server.url}/?mock=fleet,noroles,denyread#/settings/connections/invite`, {
    waitUntil: 'domcontentloaded',
  });
  await p.getByText('This device may not see the roles on tower; ask the owner.').waitFor();
  await assertNoToolNames(p, 'fleet invite policy refused plain');

  // 6b. Switching to a target whose tool catalogue cannot be read (`mini`) says so instead of
  //     falling back to another machine's catalogue.
  const machineSelect = p.locator('label.field:has-text("Machine") select');
  await machineSelect.selectOption('mini');
  await p.getByText('Could not read what mini supports right now.').waitFor();
  assert.equal(
    await p.getByRole('button', { name: 'Make invite' }).count(),
    0,
    'Invite form must not fall back to another machine catalogue when target catalogue fails',
  );
  await assertNoToolNames(p, 'fleet invite target catalogue error plain');
});

fleetConnectionsTest('an unreachable node, disagreement, a refused route, and a run on all machines', async ({ p, server }) => {
  // 7. Unreachable selected node (`aoff`): keeps selected node (`tower`) shown as not answering
  //    with its last known access marked "as of <when>", never adopting answering peer (`pi`).
  await p.goto(`${server.url}/?mock=fleet,aoff#/settings/connections`, {
    waitUntil: 'domcontentloaded',
  });
  await p.locator('a.row', { hasText: 'Not answering' }).filter({ hasText: 'tower' }).click();
  await p.getByText(/, as of /i).first().waitFor();
  await p.getByText('Off', { exact: true }).waitFor();
  await assertNoToolNames(p, 'offline selected node page plain');

  // 8. Real introducer disagreement (`disagree`): plain wording in Connections, with per-reporter
  //    host/port/fingerprint detail in technical mode.
  await p.goto(`${server.url}/?mock=fleet,disagree#/settings/connections`, {
    waitUntil: 'domcontentloaded',
  });
  await p.locator('a.row', { hasText: 'Reports differ' }).filter({ hasText: 'studio' }).click();
  await p.getByText('tower and pi describe studio differently; not connecting to it directly').waitFor();
  await assertNoToolNames(p, 'fleet connections disagreement plain');
  await p.goto(`${server.url}/?mock=fleet,disagree,tech#/settings/connections/node/studio`, {
    waitUntil: 'domcontentloaded',
  });
  await p.getByText('tower and pi describe studio differently; not connecting to it directly').waitFor();
  await p.getByText(/SHA256:studioTowerKey1111/).waitFor();
  await p.getByText(/SHA256:studioPiKey2222/).waitFor();

  // 8b. Relayed machine (`nas`) with a learn rejection (`reject`): plain mode shows only one
  //     short line ("Through tower") and hides the rejection reason; Technical details reveals
  //     the learn rejection reason on that machine's page.
  await p.goto(`${server.url}/?mock=fleet,reject#/settings/connections`, {
    waitUntil: 'domcontentloaded',
  });
  await p.locator('.row', { hasText: 'nas' }).getByText('Through tower').waitFor();
  const plainRejectText = await p.locator('main.main').innerText();
  assert.ok(
    !plainRejectText.includes('name_mismatch') && !plainRejectText.includes('someones-nas'),
    `Learn rejection reason must stay hidden when Technical details is off:\n${plainRejectText}`,
  );
  await p.goto(`${server.url}/?mock=fleet,reject,tech#/settings/connections/node/nas`, {
    waitUntil: 'domcontentloaded',
  });
  await p.getByText(/Direct route skipped \(name_mismatch\): nas calls itself someones-nas\./).waitFor();

  // 9. Effectful tool run from Tools with target "all" expands to the explicit list of machine
  //    names shown in the confirmation sheet and sends that exact array (never literal "all").
  await p.goto(`${server.url}/?mock=fleet,tech#/actions/all/power.restart`, {
    waitUntil: 'domcontentloaded',
  });
  const onSelect = p.locator('#tool-target-on');
  await onSelect.waitFor();
  await onSelect.selectOption('all');
  await p.getByRole('button', { name: 'Restart tower, pi, studio' }).click();
  await p.locator('.sheet').getByText('Restart tower, pi, studio now?').waitFor();
  await p.locator('.sheet .btn.danger').click();
  await p.locator('.sheet').waitFor({ state: 'hidden' });
  const lastCall = await p.evaluate(() => window.__LEGION_MOCK_LAST_CALL__);
  assert.equal(lastCall.tool, 'power.restart');
  assert.deepEqual(lastCall.on, ['tower', 'pi', 'studio']);
});

fleetConnectionsTest('update states in About and the notice after an update', async ({ p, server }) => {
  // 10. Settings -> About -> Updates in browser door explains the browser stays as new as the server.
  await p.goto(`${server.url}/?mock=basic#/settings/about`, { waitUntil: 'domcontentloaded' });
  await p.getByText('Updates', { exact: true }).waitFor();
  await p.getByText('Always up to date').waitFor();
  await p.getByText(/browser interface is always as new as tower/i).waitFor();

  // 11. Native app mode (`update`): plain mode hides channel/sequence/key, shows Update now & notes;
  //     Technical details reveals channel, sequence, key fingerprint, and source machine.
  await p.goto(`${server.url}/?mock=multi,update#/settings/about`, { waitUntil: 'domcontentloaded' });
  await p.getByText('Version 0.2.0 is ready').waitFor();
  await p.getByRole('button', { name: 'Update now' }).waitFor();
  await p.getByText('Update automatically').waitFor();
  await p.getByText('Automatic fleet updates and faster status refresh.').waitFor();
  const plainAboutText = await p.locator('main.main').innerText();
  assert.ok(!plainAboutText.includes('SHA256:MockPreviewKey'), 'Key fingerprint must be hidden when Technical details is off');
  await assertNoToolNames(p, 'about updates plain');

  await p.goto(`${server.url}/?mock=multi,update,tech#/settings/about`, { waitUntil: 'domcontentloaded' });
  await p.getByText('preview + stable').waitFor();
  await p.getByText(/SHA256:MockPreviewKey/).waitFor();

  // 12. Linux .deb mode (`update-deb`): never offers Update now, shows exact apt-get command
  //     and verified private copy SHA-256.
  await p.goto(`${server.url}/?mock=multi,update-deb#/settings/about`, { waitUntil: 'domcontentloaded' });
  await p.getByText('Version 0.2.0 is available').waitFor();
  await p.getByText(/sudo apt-get install /).waitFor();
  await p.getByText('SHA-256').waitFor();
  await p.getByText(/^a{64}$/).waitFor();
  assert.equal(await p.getByRole('button', { name: 'Update now' }).count(), 0);

  // 12b. Failed update (`update-failed`): plain mode hides raw error detail and offers Try again;
  //      Technical details exposes raw error detail.
  await p.goto(`${server.url}/?mock=multi,update-failed#/settings/about`, { waitUntil: 'domcontentloaded' });
  await p.getByText('Version 0.2.0 did not finish installing.').waitFor();
  await p.getByRole('button', { name: 'Try again' }).waitFor();
  assert.ok(
    !(await p.locator('main.main').innerText()).includes('INSTALL_FAILED_VERIFICATION_FAILURE'),
    'Raw installer error must stay hidden outside Technical details',
  );
  await p.goto(`${server.url}/?mock=multi,update-failed,tech#/settings/about`, { waitUntil: 'domcontentloaded' });
  await p.getByText('INSTALL_FAILED_VERIFICATION_FAILURE').waitFor();

  // 12c. Metered pause (`update-metered`) and sequence-0 build (`update-seq0`).
  await p.goto(`${server.url}/?mock=multi,update-metered#/settings/about`, { waitUntil: 'domcontentloaded' });
  await p.getByText(/metered connection/i).waitFor();
  await p.getByRole('button', { name: 'Update now' }).waitFor();

  await p.goto(`${server.url}/?mock=multi,update-seq0,tech#/settings/about`, { waitUntil: 'domcontentloaded' });
  await p.getByText('Updates disabled in this build').waitFor();
  await p.getByText('0 (updates disabled)').waitFor();

  // 13. Quiet unbordered one-time "Updated to 0.2.0 · What is new" notice on first screen, sheet, and dismiss.
  await p.goto(`${server.url}/?mock=multi,updated#/machines`, { waitUntil: 'domcontentloaded' });
  const updateRow = p.locator('.update-note');
  await updateRow.waitFor();
  assert.equal(await updateRow.locator('.btn').count(), 0, 'Post-update row must not contain bordered buttons');
  assert.equal(await p.locator('nav.nav a').count(), 3, 'The bottom bar keeps its places beside the update notice');
  await maybeShot(p, 'mock-phone-dark-updated');
  await updateRow.locator('.update-note-link').click();
  await p.locator('.sheet').getByText('What is new in 0.2.0').waitFor();
  await p.locator('.sheet').getByText('Automatic fleet updates and faster status refresh.').waitFor();
  await p.locator('.sheet').getByRole('button', { name: 'Done' }).click();
  await p.locator('.update-note').waitFor({ state: 'hidden' });
});

browserTest(
  'content URLs isolate HTML and SVG from the interface origin and allow <video> seeking',
  { timeout: 120_000 },
  async (_t, tracker) => {
    assert.ok(fs.existsSync(LEGION_BIN), `Release binary not found at ${LEGION_BIN}`);
    const sampleVideo = path.join(TEST_DIR, 'fixtures', 'sample.webm');
    assert.ok(fs.existsSync(sampleVideo), `Sample video fixture not found at ${sampleVideo}`);

    const root = makeWorkRoot();
    const fleet = setupFleet(root);
    const docsDir = path.join(fleet.towerUser, 'docs');

    // Craft adversarial HTML and SVG files that try to read localStorage (token), mutate storage,
    // access window.parent, and postMessage back to the interface origin.
    fs.writeFileSync(
      path.join(docsDir, 'xss.html'),
      [
        '<!doctype html>',
        '<html><body><script>',
        'window.__xss = true;',
        'try { localStorage.setItem("pwn_html", localStorage.getItem("legion.token") || "ran"); } catch (e) {}',
        'try { window.parent.postMessage({ pwn: "html", token: localStorage.getItem("legion.token") }, "*"); } catch (e) {}',
        'try { window.parent.__pwned_html = true; } catch (e) {}',
        '</script><p>malicious html</p></body></html>',
      ].join('\n'),
    );
    fs.writeFileSync(
      path.join(docsDir, 'xss.svg'),
      [
        '<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" onload="window.__xss=true;try{localStorage.setItem(\'pwn_svg\',\'1\')}catch(e){}try{window.parent.__pwned_svg=true}catch(e){}try{window.parent.postMessage({pwn:\'svg\'},\'*\')}catch(e){}">',
        '<rect width="64" height="64" fill="#16a34a"/>',
        '<script>window.__xss=true;try{localStorage.setItem("pwn_svg_script",localStorage.getItem("legion.token")||"ran")}catch(e){}try{window.parent.__pwned_svg=true}catch(e){}try{window.parent.postMessage({pwn:"svg-script"},"*")}catch(e){}</script>',
        '</svg>',
      ].join('\n'),
    );
    fs.writeFileSync(
      path.join(docsDir, 'doc.pdf'),
      '%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n%%EOF\n',
    );
    fs.copyFileSync(sampleVideo, path.join(docsDir, 'sample.webm'));

    const server = await startServer(fleet.towerHome, fleet.towerUser);
    tracker.setServerStderr(server.getStderr);
    const browser = await launchBrowser();

    const uiConsoleErrors = [];
    const uiPageErrors = [];

    try {
      const ctx = await browser.newContext({
        viewport: { width: 1100, height: 720 },
        colorScheme: 'dark',
      });

      // 1. Connect the real Legion interface page so localStorage holds the live bearer token.
      tracker.setStep('connect UI and mint content URLs');
      const uiPage = tracker.attach(await ctx.newPage(), {
        label: 'content-ui',
        collectConsole: uiConsoleErrors,
        collectPage: uiPageErrors,
      });

      await uiPage.goto(`${server.url}/#token=${encodeURIComponent(fleet.token)}`, {
        waitUntil: 'domcontentloaded',
      });
      await uiPage.locator('.split-left .split-label-text', { hasText: /^2 on$/ }).waitFor();
      const storedToken = await uiPage.evaluate(() => localStorage.getItem('legion.token'));
      assert.equal(storedToken, fleet.token, 'expected live token in interface localStorage');

      // Mint content URLs through the UI's own createHttpLink().contentUrl helper.
      const urls = await uiPage.evaluate(async () => {
        const { createHttpLink } = await import('/link/http.js');
        const link = createHttpLink();
        const [html, svg, pdf, video] = await Promise.all([
          link.contentUrl({ path: '~/docs/xss.html' }),
          link.contentUrl({ path: '~/docs/xss.svg' }),
          link.contentUrl({ path: '~/docs/doc.pdf' }),
          link.contentUrl({ path: '~/docs/sample.webm' }),
        ]);
        return { html, svg, pdf, video };
      });
      assert.match(urls.html.url, /^\/v1\/content\/[^/]+\/xss\.html$/);
      assert.match(urls.svg.url, /^\/v1\/content\/[^/]+\/xss\.svg$/);
      assert.match(urls.pdf.url, /^\/v1\/content\/[^/]+\/doc\.pdf$/);
      assert.match(urls.video.url, /^\/v1\/content\/[^/]+\/sample\.webm$/);

      // 2. Verify <video> seeking and <img> loading directly on the real Legion UI page
      //    (proving the UI CSP's `img-src 'self'` and `media-src 'self'` allow them with zero errors).
      tracker.setStep('verify SVG img load and WebM video seek under UI CSP');
      const rangeStatuses = [];
      uiPage.on('response', (res) => {
        if (res.url().endsWith('/sample.webm')) {
          rangeStatuses.push(res.status());
        }
      });

      const mediaResult = await uiPage.evaluate(async ({ videoUrl, svgUrl }) => {
        const img = document.createElement('img');
        const imgLoaded = new Promise((resolve, reject) => {
          const timer = setTimeout(
            () => reject(new Error(`timed out waiting for SVG img load (complete=${img.complete}, w=${img.naturalWidth})`)),
            15_000,
          );
          img.addEventListener(
            'load',
            () => {
              clearTimeout(timer);
              resolve();
            },
            { once: true },
          );
          img.addEventListener(
            'error',
            () => {
              clearTimeout(timer);
              reject(new Error('SVG img failed to load'));
            },
            { once: true },
          );
        });
        img.src = svgUrl;
        document.body.appendChild(img);
        if (!(img.complete && img.naturalWidth > 0)) {
          await imgLoaded;
        }

        const video = document.createElement('video');
        video.muted = true;
        video.preload = 'auto';
        const videoReady = new Promise((resolve, reject) => {
          const timer = setTimeout(
            () => reject(new Error(`timed out waiting for loadeddata (readyState=${video.readyState}, networkState=${video.networkState})`)),
            15_000,
          );
          const onReady = () => {
            if (video.readyState >= 2) {
              clearTimeout(timer);
              video.removeEventListener('loadeddata', onReady);
              video.removeEventListener('canplay', onReady);
              resolve();
            }
          };
          video.addEventListener('loadeddata', onReady);
          video.addEventListener('canplay', onReady);
          video.addEventListener(
            'error',
            () => {
              clearTimeout(timer);
              reject(new Error(`video error code=${video.error?.code}`));
            },
            { once: true },
          );
        });
        video.src = videoUrl;
        document.body.appendChild(video);
        if (video.readyState < 2) {
          await videoReady;
        }

        const initialDuration = video.duration;
        const initialWidth = video.videoWidth;
        const initialHeight = video.videoHeight;

        const seekDone = new Promise((resolve, reject) => {
          const timer = setTimeout(
            () => reject(new Error(`timed out waiting for seeked (currentTime=${video.currentTime}, readyState=${video.readyState})`)),
            15_000,
          );
          video.addEventListener(
            'seeked',
            () => {
              clearTimeout(timer);
              resolve();
            },
            { once: true },
          );
          video.addEventListener(
            'error',
            () => {
              clearTimeout(timer);
              reject(new Error(`video seek error code=${video.error?.code}`));
            },
            { once: true },
          );
        });
        video.currentTime = 1.5;
        await seekDone;

        return {
          imgLoaded: img.complete && img.naturalWidth > 0,
          duration: initialDuration,
          width: initialWidth,
          height: initialHeight,
          currentTime: video.currentTime,
          hasError: video.error !== null,
        };
      }, { videoUrl: urls.video.url, svgUrl: urls.svg.url });

      assert.equal(mediaResult.imgLoaded, true, 'expected SVG <img> to load under UI CSP');
      assert.ok(mediaResult.duration > 2.0, `expected >2s video duration, got ${mediaResult.duration}`);
      assert.equal(mediaResult.width, 64);
      assert.equal(mediaResult.height, 64);
      assert.ok(
        mediaResult.currentTime >= 1.2 && mediaResult.currentTime <= 2.0,
        `expected seeked currentTime near 1.5, got ${mediaResult.currentTime}`,
      );
      assert.equal(mediaResult.hasError, false);
      assert.ok(
        rangeStatuses.includes(206),
        `expected at least one 206 Partial Content response for WebM video, got ${JSON.stringify(rangeStatuses)}`,
      );

      assert.deepEqual(uiPageErrors, [], `UI page errors during media test: ${uiPageErrors.join('\n')}`);
      assert.deepEqual(uiConsoleErrors, [], `UI console/CSP errors during media test: ${uiConsoleErrors.join('\n')}`);

      // 3. Top-level navigation to .html and .svg content URLs: neither may run script or reach
      //    the interface's origin, storage, or token; PDF is always forced to download as
      //    application/octet-stream with the same sandbox + frame-ancestors 'none' CSP.
      const expectedCsp = "sandbox; default-src 'none'; frame-ancestors 'none'";
      for (const [kind, relUrl, expectedType] of [
        ['html', urls.html.url, 'text/plain; charset=utf-8'],
        ['svg', urls.svg.url, 'image/svg+xml'],
      ]) {
        tracker.setStep(`top-level sandbox check for ${kind}`);
        const navPage = tracker.attach(await ctx.newPage(), { label: `nav-${kind}` });
        const resp = await navPage.goto(`${server.url}${relUrl}`, { waitUntil: 'load' });
        assert.equal(resp.status(), 200, `${kind} navigation status`);
        assert.equal(resp.headers()['content-type'], expectedType, `${kind} content-type`);
        assert.equal(
          resp.headers()['content-security-policy'],
          expectedCsp,
          `${kind} CSP must sandbox, forbid script, and forbid framing`,
        );
        assert.equal(resp.headers()['x-content-type-options'], 'nosniff');

        const probe = await navPage.evaluate(() => {
          let storageBlocked = false;
          let leakedToken = null;
          try {
            leakedToken = localStorage.getItem('legion.token');
          } catch {
            storageBlocked = true;
          }
          return {
            origin: window.origin,
            xssFlag: Boolean(window.__xss),
            storageBlocked,
            leakedToken,
          };
        });
        assert.equal(probe.origin, 'null', `${kind} navigation must have opaque sandbox origin`);
        assert.equal(probe.xssFlag, false, `${kind} navigation must not execute script`);
        assert.equal(probe.storageBlocked, true, `${kind} navigation must be denied localStorage`);
        assert.equal(probe.leakedToken, null, `${kind} navigation must never read token`);
        await navPage.close();
      }

      // PDF is never served inline: octet-stream + attachment + unconditional sandbox CSP.
      tracker.setStep('verify PDF attachment headers');
      const pdfHeaders = await uiPage.evaluate(async (pdfUrl) => {
        const res = await fetch(pdfUrl);
        return {
          status: res.status,
          contentType: res.headers.get('content-type'),
          disposition: res.headers.get('content-disposition'),
          csp: res.headers.get('content-security-policy'),
          corp: res.headers.get('cross-origin-resource-policy'),
        };
      }, urls.pdf.url);
      assert.equal(pdfHeaders.status, 200);
      assert.equal(pdfHeaders.contentType, 'application/octet-stream');
      assert.equal(pdfHeaders.disposition, 'attachment; filename="doc.pdf"');
      assert.equal(pdfHeaders.csp, expectedCsp);
      assert.equal(pdfHeaders.corp, 'same-origin');

      // 4. Inside <iframe>, <object>, and <embed> on a same-origin host page (sharing the
      //    interface's origin and token): frame-ancestors 'none' + sandbox CSP prevent framing
      //    or script execution in every embedding vector.
      tracker.setStep('verify iframe/object/embed isolation');
      const hostPage = tracker.attach(await ctx.newPage(), { label: 'embed-host' });
      await hostPage.route(`${server.url}/__test-iframe-host`, async (route) => {
        await route.fulfill({
          status: 200,
          contentType: 'text/html; charset=utf-8',
          body: [
            '<!doctype html><html><body>',
            '<script>window.__messages = []; window.addEventListener("message", (e) => window.__messages.push(e.data));</script>',
            `<iframe id="f-html" src="${urls.html.url}"></iframe>`,
            `<iframe id="f-svg" src="${urls.svg.url}"></iframe>`,
            `<object id="o-svg" data="${urls.svg.url}" type="image/svg+xml"></object>`,
            `<embed id="e-svg" src="${urls.svg.url}" type="image/svg+xml">`,
            '</body></html>',
          ].join('\n'),
        });
      });

      const embedResponses = new Map();
      hostPage.on('response', (res) => {
        if (res.url().includes('/v1/content/')) {
          const key = new URL(res.url()).pathname;
          embedResponses.set(key, (embedResponses.get(key) || 0) + 1);
        }
      });

      await hostPage.goto(`${server.url}/__test-iframe-host`, { waitUntil: 'load' });
      await tracker.waitForCondition(
        'iframe/object/embed fetches for HTML and SVG content URLs',
        () => (embedResponses.get(urls.html.url) || 0) >= 1 && (embedResponses.get(urls.svg.url) || 0) >= 1,
        { page: hostPage },
      );
      await waitForLayoutSettled(hostPage, 2);

      assert.ok((embedResponses.get(urls.html.url) || 0) >= 1, 'HTML iframe must actually fetch from legion serve');
      assert.ok((embedResponses.get(urls.svg.url) || 0) >= 1, 'SVG embeds must actually fetch from legion serve');

    const embedCheck = await hostPage.evaluate(() => {
      const checkIsolated = (id) => {
        const el = document.getElementById(id);
        let domBlocked = false;
        try {
          const doc = el.contentDocument;
          // frame-ancestors 'none' or opaque sandbox leaves contentDocument null or empty error doc.
          domBlocked =
            doc === null ||
            doc.URL === 'about:blank' ||
            doc.URL === 'chrome-error://chromewebdata/' ||
            !doc.body ||
            doc.body.innerText === '';
        } catch {
          domBlocked = true;
        }
        return domBlocked;
      };
      return {
        htmlIsolated: checkIsolated('f-html'),
        svgFrameIsolated: checkIsolated('f-svg'),
        svgObjectIsolated: checkIsolated('o-svg'),
        pwnHtmlProp: Boolean(window.__pwned_html),
        pwnSvgProp: Boolean(window.__pwned_svg),
        messages: window.__messages,
        storageKeys: Object.keys(localStorage),
      };
    });

    assert.equal(embedCheck.htmlIsolated, true, 'HTML iframe must be isolated/blocked from parent origin');
    assert.equal(embedCheck.svgFrameIsolated, true, 'SVG iframe must be isolated/blocked from parent origin');
    assert.equal(embedCheck.svgObjectIsolated, true, 'SVG <object> must be isolated/blocked from parent origin');
    assert.equal(embedCheck.pwnHtmlProp, false, 'HTML iframe must not mutate parent');
    assert.equal(embedCheck.pwnSvgProp, false, 'SVG iframe/object/embed must not mutate parent');
    assert.deepEqual(embedCheck.messages, [], 'Embedded content must not run script or postMessage');
    assert.ok(!embedCheck.storageKeys.includes('pwn_html'), 'HTML must not write localStorage');
    assert.ok(!embedCheck.storageKeys.includes('pwn_svg'), 'SVG onload must not write localStorage');
    assert.ok(!embedCheck.storageKeys.includes('pwn_svg_script'), 'SVG script must not write localStorage');

    await hostPage.close();
    await ctx.close();
  } finally {
    await browser.close();
    await server.stop();
    fs.rmSync(root, { recursive: true, force: true });
  }
});

browserTest(
  'real Files tab opens pictures and plays/seeks video on local and remote nodes, with graceful older-node fallback',
  { timeout: 120_000 },
  async (_t, tracker) => {
    assert.ok(fs.existsSync(LEGION_BIN), `Release binary not found at ${LEGION_BIN}`);
  const root = makeWorkRoot();
  const towerHome = path.join(root, 'tower-legion');
  const towerUser = path.join(root, 'tower-user');
  const piHome = path.join(root, 'pi-legion');
  const piUser = path.join(root, 'pi-user');
  const legacyHome = path.join(root, 'legacy-legion');
  const legacyUser = path.join(root, 'legacy-user');

  const samplePng = fs.readFileSync(path.join(REPO_ROOT, 'apps', 'ui', 'icons', 'icon-512.png'));
  const sampleWebm = fs.readFileSync(path.join(TEST_DIR, 'fixtures', 'sample.webm'));

  for (const [home, user] of [
    [towerHome, towerUser],
    [piHome, piUser],
    [legacyHome, legacyUser],
  ]) {
    fs.mkdirSync(path.join(home, 'config'), { recursive: true });
    fs.mkdirSync(path.join(home, 'state'), { recursive: true });
    const mediaDir = path.join(user, 'media');
    fs.mkdirSync(mediaDir, { recursive: true });
    fs.writeFileSync(path.join(mediaDir, 'icon.png'), samplePng);
    fs.writeFileSync(path.join(mediaDir, 'sample.webm'), sampleWebm);
  }

  const policy = [
    'default = "owner"',
    '',
    '[principals.ui]',
    'role = "observer"',
    '',
    '[roles.observer]',
    'allow = ["effect:read"]',
    '',
  ].join('\n');

  for (const [name, home] of [
    ['tower', towerHome],
    ['pi', piHome],
    ['legacy', legacyHome],
  ]) {
    fs.writeFileSync(path.join(home, 'config', 'node.toml'), `name = "${name}"\nsystem = "linux"\n`);
    fs.writeFileSync(path.join(home, 'config', 'policy.toml'), policy);
  }

  const piCmd = [process.execPath, path.join(TEST_DIR, 'rpc-helper.mjs'), LEGION_BIN, piHome, piUser, 'rpc'];
  const legacyCmd = [
    process.execPath,
    path.join(TEST_DIR, 'legacy-node-helper.mjs'),
    LEGION_BIN,
    legacyHome,
    legacyUser,
    'rpc',
  ];
  fs.writeFileSync(
    path.join(towerHome, 'config', 'fleet.toml'),
    [
      '[machines.tower]',
      'ssh = "tower.example"',
      '',
      '[machines.pi]',
      `command = ${JSON.stringify(piCmd)}`,
      '',
      '[machines.legacy]',
      `command = ${JSON.stringify(legacyCmd)}`,
      '',
    ].join('\n'),
  );

  const tokenOut = JSON.parse(
    runLegion(['token.add', 'name=ui', 'principal=ui', '--json'], towerHome, towerUser),
  );
  const server = await startServer(towerHome, towerUser);
  tracker.setServerStderr(server.getStderr);
  const browser = await launchBrowser();

  try {
    const ctx = await browser.newContext({ viewport: { width: 390, height: 844 }, colorScheme: 'dark' });
    const consoleErrors = [];
    const pageErrors = [];
    const page = tracker.attach(await ctx.newPage(), {
      label: 'real-files-media',
      collectConsole: consoleErrors,
      collectPage: pageErrors,
    });
    const contentPostsByMachine = new Map();
    const contentGetStatuses = [];

    page.on('request', (req) => {
      if (req.method() === 'POST' && new URL(req.url()).pathname === '/v1/content') {
        try {
          const parsed = JSON.parse(req.postData() || '{}');
          const m = parsed.on || 'tower';
          contentPostsByMachine.set(m, (contentPostsByMachine.get(m) || 0) + 1);
        } catch {
          // Ignore parse issues.
        }
      }
    });
    page.on('response', (res) => {
      if (res.request().method() === 'GET' && new URL(res.url()).pathname.startsWith('/v1/content/')) {
        contentGetStatuses.push(res.status());
      }
    });

    // Connect to the real UI (no ?mock) with a real bearer token.
    await page.goto(`${server.url}/#token=${encodeURIComponent(tokenOut.token)}`, {
      waitUntil: 'domcontentloaded',
    });
    await page.getByText('3 are on').waitFor({ timeout: 15_000 });

    const entryLocator = (name) =>
      page.locator(`a.cell[aria-label="${name}"]`).or(page.locator('a.row', { hasText: name }));

    async function openMachineMedia(machine) {
      await page.locator('nav.nav a', { hasText: 'Files' }).click();
      await page.locator('header.top h1', { hasText: 'Files' }).waitFor();
      await page.locator('.list a.row', { hasText: machine }).first().click();
      await entryLocator('media').waitFor({ timeout: 10_000 });
      await entryLocator('media').click();
      await entryLocator('icon.png').waitFor({ timeout: 10_000 });
    }

    async function verifyPictureAndVideo(machine) {
      contentGetStatuses.length = 0;
      await openMachineMedia(machine);

      // Picture opens through real /v1/content and decodes cleanly.
      tracker.setStep(`${machine}: open icon.png`);
      await entryLocator('icon.png').click();
      const img = page.locator('.viewer img.viewer-img[src]');
      const imgInfo = await waitForImageLoaded(img, `${machine} icon.png`, { tracker });
      assert.ok(imgInfo.src.startsWith('/v1/content/'), `${machine}: expected /v1/content img src, got ${imgInfo.src}`);
      assert.equal(imgInfo.width, 512, `${machine}: expected 512px PNG width`);
      assert.equal(imgInfo.height, 512, `${machine}: expected 512px PNG height`);
      await page.locator('.viewer-top button[aria-label="Close"]').click();
      await page.locator('.viewer').waitFor({ state: 'hidden' });

      // Video opens through real /v1/content, decodes VP8 WebM, and seeks cleanly with 206 ranges.
      tracker.setStep(`${machine}: open and seek sample.webm`);
      await entryLocator('sample.webm').click();
      const video = page.locator('.viewer video.viewer-video[src]');
      await tracker.waitForLocator(video, `${machine} sample.webm video[src]`);
      await waitForMediaReady(video, `${machine} sample.webm loadeddata`, {
        tracker,
        minReadyState: 2,
        forceAutoPreload: true,
      });
      await video.evaluate(async (el) => {
        el.muted = true;
        try {
          await el.play();
          el.pause();
        } catch {
          // Headless autoplay policy may still allow seeking without play.
        }
      });
      const videoCheck = await seekAndWait(video, 1.5, `${machine} sample.webm seek to 1.5s`, { tracker });
      assert.ok(videoCheck.src.startsWith('/v1/content/'), `${machine}: expected /v1/content video src`);
      assert.ok(videoCheck.readyState >= 2, `${machine}: expected readyState >= 2, got ${videoCheck.readyState}`);
      assert.ok(videoCheck.duration > 2.0, `${machine}: expected duration > 2s, got ${videoCheck.duration}`);
      assert.equal(videoCheck.width, 64, `${machine}: videoWidth`);
      assert.equal(videoCheck.height, 64, `${machine}: videoHeight`);
      assert.ok(
        videoCheck.currentTime >= 1.2 && videoCheck.currentTime <= 2.0,
        `${machine}: seeked currentTime ${videoCheck.currentTime}`,
      );
      assert.equal(videoCheck.hasError, false, `${machine}: video error`);
      assert.ok(
        contentGetStatuses.includes(206),
        `${machine}: expected 206 Partial Content for video range requests, got ${JSON.stringify(contentGetStatuses)}`,
      );
      await page.locator('.viewer-top button[aria-label="Close"]').click();
      await page.locator('.viewer').waitFor({ state: 'hidden' });
    }

    // 1. Door's own machine (tower) and second remote node (pi).
    await verifyPictureAndVideo('tower');
    await verifyPictureAndVideo('pi');

    // 2. Older node (legacy): POST /v1/content fails once (501 unsupported) and is remembered for
    //    the session; pictures fall back to the machine-made fs.thumb preview without Download,
    //    while video shows the plain unavailable message without retrying POST /v1/content.
    tracker.setStep('legacy older-node fallback');
    await openMachineMedia('legacy');
    await entryLocator('icon.png').click();
    const legacyImg = page.locator('.viewer img.viewer-img[src]');
    const legacyImgInfo = await waitForImageLoaded(legacyImg, 'legacy fs.thumb fallback icon.png', { tracker });
    assert.ok(
      legacyImgInfo.src.startsWith('data:image/'),
      `legacy: expected data:image/ fs.thumb fallback preview, got ${legacyImgInfo.src.slice(0, 40)}`,
    );
    assert.equal(legacyImgInfo.width, 512, 'legacy: expected 512px preview width');
    assert.equal(legacyImgInfo.height, 512, 'legacy: expected 512px preview height');
    assert.equal(await page.locator('.viewer button', { hasText: 'Download' }).count(), 0);
    assert.equal(contentPostsByMachine.get('legacy') || 0, 1, 'expected exactly one POST /v1/content probe for legacy');
    await page.locator('.viewer-top button[aria-label="Close"]').click();
    await page.locator('.viewer').waitFor({ state: 'hidden' });

    await entryLocator('sample.webm').click();
    await tracker.waitForLocator(
      page.locator('.viewer .said', { hasText: "Legion on legacy needs an update to play video here." }),
      'legacy unsupported video message',
    );
    assert.equal(await page.locator('.viewer video.viewer-video').count(), 0);
    assert.equal(
      contentPostsByMachine.get('legacy') || 0,
      1,
      'legacy unsupported state must be remembered for the session without retrying POST /v1/content',
    );
    await page.locator('.viewer-top button[aria-label="Close"]').click();
    await page.locator('.viewer').waitFor({ state: 'hidden' });

    // 3. Supported remote machine still opens pictures after legacy was remembered unsupported.
    tracker.setStep('pi picture still works after legacy fallback');
    await openMachineMedia('pi');
    await entryLocator('icon.png').click();
    const piAfterLegacy = await waitForImageLoaded(page.locator('.viewer img.viewer-img[src]'), 'pi icon.png after legacy', {
      tracker,
    });
    assert.equal(piAfterLegacy.width, 512);
    await page.locator('.viewer-top button[aria-label="Close"]').click();
    await page.locator('.viewer').waitFor({ state: 'hidden' });

    // Only the single expected 501 network log from probing the older legacy node is allowed.
    const unexpectedConsole = consoleErrors.filter(
      (msg) => !msg.includes('status of 501'),
    );
    assert.deepEqual(unexpectedConsole, [], `Unexpected console/CSP errors: ${unexpectedConsole.join('\n')}`);
    assert.deepEqual(pageErrors, [], `Unexpected page errors: ${pageErrors.join('\n')}`);

    await ctx.close();
  } finally {
    await browser.close();
    await server.stop();
    fs.rmSync(root, { recursive: true, force: true });
  }
});

function ebmlReadVint(buf, off, keepMarker) {
  const first = buf[off];
  let len = 1;
  while (len <= 8 && !(first & (0x80 >> (len - 1)))) len += 1;
  let val = keepMarker ? first : first & ((0x80 >> (len - 1)) - 1);
  for (let i = 1; i < len; i += 1) val = val * 256 + buf[off + i];
  return { val, len };
}

function ebmlSize8(n) {
  const out = Buffer.alloc(8);
  out.writeBigUInt64BE(BigInt(n) | 0x0100000000000000n);
  return out;
}

function ebmlUint(n) {
  if (n === 0) return Buffer.from([0]);
  const bytes = [];
  let v = BigInt(n);
  while (v > 0n) {
    bytes.unshift(Number(v & 0xffn));
    v >>= 8n;
  }
  return Buffer.from(bytes);
}

function ebmlElem(idBytes, payload) {
  const id = Buffer.from(idBytes);
  const len = payload.length;
  let sizeBuf;
  if (len < 0x7f) {
    sizeBuf = Buffer.from([0x80 | len]);
  } else if (len < 0x3fff) {
    sizeBuf = Buffer.from([0x40 | (len >> 8), len & 0xff]);
  } else {
    sizeBuf = ebmlSize8(len);
  }
  return Buffer.concat([id, sizeBuf, payload]);
}

// Re-muxes `sample.webm` into a 60-second seekable WebM with 1 MiB Matroska Void gaps between
// 1-second clusters and fresh SeekHead/Cues (~60 MiB total). Chromium buffers only the first ~11s
// and must send real HTTP Range GETs for later clusters, exercising true 404 recovery on ticket
// expiry and door restart.
function buildLongWebm(sampleBuf, repeatCount = 20, voidBytesPerGap = 1024 * 1024) {
  const ebmlId = ebmlReadVint(sampleBuf, 0, true);
  const ebmlSz = ebmlReadVint(sampleBuf, ebmlId.len, false);
  const ebmlEnd = ebmlId.len + ebmlSz.len + ebmlSz.val;
  const ebmlHeader = sampleBuf.subarray(0, ebmlEnd);

  const segId = ebmlReadVint(sampleBuf, ebmlEnd, true);
  const segSz = ebmlReadVint(sampleBuf, ebmlEnd + segId.len, false);
  let pos = ebmlEnd + segId.len + segSz.len;
  const segEnd = Math.min(sampleBuf.length, pos + segSz.val);

  let tracks = null;
  const baseClusters = [];

  while (pos < segEnd) {
    const id = ebmlReadVint(sampleBuf, pos, true);
    const sz = ebmlReadVint(sampleBuf, pos + id.len, false);
    const elemEnd = pos + id.len + sz.len + sz.val;
    const raw = sampleBuf.subarray(pos, elemEnd);
    if (id.val === 0x1654ae6b) tracks = Buffer.from(raw);
    else if (id.val === 0x1f43b675) {
      const inner = sampleBuf.subarray(pos + id.len + sz.len, elemEnd);
      const tcId = ebmlReadVint(inner, 0, true);
      const tcSz = ebmlReadVint(inner, tcId.len, false);
      baseClusters.push(inner.subarray(tcId.len + tcSz.len + tcSz.val));
    }
    pos = elemEnd;
  }
  assert.ok(tracks && baseClusters.length >= 2, 'expected Tracks and >=2 Clusters in sample.webm');

  const totalSec = baseClusters.length * repeatCount;
  const durBuf = Buffer.alloc(8);
  durBuf.writeDoubleBE(totalSec * 1000);
  const info = ebmlElem(
    [0x15, 0x49, 0xa9, 0x66],
    Buffer.concat([
      ebmlElem([0x2a, 0xd7, 0xb1], ebmlUint(1_000_000)),
      ebmlElem([0x44, 0x89], durBuf),
    ]),
  );

  const voidElem = Buffer.concat([
    Buffer.from([0xec]),
    ebmlSize8(voidBytesPerGap),
    Buffer.alloc(voidBytesPerGap),
  ]);

  const makeSeekEntry = (targetIdBytes, offset) =>
    ebmlElem(
      [0x4d, 0xbb],
      Buffer.concat([
        ebmlElem([0x53, 0xab], Buffer.from(targetIdBytes)),
        ebmlElem([0x53, 0xac], ebmlUint(offset)),
      ]),
    );

  // Reserve a fixed-size SeekHead + Void header block (128 bytes) so offsets stay deterministic.
  const SEEK_BLOCK_BYTES = 128;
  const infoOff = SEEK_BLOCK_BYTES;
  const tracksOff = infoOff + info.length;
  let cursor = tracksOff + tracks.length;

  const clusterPositions = [];
  const bodyParts = [];
  for (let i = 0; i < totalSec; i += 1) {
    const timecode = i * 1000;
    const rest = baseClusters[i % baseClusters.length];
    const cluster = ebmlElem(
      [0x1f, 0x43, 0xb6, 0x75],
      Buffer.concat([ebmlElem([0xe7], ebmlUint(timecode)), rest]),
    );
    clusterPositions.push({ timecode, offset: cursor });
    bodyParts.push(cluster);
    cursor += cluster.length;
    if (i + 1 < totalSec) {
      bodyParts.push(voidElem);
      cursor += voidElem.length;
    }
  }

  const cuesOff = cursor;
  const cuePoints = clusterPositions.map(({ timecode, offset }) =>
    ebmlElem(
      [0xbb],
      Buffer.concat([
        ebmlElem([0xb3], ebmlUint(timecode)),
        ebmlElem(
          [0xb7],
          Buffer.concat([
            ebmlElem([0xf7], Buffer.from([1])),
            ebmlElem([0xf1], ebmlUint(offset)),
          ]),
        ),
      ]),
    ),
  );
  const cues = ebmlElem([0x1c, 0x53, 0xbb, 0x6b], Buffer.concat(cuePoints));
  cursor += cues.length;

  const seekHead = ebmlElem(
    [0x11, 0x4d, 0x9b, 0x74],
    Buffer.concat([
      makeSeekEntry([0x15, 0x49, 0xa9, 0x66], infoOff),
      makeSeekEntry([0x16, 0x54, 0xae, 0x6b], tracksOff),
      makeSeekEntry([0x1c, 0x53, 0xbb, 0x6b], cuesOff),
    ]),
  );
  assert.ok(seekHead.length + 2 <= SEEK_BLOCK_BYTES, `SeekHead too large: ${seekHead.length}`);
  const padLen = SEEK_BLOCK_BYTES - seekHead.length - 2;
  const seekPad = Buffer.concat([Buffer.from([0xec, 0x80 | padLen]), Buffer.alloc(padLen)]);

  const segHeader = Buffer.concat([Buffer.from([0x18, 0x53, 0x80, 0x67]), ebmlSize8(cursor)]);
  return Buffer.concat([ebmlHeader, segHeader, seekHead, seekPad, info, tracks, ...bodyParts, cues]);
}

/** One way a video in the viewer loses its address, against its own `legion serve`. */
function videoRecoveryTest(name, envExtra, run) {
  browserTest(`Files viewer video: ${name}`, { timeout: 180_000 }, async (_t, tracker) => {
    assert.ok(fs.existsSync(LEGION_BIN), `Release binary not found at ${LEGION_BIN}`);
    const sampleWebm = fs.readFileSync(path.join(TEST_DIR, 'fixtures', 'sample.webm'));
    const samplePng = fs.readFileSync(path.join(REPO_ROOT, 'apps', 'ui', 'icons', 'icon-512.png'));
    const paddedWebm = buildLongWebm(sampleWebm, 20, 1024 * 1024);

    const root = makeWorkRoot();
    const fleet = setupFleet(root);
    const mediaDir = path.join(fleet.towerUser, 'media');
    fs.mkdirSync(mediaDir, { recursive: true });
    fs.writeFileSync(path.join(mediaDir, 'padded.webm'), paddedWebm);
    fs.writeFileSync(path.join(mediaDir, 'sample.webm'), sampleWebm);
    fs.writeFileSync(path.join(mediaDir, 'icon.png'), samplePng);
    fs.writeFileSync(path.join(mediaDir, 'broken.webm'), Buffer.alloc(4096, 0x5a));

    let server = await startServer(fleet.towerHome, fleet.towerUser, { envExtra });
    tracker.setServerStderr(() => server?.getStderr?.());
    // The page keeps its address, so the door comes back on the same port.
    async function restartDoor() {
      const listen = `127.0.0.1:${new URL(server.url).port}`;
      await server.stop();
      server = await startServer(fleet.towerHome, fleet.towerUser, { listen });
    }
    const browser = await launchBrowser({ autoplay: true });

    try {
      const ctx = await browser.newContext({ viewport: { width: 390, height: 844 }, colorScheme: 'dark' });
      const pageErrors = [];
      const page = tracker.attach(await ctx.newPage(), {
        label: 'video-recovery',
        collectPage: pageErrors,
      });

      const contentPosts = [];
      const contentGetStatuses = [];
      page.on('request', (req) => {
        if (req.method() === 'POST' && new URL(req.url()).pathname === '/v1/content') {
          try {
            contentPosts.push(JSON.parse(req.postData() || '{}'));
          } catch {
            contentPosts.push({});
          }
        }
      });
      page.on('response', (res) => {
        const p = new URL(res.url()).pathname;
        if (res.request().method() === 'GET' && p.startsWith('/v1/content/')) {
          contentGetStatuses.push({ path: p, status: res.status() });
        }
      });

      tracker.setStep('connect for video recovery test');
      await page.goto(`${server.url}/#token=${encodeURIComponent(fleet.token)}`, {
        waitUntil: 'domcontentloaded',
      });
      await page.getByText('2 are on').waitFor();

      const viewerHashFor = (fileName) =>
        `#/files/tower/~/media?view=${encodeURIComponent(`~/media/${fileName}`)}`;
      const paddedHash = `${server.url}/${viewerHashFor('padded.webm')}`;

      // Helper: open a padded WebM file, wait for src + loadeddata, play until >=0.4s, pause, and
      // optionally record recovery audit timestamps. Every wait is bounded with media diagnostics.
      async function openPlayAndPause(targetHash = paddedHash, label = 'padded.webm', { audit = true } = {}) {
        tracker.setStep(`${label}: open, play to 0.4s, and pause`);
        await page.goto(targetHash, { waitUntil: 'domcontentloaded' });
        const video = page.locator('.viewer video.viewer-video[src]');
        await tracker.waitForLocator(video, `${label} video[src]`);
        const state = await playAndWaitForTime(video, 0.4, `${label} initial playback to 0.4s`, {
          tracker,
          timeoutMs: 20_000,
          pauseAfter: true,
          recordRecoveryAudit: audit,
        });
        assert.ok(state.src.startsWith('/v1/content/'), `expected /v1/content src, got ${state.src}`);
        assert.ok(state.pausedAt >= 0.4 && state.pausedAt < 5.0, `unexpected pausedAt: ${state.pausedAt}`);
        assert.ok(state.bufferedEnd < 30, `expected partial buffering on 60s video, got ${state.bufferedEnd}s`);
        return state;
      }

      // Helper: resume paused video (at 8x so it quickly reaches the unbuffered boundary and hits
      // the 404 on the stale ticket), then verify silent single-shot recovery and continued playback
      // from the exact position where playback stopped.
      async function playAndAssertSilentRecovery(initialState, label) {
        tracker.setStep(`${label}: resume and wait for silent recovery`);
        contentGetStatuses.length = 0;
        const postsBefore = contentPosts.length;
        await page.locator('.viewer video.viewer-video').evaluate((el) => {
          el.playbackRate = 8;
          el.play().catch(() => {});
        });

        // Wait until src swaps to a fresh ticket and playback is actively continuing with no error.
        await tracker.waitForFn(
          page,
          ({ oldSrc }) => {
            const v = document.querySelector('.viewer video.viewer-video');
            if (!v) return false;
            const src = v.getAttribute('src') || '';
            const swapped = src !== oldSrc && src.startsWith('/v1/content/');
            if (swapped && window.__recoveryAudit && window.__recoveryAudit.timeAtSwap === null && v.currentTime > 0.5) {
              window.__recoveryAudit.timeAtSwap = v.currentTime;
            }
            return swapped && !v.paused && v.error === null && v.readyState >= 2 && v.currentTime > 1.0;
          },
          { oldSrc: initialState.src },
          `${label} src swap and active resumed playback`,
          { timeout: 25_000 },
        );

        const tAfterSwap = await page.locator('.viewer video.viewer-video').evaluate((el) => el.currentTime);
        await tracker.waitForFn(
          page,
          (minTime) => {
            const v = document.querySelector('.viewer video.viewer-video');
            return Boolean(v && !v.paused && v.error === null && v.currentTime >= minTime);
          },
          tAfterSwap + 0.5,
          `${label} playback advancing past ${tAfterSwap + 0.5}s`,
          { timeout: 15_000 },
        );
        const audit = await page.evaluate(() => window.__recoveryAudit);
        assert.equal(await page.locator('.viewer .said').count(), 0, `${label}: recovery must show no error UI`);
        assert.ok(
          contentGetStatuses.some((r) => r.path === initialState.src && r.status === 404),
          `${label}: expected player to hit 404 on stale ticket ${initialState.src}, saw ${JSON.stringify(contentGetStatuses)}`,
        );
        assert.equal(
          contentPosts.length - postsBefore,
          1,
          `${label}: recovery must mint exactly one fresh address`,
        );
        if (audit?.timeAtError > 1.0 && audit?.timeAtSwap != null) {
          assert.ok(
            Math.abs(audit.timeAtSwap - audit.timeAtError) <= 1.5,
            `${label}: expected playback to resume near ${audit.timeAtError}s, got ${audit.timeAtSwap}s`,
          );
        }
        await page.locator('.viewer video.viewer-video').evaluate((el) => el.pause());
      }

      await run({
        page,
        tracker,
        url: server.url,
        mediaDir,
        paddedWebm,
        contentPosts,
        viewerHashFor,
        paddedHash,
        restartDoor,
        openPlayAndPause,
        playAndAssertSilentRecovery,
      });
      assert.deepEqual(pageErrors, [], `Unexpected page errors: ${pageErrors.join('\n')}`);
      await ctx.close();
    } finally {
      await browser.close();
      await server.stop();
      fs.rmSync(root, { recursive: true, force: true });
    }
  });
}

videoRecoveryTest('a pause past the ticket recovers silently', {
  LEGION_CONTENT_TICKET_SLIDING_MS: '2500',
  LEGION_CONTENT_TICKET_ABSOLUTE_MS: '5000',
}, async ({ page, tracker, paddedHash, openPlayAndPause, playAndAssertSilentRecovery }) => {
  const expState = await openPlayAndPause(paddedHash, 'expired ticket');
  // Poll HEAD until the 5.0s absolute ticket lifetime expires (404) instead of a fixed sleep.
  await tracker.waitForCondition(
    'initial ticket to expire (HEAD 404)',
    async () => {
      const status = await page.evaluate(async (url) => {
        const res = await fetch(url, { method: 'HEAD' });
        return res.status;
      }, expState.src);
      return status === 404;
    },
    { timeoutMs: 15_000, intervalMs: 50, page },
  );
  await playAndAssertSilentRecovery(expState, 'expired ticket');
});

videoRecoveryTest('a door restart during a pause recovers silently', {}, async ({ tracker, paddedHash, restartDoor, openPlayAndPause, playAndAssertSilentRecovery }) => {
  const restartState = await openPlayAndPause(paddedHash, 'door restart');
  tracker.setStep('restart door while paused');
  await restartDoor();
  await playAndAssertSilentRecovery(restartState, 'door restart');
});

videoRecoveryTest('a corrupt file gets one more address and an honest message', {}, async ({ page, tracker, url, contentPosts, viewerHashFor }) => {
  tracker.setStep('corrupt video single-shot recovery and honest decode message');
  const postsBeforeBroken = contentPosts.length;
  const brokenHash = `${url}/${viewerHashFor('broken.webm')}`;
  await page.goto(brokenHash, { waitUntil: 'domcontentloaded' });
  await tracker.waitForLocator(
    page.locator('.viewer .said', { hasText: "This browser can't play this kind of video" }),
    'corrupt video honest decode error message',
  );
  await waitForLayoutSettled(page, 4);
  assert.equal(
    contentPosts.length - postsBeforeBroken,
    2,
    'corrupt video must mint initial address plus at most one fresh recovery address (never loop)',
  );
});

videoRecoveryTest('a deleted file says that it is gone, not that it cannot play', {}, async ({ page, tracker, url, mediaDir, paddedWebm, contentPosts, viewerHashFor, restartDoor, openPlayAndPause }) => {
  const vanishedPath = path.join(mediaDir, 'vanished.webm');
  fs.writeFileSync(vanishedPath, paddedWebm);
  const vanishedHash = `${url}/${viewerHashFor('vanished.webm')}`;
  await openPlayAndPause(vanishedHash, 'vanished.webm', { audit: false });

  // Remove the file and restart the door so both the old ticket and fresh mint fail with not_found.
  tracker.setStep('delete vanished.webm and restart door');
  fs.unlinkSync(vanishedPath);
  await restartDoor();

  const postsBeforeVanished = contentPosts.length;
  await page.locator('.viewer video.viewer-video').evaluate((el) => {
    el.playbackRate = 8;
    el.play().catch(() => {});
  });
  await tracker.waitForLocator(
    page.locator('.viewer .said', { hasText: /No longer (in|on) / }),
    'not_found error message',
    { timeout: 20_000 },
  );
  assert.equal(
    await page.locator('.viewer .said', { hasText: "can't play this kind of video" }).count(),
    0,
    'missing file must not blame video codec',
  );
  assert.equal(
    await page.locator('.viewer .said', { hasText: "Can't reach" }).count(),
    0,
    'missing file must not claim unreachable',
  );
  await page.locator('.viewer .said .btn.primary', { hasText: 'Find it' }).waitFor();
  await page.locator('.viewer .said .btn', { hasText: 'Open folder' }).waitFor();
  await page.locator('.viewer-top button[aria-label="Close"]').waitFor();
  assert.equal(
    contentPosts.length - postsBeforeVanished,
    1,
    'missing file recovery must attempt at most one fresh address',
  );

  // Restore file on disk and reload -> video loads cleanly.
  tracker.setStep('restore vanished.webm and reload');
  fs.writeFileSync(vanishedPath, paddedWebm);
  await page.reload({ waitUntil: 'domcontentloaded' });
  await tracker.waitForLocator(page.locator('.viewer video.viewer-video[src]'), 'restored vanished.webm video[src]');
  await tracker.waitForFn(
    page,
    () => {
      const v = document.querySelector('.viewer video.viewer-video');
      return Boolean(v && v.readyState >= 1 && v.videoWidth === 64 && v.error === null);
    },
    null,
    'restored vanished.webm metadata',
  );
});

videoRecoveryTest('switching to a picture never gives it the video address', {}, async ({ page, tracker, url, viewerHashFor }) => {
  tracker.setStep('switch mounted viewer from video to picture');
  const videoHash = `${url}/${viewerHashFor('sample.webm')}`;
  const picHash = viewerHashFor('icon.png');
  await page.goto(videoHash, { waitUntil: 'domcontentloaded' });
  await tracker.waitForLocator(page.locator('.viewer video.viewer-video[src]'), 'sample.webm video[src]');
  await tracker.waitForFn(
    page,
    () => {
      const v = document.querySelector('.viewer video.viewer-video');
      return Boolean(v && v.readyState >= 1 && v.videoWidth === 64);
    },
    null,
    'sample.webm metadata',
  );

  // Watch every <img> src rendered inside .viewer during the hash switch.
  await page.evaluate(() => {
    window.__seenImgSrcs = [];
    const record = (node) => {
      if (node && node.nodeType === 1) {
        if (node.tagName === 'IMG' && node.getAttribute('src')) {
          window.__seenImgSrcs.push(node.getAttribute('src'));
        }
        if (node.querySelectorAll) {
          for (const img of node.querySelectorAll('img')) {
            if (img.getAttribute('src')) window.__seenImgSrcs.push(img.getAttribute('src'));
          }
        }
      }
    };
    const viewer = document.querySelector('.viewer');
    const obs = new MutationObserver((mutations) => {
      for (const m of mutations) {
        if (m.type === 'attributes' && m.target.tagName === 'IMG') {
          record(m.target);
        }
        for (const n of m.addedNodes) record(n);
      }
    });
    if (viewer) obs.observe(viewer, { subtree: true, childList: true, attributes: true, attributeFilter: ['src'] });
    window.__imgObs = obs;
  });

  await page.evaluate((nextHash) => {
    window.location.hash = nextHash;
  }, picHash);

  await tracker.waitForFn(
    page,
    () => {
      const img = document.querySelector('.viewer img.viewer-img');
      return Boolean(img && img.complete && img.naturalWidth === 512 && img.naturalHeight === 512);
    },
    null,
    'icon.png decoded after switch from video',
  );
  const seenImgSrcs = await page.evaluate(() => {
    window.__imgObs?.disconnect();
    return window.__seenImgSrcs || [];
  });
  assert.equal(await page.locator('.viewer .said').count(), 0, 'switching from video to picture must show no error');
  assert.ok(
    seenImgSrcs.every((s) => !s.endsWith('/sample.webm')),
    `<img> must never receive the previous video address even for one frame: ${JSON.stringify(seenImgSrcs)}`,
  );
});

const PNG_CRC_TABLE = (() => {
  const table = new Uint32Array(256);
  for (let n = 0; n < 256; n += 1) {
    let c = n;
    for (let k = 0; k < 8; k += 1) {
      c = (c & 1) !== 0 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    }
    table[n] = c >>> 0;
  }
  return table;
})();

function pngCrc32(buf) {
  let c = 0xffffffff;
  for (let i = 0; i < buf.length; i += 1) {
    c = PNG_CRC_TABLE[(c ^ buf[i]) & 0xff] ^ (c >>> 8);
  }
  return (c ^ 0xffffffff) >>> 0;
}

function makePngChunk(type, data) {
  const typeBuf = Buffer.from(type, 'ascii');
  const lenBuf = Buffer.alloc(4);
  lenBuf.writeUInt32BE(data.length, 0);
  const crcBuf = Buffer.alloc(4);
  crcBuf.writeUInt32BE(pngCrc32(Buffer.concat([typeBuf, data])), 0);
  return Buffer.concat([lenBuf, typeBuf, data, crcBuf]);
}

function makeSolidPng(width, height, r, g, b) {
  const sig = Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]);
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(width, 0);
  ihdr.writeUInt32BE(height, 4);
  ihdr[8] = 8; // 8-bit depth
  ihdr[9] = 2; // RGB
  const stride = 1 + width * 3;
  const raw = Buffer.alloc(height * stride);
  for (let y = 0; y < height; y += 1) {
    const row = y * stride;
    raw[row] = 0; // filter: None
    for (let x = 0; x < width; x += 1) {
      const px = row + 1 + x * 3;
      raw[px] = r;
      raw[px + 1] = g;
      raw[px + 2] = b;
    }
  }
  return Buffer.concat([
    sig,
    makePngChunk('IHDR', ihdr),
    makePngChunk('IDAT', zlib.deflateSync(raw)),
    makePngChunk('IEND', Buffer.alloc(0)),
  ]);
}

function makeTaggedFlac({ title, artist, album, coverPng, durationSecs = 4 } = {}) {
  const sampleRate = 44_100;
  const totalSamples = sampleRate * durationSecs;
  const streaminfo = Buffer.alloc(34);
  streaminfo[10] = (sampleRate >> 12) & 0xff;
  streaminfo[11] = (sampleRate >> 4) & 0xff;
  streaminfo[12] = ((sampleRate & 0x0f) << 4) | 0x02;
  streaminfo[13] = 0xf0 | (Math.floor(totalSamples / 2 ** 32) & 0x0f);
  streaminfo.writeUInt32BE(totalSamples >>> 0, 14);

  const blocks = [[0, streaminfo]];
  const comments = [];
  if (title) comments.push(`TITLE=${title}`);
  if (artist) comments.push(`ARTIST=${artist}`);
  if (album) comments.push(`ALBUM=${album}`);
  if (comments.length > 0) {
    const vendor = Buffer.from('legion-test', 'utf8');
    const parts = [Buffer.alloc(4), vendor, Buffer.alloc(4)];
    parts[0].writeUInt32LE(vendor.length, 0);
    parts[2].writeUInt32LE(comments.length, 0);
    for (const c of comments) {
      const buf = Buffer.from(c, 'utf8');
      const len = Buffer.alloc(4);
      len.writeUInt32LE(buf.length, 0);
      parts.push(len, buf);
    }
    blocks.push([4, Buffer.concat(parts)]);
  }
  if (coverPng) {
    const mime = Buffer.from('image/png', 'ascii');
    const desc = Buffer.from('cover', 'ascii');
    const header = Buffer.alloc(8);
    header.writeUInt32BE(3, 0);
    header.writeUInt32BE(mime.length, 4);
    const descLen = Buffer.alloc(4);
    descLen.writeUInt32BE(desc.length, 0);
    const dims = Buffer.alloc(16);
    const imgLen = Buffer.alloc(4);
    imgLen.writeUInt32BE(coverPng.length, 0);
    blocks.push([6, Buffer.concat([header, mime, descLen, desc, dims, imgLen, coverPng])]);
  }

  const out = [Buffer.from('fLaC', 'ascii')];
  for (let i = 0; i < blocks.length; i += 1) {
    const [btype, payload] = blocks[i];
    const hdr = Buffer.alloc(4);
    hdr[0] = i === blocks.length - 1 ? btype | 0x80 : btype;
    hdr[1] = (payload.length >> 16) & 0xff;
    hdr[2] = (payload.length >> 8) & 0xff;
    hdr[3] = payload.length & 0xff;
    out.push(hdr, payload);
  }
  return Buffer.concat(out);
}

async function waitForLoadedThumb(locator, label, tracker = null) {
  const img = locator.locator('img').first();
  const info = await waitForImageLoaded(img, `thumbnail ${label}`, { tracker });
  assert.ok(info.src.startsWith('data:image/'), `${label}: expected data:image/ thumbnail, got ${info.src.slice(0, 40)}`);
  assert.equal(info.complete, true, `${label}: expected thumbnail complete`);
  assert.ok(info.width > 0, `${label}: expected naturalWidth > 0, got ${info.width}`);
  assert.ok(info.height > 0, `${label}: expected naturalHeight > 0, got ${info.height}`);
  return info;
}

browserTest(
  'real legion serve renders real fs.thumb thumbnails in grid, list, pinned strip, and search hits',
  { timeout: 120_000 },
  async (_t, tracker) => {
    assert.ok(fs.existsSync(LEGION_BIN), `Release binary not found at ${LEGION_BIN}`);
    const root = makeWorkRoot();
    const fleet = setupFleet(root);

    const galleryDir = path.join(fleet.towerUser, 'gallery');
    fs.mkdirSync(galleryDir, { recursive: true });
    const pictures = [
      { name: 'crimson-sunset.png', rgb: [210, 45, 60] },
      { name: 'forest-pine.png', rgb: [34, 139, 68] },
      { name: 'ocean-wave.png', rgb: [30, 110, 210] },
    ];
    for (const pic of pictures) {
      fs.writeFileSync(path.join(galleryDir, pic.name), makeSolidPng(160, 120, ...pic.rgb));
    }
    fs.writeFileSync(path.join(galleryDir, 'notes.txt'), 'Caption notes for gallery.\n');

    const crimsonPath = path.join(galleryDir, 'crimson-sunset.png');
    runLegion(
      ['fav.add', 'machine=tower', `path=${crimsonPath}`, 'pinned=true', '--json'],
      fleet.towerHome,
      fleet.towerUser,
    );

    // Confirm the real node returns the `{ results: [{ path, ok }] }` wire shape.
    const cliThumb = JSON.parse(
      runLegion(['fs.thumb', `paths=["${crimsonPath.replace(/\\/g, '\\\\').replace(/"/g, '\\"')}"]`, '--json'], fleet.towerHome, fleet.towerUser),
    );
    assert.ok(Array.isArray(cliThumb.results), 'Real node fs.thumb must return a results array');
    assert.equal(cliThumb.results.length, 1);
    assert.equal(cliThumb.results[0].path, crimsonPath);
    assert.ok(cliThumb.results[0].ok?.mime?.startsWith('image/'));
    assert.ok(cliThumb.results[0].ok?.content?.length > 0);
    assert.equal(cliThumb.thumbnails, undefined);

    const server = await startServer(fleet.towerHome, fleet.towerUser);
    tracker.setServerStderr(server.getStderr);
    const browser = await launchBrowser();

    const consoleErrors = [];
    const pageErrors = [];

    try {
      const ctx = await browser.newContext({
        viewport: { width: 390, height: 844 },
        colorScheme: 'dark',
      });
      const page = tracker.attach(await ctx.newPage(), {
        label: 'real-thumbs',
        collectConsole: consoleErrors,
        collectPage: pageErrors,
      });

      // 1. Connect and open Files home: pinned picture renders a real thumbnail.
      tracker.setStep('pinned strip thumbnail');
      await page.goto(`${server.url}/#token=${encodeURIComponent(fleet.token)}`, { waitUntil: 'domcontentloaded' });
      await page.getByText('2 are on').waitFor();
      await page.locator('nav.nav a', { hasText: 'Files' }).click();
      await page.locator('header.top h1', { hasText: 'Files' }).waitFor();

      const pinnedTile = page.locator('.tiles a.tile', { hasText: 'crimson-sunset.png' });
      await pinnedTile.waitFor();
      await waitForLoadedThumb(pinnedTile, 'pinned strip crimson-sunset.png', tracker);

      // 2. Open tower -> gallery: defaults to grid view and renders real thumbnails for all 3 pictures.
      tracker.setStep('gallery grid thumbnails');
      await page.locator('a.row[href="#/files/tower/~"]').click();
      await page.locator('header.top h1', { hasText: 'Home' }).waitFor();
      await page.locator('.list a.row', { hasText: 'gallery' }).click();
      await page.locator('header.top h1', { hasText: 'gallery' }).waitFor();

      const gridSrcs = new Set();
      for (const pic of pictures) {
        const cell = page.locator(`.grid a.cell[aria-label="${pic.name}"]`);
        await cell.waitFor();
        const info = await waitForLoadedThumb(cell, `grid ${pic.name}`, tracker);
        gridSrcs.add(info.src);
      }
      assert.equal(gridSrcs.size, pictures.length, 'Different-coloured pictures should produce distinct thumbnails');

      // 3. Switch to list view: all 3 pictures render real thumbnails.
      tracker.setStep('gallery list thumbnails');
      await page.locator('.dock button[aria-label="Show as list"]').click();
      for (const pic of pictures) {
        const row = page.locator('.list a.row', { hasText: pic.name });
        await row.waitFor();
        await waitForLoadedThumb(row, `list ${pic.name}`, tracker);
      }

      // 4. Clear cached thumbnails and reload Files home so search hits genuinely fetch via fs.thumb.
      tracker.setStep('search hit thumbnail after cache clear');
      await page.evaluate(() => {
        for (const k of Object.keys(localStorage)) {
          if (k.startsWith('legion.thumb.')) localStorage.removeItem(k);
        }
      });
      await page.goto(`${server.url}/#/files`, { waitUntil: 'domcontentloaded' });
      await page.reload({ waitUntil: 'domcontentloaded' });
      await page.locator('header.top h1', { hasText: 'Files' }).waitFor();

      const searchInput = page.locator('.dock input[aria-label="Search all machines"]');
      await searchInput.waitFor();
      await searchInput.fill('ocean-wave');
      await page.locator('header.top h1', { hasText: 'Search' }).waitFor();
      const searchRow = page.locator('.list a.row', { hasText: 'ocean-wave.png' }).first();
      await searchRow.waitFor();
      await waitForLoadedThumb(searchRow, 'search hit ocean-wave.png', tracker);

      assert.deepEqual(consoleErrors, [], `Unexpected console/CSP errors: ${consoleErrors.join('\n')}`);
      assert.deepEqual(pageErrors, [], `Unexpected page errors: ${pageErrors.join('\n')}`);

      await ctx.close();
    } finally {
      await browser.close();
      await server.stop();
      fs.rmSync(root, { recursive: true, force: true });
    }
  },
);

browserTest(
  'real legion serve shows TIFF, HEIC and camera raw pictures in the grid, viewer, and search hits',
  { timeout: 120_000 },
  async (_t, tracker) => {
    assert.ok(fs.existsSync(LEGION_BIN), `Release binary not found at ${LEGION_BIN}`);
    const root = makeWorkRoot();
    const fleet = setupFleet(root);

    const photosDir = path.join(fleet.towerUser, 'photos');
    fs.mkdirSync(photosDir, { recursive: true });
    const pictures = pictureContainerSet();
    for (const [name, bytes] of pictures) {
      fs.writeFileSync(path.join(photosDir, name), bytes);
    }

    const server = await startServer(fleet.towerHome, fleet.towerUser);
    tracker.setServerStderr(server.getStderr);
    const browser = await launchBrowser();

    const consoleErrors = [];
    const pageErrors = [];

    try {
      const ctx = await browser.newContext({
        viewport: { width: 390, height: 844 },
        colorScheme: 'dark',
      });
      const page = tracker.attach(await ctx.newPage(), {
        label: 'picture-formats',
        collectConsole: consoleErrors,
        collectPage: pageErrors,
      });

      tracker.setStep('open photos folder');
      await page.goto(`${server.url}/#token=${encodeURIComponent(fleet.token)}`, { waitUntil: 'domcontentloaded' });
      await page.getByText('2 are on').waitFor();
      await page.locator('nav.nav a', { hasText: 'Files' }).click();
      await page.locator('header.top h1', { hasText: 'Files' }).waitFor();
      await page.locator('a.row[href="#/files/tower/~"]').click();
      await page.locator('header.top h1', { hasText: 'Home' }).waitFor();
      await page.locator('.list a.row', { hasText: 'photos' }).click();
      await page.locator('header.top h1', { hasText: 'photos' }).waitFor();

      // Every format comes back from the node as a real thumbnail, never the generic icon.
      for (const [name] of pictures) {
        tracker.setStep(`grid thumbnail ${name}`);
        const cell = page.locator(`.grid a.cell[aria-label="${name}"]`);
        await cell.waitFor();
        await waitForLoadedThumb(cell, `grid ${name}`, tracker);
      }

      // The viewer shows the machine's preview: the raw file's embedded JPEG rather than its 32px
      // thumbnail, and the HEIC turned upright (its 128x96 picture carries a quarter turn).
      for (const [name, width, height] of [
        ['camera.dng', 128, 96],
        ['phone.heic', 96, 128],
      ]) {
        tracker.setStep(`viewer preview ${name}`);
        await page.locator(`.grid a.cell[aria-label="${name}"]`).click();
        const viewerImg = page.locator('.viewer img.viewer-img[src]');
        const info = await waitForImageLoaded(viewerImg, `viewer ${name}`, { tracker });
        assert.ok(info.src.startsWith('data:image/'), `viewer ${name}: expected machine preview, got ${info.src.slice(0, 40)}`);
        assert.deepEqual([info.width, info.height], [width, height], `viewer ${name}: preview size`);
        await page.locator('.viewer-top button[aria-label="Close"]').click();
        await page.locator('.viewer').waitFor({ state: 'hidden' });
      }

      // A search hit for a HEIC file fetches its own thumbnail.
      tracker.setStep('search hit phone.heic');
      await page.evaluate(() => {
        for (const k of Object.keys(localStorage)) {
          if (k.startsWith('legion.thumb.')) localStorage.removeItem(k);
        }
      });
      await page.goto(`${server.url}/#/files`, { waitUntil: 'domcontentloaded' });
      await page.reload({ waitUntil: 'domcontentloaded' });
      await page.locator('header.top h1', { hasText: 'Files' }).waitFor();
      const searchInput = page.locator('.dock input[aria-label="Search all machines"]');
      await searchInput.waitFor();
      await searchInput.fill('phone');
      await page.locator('header.top h1', { hasText: 'Search' }).waitFor();
      const searchRow = page.locator('.list a.row', { hasText: 'phone.heic' }).first();
      await searchRow.waitFor();
      await waitForLoadedThumb(searchRow, 'search hit phone.heic', tracker);

      assert.deepEqual(consoleErrors, [], `Unexpected console/CSP errors: ${consoleErrors.join('\n')}`);
      assert.deepEqual(pageErrors, [], `Unexpected page errors: ${pageErrors.join('\n')}`);

      await ctx.close();
    } finally {
      await browser.close();
      await server.stop();
      fs.rmSync(root, { recursive: true, force: true });
    }
  },
);

browserTest(
  'delayed capability replies still render thumbnails in pinned strip, folder listing, and viewer',
  { timeout: 120_000 },
  async (_t, tracker) => {
    assert.ok(fs.existsSync(LEGION_BIN), `Release binary not found at ${LEGION_BIN}`);
    const root = makeWorkRoot();
    const towerHome = path.join(root, 'tower-legion');
    const towerUser = path.join(root, 'tower-user');
    const piHome = path.join(root, 'pi-legion');
    const piUser = path.join(root, 'pi-user');
    const legacyHome = path.join(root, 'legacy-legion');
    const legacyUser = path.join(root, 'legacy-user');

    const samplePng = fs.readFileSync(path.join(REPO_ROOT, 'apps', 'ui', 'icons', 'icon-512.png'));

    for (const [home, user] of [
      [towerHome, towerUser],
      [piHome, piUser],
      [legacyHome, legacyUser],
    ]) {
      fs.mkdirSync(path.join(home, 'config'), { recursive: true });
      fs.mkdirSync(path.join(home, 'state'), { recursive: true });
      fs.mkdirSync(user, { recursive: true });
    }

    const piGallery = path.join(piUser, 'gallery');
    fs.mkdirSync(piGallery, { recursive: true });
    const piAmberPath = path.join(piGallery, 'pi-amber.png');
    const piVioletPath = path.join(piGallery, 'pi-violet.png');
    const piSongPath = path.join(piGallery, 'pi-song.flac');
    const piSongCover = makeSolidPng(128, 128, 45, 175, 155);
    fs.writeFileSync(piAmberPath, makeSolidPng(160, 120, 225, 165, 35));
    fs.writeFileSync(piVioletPath, makeSolidPng(160, 120, 125, 70, 200));
    fs.writeFileSync(
      piSongPath,
      makeTaggedFlac({ title: 'Pi Song', artist: 'Maren', album: 'Harbor', coverPng: piSongCover }),
    );

    const legacyMedia = path.join(legacyUser, 'media');
    fs.mkdirSync(legacyMedia, { recursive: true });
    const legacyIconPath = path.join(legacyMedia, 'icon.png');
    fs.writeFileSync(legacyIconPath, samplePng);

    const policy = [
      'default = "owner"',
      '',
      '[principals.ui]',
      'role = "operator"',
      '',
      '[roles.operator]',
      'allow = ["effect:read", "effect:write"]',
      '',
    ].join('\n');

    for (const [name, home] of [
      ['tower', towerHome],
      ['pi', piHome],
      ['legacy', legacyHome],
    ]) {
      fs.writeFileSync(path.join(home, 'config', 'node.toml'), `name = "${name}"\nsystem = "linux"\nbusy = "none"\n`);
      fs.writeFileSync(path.join(home, 'config', 'policy.toml'), policy);
    }

    const piCmd = [process.execPath, path.join(TEST_DIR, 'rpc-helper.mjs'), LEGION_BIN, piHome, piUser, 'rpc'];
    const legacyCmd = [process.execPath, path.join(TEST_DIR, 'legacy-node-helper.mjs'), LEGION_BIN, legacyHome, legacyUser, 'rpc'];
    fs.writeFileSync(
      path.join(towerHome, 'config', 'fleet.toml'),
      [
        '[machines.tower]',
        'ssh = "tower.example"',
        '',
        '[machines.pi]',
        `command = ${JSON.stringify(piCmd)}`,
        '',
        '[machines.legacy]',
        `command = ${JSON.stringify(legacyCmd)}`,
        '',
      ].join('\n'),
    );

    // Pin a picture and a song that live on `pi` so Files home renders both tiles via tower's
    // fav.list while pi's own capabilities are still held back.
    runLegion(['fav.add', 'machine=pi', `path=${piAmberPath}`, 'pinned=true', '--json'], towerHome, towerUser);
    runLegion(['fav.add', 'machine=pi', `path=${piSongPath}`, 'pinned=true', '--json'], towerHome, towerUser);
    const tokenOut = JSON.parse(runLegion(['token.add', 'name=ui', 'principal=ui', '--json'], towerHome, towerUser));

    const server = await startServer(towerHome, towerUser);
    tracker.setServerStderr(server.getStderr);
    const browser = await launchBrowser();

    const consoleErrors = [];
    const pageErrors = [];
    let piCapsGate = tracker.makeBoundedGate('pi capabilities');
    let legacyCapsGate = tracker.makeBoundedGate('legacy capabilities');
    let page = null;

    try {
      const ctx = await browser.newContext({ viewport: { width: 390, height: 844 }, colorScheme: 'dark' });
      page = tracker.attach(await ctx.newPage(), {
        label: 'delayed-caps',
        collectConsole: consoleErrors,
        collectPage: pageErrors,
      });
      const cdp = await ctx.newCDPSession(page);
      await cdp.send('Emulation.setCPUThrottlingRate', { rate: 4 });

      await page.route('**/v1/call', async (route) => {
        let body = null;
        try {
          body = JSON.parse(route.request().postData() || '{}');
        } catch {
          body = null;
        }
        const isCapProbe = body && (body.tool === 'meta.whoami' || body.tool === 'meta.version');
        const activePiGate = piCapsGate;
        const activeLegacyGate = legacyCapsGate;
        if (isCapProbe && body.on === 'pi' && activePiGate.isHeld()) {
          activePiGate.markArrived();
          await activePiGate.waitRelease();
        } else if (isCapProbe && body.on === 'legacy' && activeLegacyGate.isHeld()) {
          activeLegacyGate.markArrived();
          await activeLegacyGate.waitRelease();
        }
        try {
          await route.continue();
        } catch {
          // Ignore teardown route race.
        }
      });

      // 1. Pinned strip renders while pi's capability reply is still held back.
      tracker.setStep('pinned strip with held pi capabilities');
      await page.goto(`${server.url}/#token=${encodeURIComponent(tokenOut.token)}`, { waitUntil: 'domcontentloaded' });
      await page.getByText('3 are on').waitFor();
      await page.locator('nav.nav a', { hasText: 'Files' }).click();
      await page.locator('header.top h1', { hasText: 'Files' }).waitFor();

      const pinnedTile = page.locator('.tiles a.tile', { hasText: 'pi-amber.png' });
      const pinnedSongTile = page.locator('.tiles a.tile', { hasText: 'pi-song.flac' });
      await pinnedTile.waitFor();
      await pinnedSongTile.waitFor();
      await piCapsGate.waitArrived('pi capability probe on Files home');
      assert.equal(await pinnedTile.locator('img').count(), 0, 'Pinned tile should show icon while pi caps are held');
      assert.equal(await pinnedSongTile.locator('img').count(), 0, 'Pinned song tile should show icon while pi caps are held');
      piCapsGate.release();
      await waitForLoadedThumb(pinnedTile, 'delayed-caps pinned pi-amber.png', tracker);
      await waitForLoadedThumb(pinnedSongTile, 'delayed-caps pinned pi-song.flac', tracker);

      // 2. Folder listing mounts while pi's capability reply is held back on a fresh reload.
      tracker.setStep('folder listing with held pi capabilities');
      piCapsGate.release();
      piCapsGate = tracker.makeBoundedGate('pi capabilities (reload)');
      await page.goto(`${server.url}/#/files/pi/${encodeURIComponent(piGallery).replace(/%2F/g, '/')}`, {
        waitUntil: 'domcontentloaded',
      });
      await page.reload({ waitUntil: 'domcontentloaded' });
      await page.locator('header.top h1', { hasText: 'gallery' }).waitFor();
      await piCapsGate.waitArrived('pi capability probe after gallery reload');
      assert.equal(await page.locator('.grid a.cell img').count(), 0, 'Listing grid should wait until pi caps arrive');
      assert.equal(await page.locator('.list a.row img').count(), 0, 'Listing song cover should wait until pi caps arrive');
      piCapsGate.release();
      for (const name of ['pi-amber.png', 'pi-violet.png']) {
        const cell = page.locator(`.grid a.cell[aria-label="${name}"]`);
        await cell.waitFor();
        await waitForLoadedThumb(cell, `delayed-caps listing ${name}`, tracker);
      }
      const songRow = page.locator('.list a.row', { hasText: 'pi-song.flac' });
      await songRow.waitFor();
      await waitForLoadedThumb(songRow, 'delayed-caps listing pi-song.flac', tracker);

      // 3. Viewer renders while legacy's capability reply is held back; releasing loads the fs.thumb preview.
      tracker.setStep('viewer with held legacy capabilities');
      legacyCapsGate.release();
      legacyCapsGate = tracker.makeBoundedGate('legacy capabilities (viewer)');
      await page.goto(
        `${server.url}/#/files/legacy/${encodeURIComponent(legacyMedia).replace(/%2F/g, '/')}?view=${encodeURIComponent(legacyIconPath)}`,
        { waitUntil: 'domcontentloaded' },
      );
      await page.locator('.viewer').waitFor();
      await legacyCapsGate.waitArrived('legacy capability probe in viewer');
      assert.equal(await page.locator('.viewer img.viewer-img').count(), 0, 'Viewer should wait until legacy caps arrive');
      legacyCapsGate.release();
      const viewerImg = page.locator('.viewer img.viewer-img[src]');
      const viewerInfo = await waitForImageLoaded(viewerImg, 'legacy viewer fs.thumb preview after delayed caps', {
        tracker,
      });
      assert.equal(viewerInfo.width, 512);
      assert.equal(viewerInfo.height, 512);
      assert.ok(
        viewerInfo.src.startsWith('data:image/'),
        `Expected data:image/ fs.thumb preview after delayed caps, got ${String(viewerInfo.src).slice(0, 40)}`,
      );

      const unexpectedConsole = consoleErrors.filter((msg) => !msg.includes('status of 501'));
      assert.deepEqual(unexpectedConsole, [], `Unexpected console/CSP errors: ${unexpectedConsole.join('\n')}`);
      assert.deepEqual(pageErrors, [], `Unexpected page errors: ${pageErrors.join('\n')}`);

      await ctx.close();
    } finally {
      piCapsGate.release();
      legacyCapsGate.release();
      if (page) {
        await page.unrouteAll({ behavior: 'ignoreErrors' }).catch(() => {});
      }
      await browser.close();
      await server.stop();
      fs.rmSync(root, { recursive: true, force: true });
    }
  },
);

browserTest(
  'HTTP door requests quietly retry once after a transient network-change error without showing an error',
  { timeout: 120_000 },
  async (_t, tracker) => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'legion-ui-netchange-'));
    const legionHome = path.join(root, 'legion');
    const userHome = path.join(root, 'home');
    const galleryDir = path.join(userHome, 'gallery');
    fs.mkdirSync(path.join(legionHome, 'config'), { recursive: true });
    fs.mkdirSync(path.join(legionHome, 'state'), { recursive: true });
    fs.mkdirSync(galleryDir, { recursive: true });
    fs.writeFileSync(path.join(galleryDir, 'harbor.png'), makeSolidPng(160, 120, 60, 150, 210));
    fs.writeFileSync(
      path.join(legionHome, 'config', 'node.toml'),
      'name = "tower"\nsystem = "linux"\nbusy = "none"\n',
    );
    fs.writeFileSync(
      path.join(legionHome, 'config', 'policy.toml'),
      [
        'default = "owner"',
        '',
        '[principals.ui]',
        'role = "operator"',
        '',
        '[roles.operator]',
        'allow = ["effect:read", "effect:write"]',
        '',
      ].join('\n'),
    );

    const tokenOut = JSON.parse(runLegion(['token.add', 'name=ui', 'principal=ui', '--json'], legionHome, userHome));
    const server = await startServer(legionHome, userHome);
    tracker.setServerStderr(server.getStderr);
    const browser = await launchBrowser();

    const consoleErrors = [];
    const pageErrors = [];
    const counts = { health: 0, tools: 0, fsList: 0, content: 0, fsMkdir: 0 };
    let page = null;

    try {
      const ctx = await browser.newContext({ viewport: { width: 1100, height: 720 }, colorScheme: 'dark' });
      page = tracker.attach(await ctx.newPage(), {
        label: 'http-net-change',
        collectConsole: consoleErrors,
        collectPage: pageErrors,
      });

      // Drop the first attempt of each door endpoint with a transport-level abort (the same
      // TypeError('Failed to fetch') path Chromium takes on net::ERR_NETWORK_CHANGED).
      await page.route('**/v1/**', async (route) => {
        const req = route.request();
        const pathname = new URL(req.url()).pathname;
        if (pathname === '/v1/health') {
          counts.health += 1;
          if (counts.health === 1) {
            await route.abort('connectionaborted');
            return;
          }
        } else if (pathname === '/v1/tools') {
          counts.tools += 1;
          if (counts.tools === 1) {
            await route.abort('connectionaborted');
            return;
          }
        } else if (pathname === '/v1/content' && req.method() === 'POST') {
          counts.content += 1;
          if (counts.content === 1) {
            await route.abort('connectionaborted');
            return;
          }
        } else if (pathname === '/v1/call' && req.method() === 'POST') {
          let body = null;
          try {
            body = JSON.parse(req.postData() || '{}');
          } catch {
            body = null;
          }
          if (body?.tool === 'fs.list' && String(body?.args?.path || '').includes('gallery')) {
            counts.fsList += 1;
            if (counts.fsList === 1) {
              await route.abort('connectionaborted');
              return;
            }
          } else if (body?.tool === 'fs.mkdir') {
            counts.fsMkdir += 1;
            await route.abort('connectionaborted');
            return;
          }
        }
        try {
          await route.continue();
        } catch {
          // Ignore teardown route races.
        }
      });

      // 1. Initial load recovers quietly from aborted /v1/health and /v1/tools.
      tracker.setStep('initial load survives aborted health and tools');
      await page.goto(`${server.url}/#token=${encodeURIComponent(tokenOut.token)}`, { waitUntil: 'domcontentloaded' });
      await tracker.waitForLocator(page.locator('nav.nav a', { hasText: 'Files' }), 'Files nav link');
      assert.equal(await page.locator('.err, .notice.error, .banner.error').count(), 0);

      // 2. Folder listing recovers quietly from aborted fs.list and shows no error banner.
      tracker.setStep('gallery folder listing survives aborted fs.list');
      await page.goto(`${server.url}/#/files/tower/~/gallery`, {
        waitUntil: 'domcontentloaded',
      });
      const harborCell = page
        .locator('.grid a.cell[aria-label="harbor.png"]')
        .or(page.locator('a.row', { hasText: 'harbor.png' }))
        .first();
      await tracker.waitForLocator(harborCell, 'harbor.png after fs.list retry');
      assert.equal(counts.fsList, 2, `Expected exactly one retry for fs.list, saw ${counts.fsList}`);
      assert.equal(await page.locator('.err, .notice.error, .banner.error').count(), 0);
      const bodyText = await page.locator('body').innerText();
      assert.equal(bodyText.includes("Can't reach"), false, `Unexpected unreachable text: ${bodyText}`);

      // 3. Opening a picture recovers quietly from aborted POST /v1/content and renders the image.
      tracker.setStep('opening harbor.png survives aborted /v1/content');
      await harborCell.click();
      const viewerImg = page.locator('.viewer img.viewer-img[src]');
      const imgInfo = await waitForImageLoaded(viewerImg, 'harbor.png viewer image after /v1/content retry', {
        tracker,
      });
      assert.equal(imgInfo.width, 160);
      assert.equal(imgInfo.height, 120);
      assert.equal(counts.content, 2, `Expected exactly one retry for /v1/content, saw ${counts.content}`);
      assert.ok(counts.health >= 2, `Expected /v1/health retry, saw ${counts.health}`);
      assert.ok(counts.tools >= 2, `Expected /v1/tools retry, saw ${counts.tools}`);
      assert.equal(await page.locator('.err, .notice.error, .banner.error').count(), 0);

      // 4. A mutating door call (fs.mkdir) is NOT retried when the network drops.
      tracker.setStep('mutating fs.mkdir does not retry on aborted fetch');
      const mkdirOutcome = await page.evaluate(async (targetPath) => {
        const { createHttpLink } = await import('/link/http.js');
        const link = createHttpLink();
        try {
          await link.call('fs.mkdir', { path: targetPath });
          return { ok: true };
        } catch (err) {
          return { ok: false, code: err?.code || null };
        }
      }, path.join(galleryDir, 'never-created'));
      assert.deepEqual(mkdirOutcome, { ok: false, code: 'unreachable' });
      assert.equal(counts.fsMkdir, 1, `Mutating fs.mkdir must not retry, saw ${counts.fsMkdir}`);

      const unexpectedConsole = consoleErrors.filter(
        (msg) => !msg.includes('ERR_CONNECTION_ABORTED') && !msg.includes('Failed to load resource'),
      );
      assert.deepEqual(unexpectedConsole, [], `Unexpected console errors: ${unexpectedConsole.join('\n')}`);
      assert.deepEqual(pageErrors, [], `Unexpected page errors: ${pageErrors.join('\n')}`);

      await ctx.close();
    } finally {
      if (page) {
        await page.unrouteAll({ behavior: 'ignoreErrors' }).catch(() => {});
      }
      await browser.close();
      await server.stop();
      fs.rmSync(root, { recursive: true, force: true });
    }
  },
);

fleetConnectionsTest('the devices let in: what each needs, and changing what one may do', async ({ p, server }) => {
  await p.goto(`${server.url}/?mock=fleet,requests#/settings/connections`, { waitUntil: 'domcontentloaded' });
  const device = (name) => p.locator('a.row[href*="/incoming/"]', { hasText: name });
  await device('Kitchen tablet').getByText('Needs approval').waitFor();
  await device('Old phone').getByText('Pairing not finished').waitFor();
  await device('Test laptop').getByText('Access disputed').waitFor();
  await device('Build box').getByText('Another Legion').waitFor();
  await assertNoToolNames(p, 'devices that need a look');
  const lastCall = (tool) =>
    p.evaluate((t) => window.__LEGION_MOCK_CALLS__.filter((c) => c.tool === t).pop(), tool);

  // An invite nobody used yet can be cancelled from the list.
  await p.getByText('Invite, 12 min left').waitFor();
  await p.getByRole('button', { name: 'Cancel the invite for tablet' }).click();
  await p.getByText('Invite, 12 min left').waitFor({ state: 'hidden' });
  assert.deepEqual((await lastCall('device.remove')).args, { id: 'inv-mock-waiting' });

  // A device another machine let in stays out until it is allowed here.
  await device('Kitchen tablet').click();
  await p.getByText('It cannot use tower until you allow it.').waitFor();
  await p.getByRole('button', { name: 'Allow', exact: true }).click();
  await p.getByText('Needs approval').waitFor({ state: 'hidden' });
  assert.deepEqual((await lastCall('device.set')).args, { id: '1'.repeat(32), confirm: true });

  // More access is given in so many words; less needs no extra step.
  await p.goto(`${server.url}/?mock=fleet,requests#/settings/connections/incoming/${'2'.repeat(32)}`, {
    waitUntil: 'domcontentloaded',
  });
  const save = p.getByRole('button', { name: 'Save' });
  await p.getByRole('radio', { name: /^Operate/ }).waitFor();
  assert.equal(await save.count(), 0, 'Nothing to save until something changed');
  await p.getByRole('radio', { name: /^Everything/ }).check();
  assert.equal(await save.isDisabled(), true, 'Owner access must be allowed in so many words');
  await p.getByLabel('Allow full owner access').check();
  assert.equal(await save.isDisabled(), false);
  await p.getByRole('radio', { name: /^Look only/ }).check();
  await p.getByLabel('Name', { exact: true }).fill('spare-phone');
  await save.click();
  await save.waitFor({ state: 'hidden' });
  assert.deepEqual((await lastCall('device.set')).args, {
    id: '2'.repeat(32),
    rename: 'spare-phone',
    role: 'observer',
  });

  // Removing one asks first and says what it costs.
  await p.getByRole('button', { name: 'Remove' }).click();
  await p.locator('.sheet').getByText('Remove spare-phone?').waitFor();
  await p.locator('.sheet').getByRole('button', { name: 'Remove' }).click();
  await p.getByText('Devices that can use tower').waitFor();
  await device('spare-phone').waitFor({ state: 'hidden' });
  assert.deepEqual((await lastCall('device.remove')).args, { id: '2'.repeat(32) });
});

servedTest('pairing says what went wrong and offers the way on', async ({ server, open }) => {
  const p = await open('pairing-failures');
  const start = async (flag) => {
    await p.goto(`${server.url}/?mock=pair,${flag}`, { waitUntil: 'domcontentloaded' });
    await p.getByRole('button', { name: 'Scan the code' }).click();
  };
  await start('pairexpired');
  await p.getByText('This invite has expired or was already used').waitFor();
  assert.equal(await p.getByRole('button', { name: 'Try again' }).count(), 0, 'A used invite is not tried again');
  await start('pairwrongkey');
  await p.getByText('The machine that answered is not the one in this invite').waitFor();
  await p.getByText(/Nothing was paired\./).waitFor();
  assert.equal(await p.getByRole('button', { name: 'Try again' }).count(), 0);
  await start('pairunreachable');
  await p.getByText('The machine did not answer').waitFor();
  await p.getByRole('button', { name: 'Try again' }).waitFor();
  await start('nocamera');
  await p.getByText("Legion can't use the camera").waitFor();
  await p.getByPlaceholder('legion-invite-…').fill('https://example.net');
  await p.getByText('An invite starts with legion-invite.').waitFor();
  assert.equal(await p.getByRole('button', { name: 'Pair device' }).isDisabled(), true);
  await p.getByPlaceholder('legion-invite-…').fill('legion-invite-1.mock.test');
  assert.equal(await p.getByRole('button', { name: 'Pair device' }).isDisabled(), false);
  await start('pairslow');
  await p.getByText('This can take up to 45 seconds.').waitFor();
  await p.getByRole('button', { name: 'Cancel' }).waitFor();
});

servedTest('adding a machine over SSH asks for a name and an address', async ({ server, open }) => {
  const p = await open('add-machine');
  await p.goto(`${server.url}/?mock=fleet#/settings/connections`, { waitUntil: 'domcontentloaded' });
  await p.getByRole('link', { name: 'Add over SSH' }).click();
  const add = p.getByRole('button', { name: 'Add machine' });
  await add.waitFor();
  assert.equal(await add.isDisabled(), true);
  await p.getByLabel('Name', { exact: true }).fill('pi');
  await p.getByLabel('SSH address').fill('pi.example.net');
  await add.click();
  await p.locator('.sheet').getByText('Replace pi?').waitFor();
  await p.locator('.sheet').getByRole('button', { name: 'Cancel' }).click();
  await p.getByLabel('Name', { exact: true }).fill('attic');
  await add.click();
  await p.getByText('tower now knows attic.').waitFor();
  const call = await p.evaluate(() => window.__LEGION_MOCK_CALLS__.find((c) => c.tool === 'fleet.add'));
  assert.deepEqual(call, { tool: 'fleet.add', args: { name: 'attic', host: 'pi.example.net' }, on: 'tower' });
  // Everything else the tool can do is one tap away.
  await p.getByRole('link', { name: 'Add over SSH' }).click();
  await p.getByRole('button', { name: 'All options' }).click();
  await p.getByText('SSH user name when different from this machine.').waitFor();
});

browserTest('Desktop pairing previews an imported QR invite before connecting', async (_t, tracker) => {
  const server = await startStaticUiServer();
  const browser = await launchBrowser();
  try {
    const page = tracker.attach(await browser.newPage({ viewport: { width: 1100, height: 720 } }));
    await page.goto(`${server.url}/?mock=pair,desktop`);
    await page.getByRole('button', { name: 'Open QR image' }).click();
    const confirm = page.getByRole('button', { name: 'Pair with tower' });
    await confirm.waitFor();
    assert.equal(await page.getByRole('heading', { name: 'Pair this device' }).count(), 1);
    await confirm.click();
    await page.getByText('Paired with tower and shared with pi.').waitFor();
  } finally {
    await browser.close();
    await server.stop();
  }
});
