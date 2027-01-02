// Headless Chromium tests for the machine Overview: rows and words, the attention strip, what a
// machine does not report, what polling costs (nothing while hidden or paused), the stop flow,
// roles, stale values, the wide two-column layout, and older nodes that do not take `parts`.
//
// Set LEGION_OVERVIEW_SHOTS_DIR to write phone and desktop screenshots in light and dark.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import {
  browserTest,
  holdAnswer,
  launchBrowser,
  letAnswer,
  setTheme,
  startStaticUiServer,
  waitForLayoutSettled,
} from './browser-helpers.mjs';

const SHOTS_DIR = process.env.LEGION_OVERVIEW_SHOTS_DIR || '';
const PHONE = { width: 412, height: 915 };
const DESKTOP = { width: 1280, height: 800 };
const PLAIN_JARGON_RE = /\b(?:CPU|RAM|VRAM|PID|PIDs|SIGTERM|SIGKILL|process|processes)\b/;
const TICK_PARTS = ['cpu', 'memory', 'gpus', 'sensors', 'battery'];
const OVERVIEW_TOOLS = new Set(['sys.info', 'sys.procs', 'job.list', 'power.status']);

async function shot(page, name) {
  if (!SHOTS_DIR) return;
  fs.mkdirSync(SHOTS_DIR, { recursive: true });
  for (const theme of ['dark', 'light']) {
    await setTheme(page, theme);
    await waitForLayoutSettled(page, 2);
    await page.screenshot({ path: path.join(SHOTS_DIR, `${name}-${theme}.png`) });
  }
  await setTheme(page, 'dark');
}

// Lets a test hide and show the page the way a browser does, without a real window.
function visibilityShim() {
  let visState = 'visible';
  Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => visState });
  Object.defineProperty(document, 'hidden', { configurable: true, get: () => visState !== 'visible' });
  window.__setTestVisibility = (next) => {
    visState = next;
    document.dispatchEvent(new Event('visibilitychange'));
    if (next === 'visible') window.dispatchEvent(new Event('focus'));
  };
}

async function openPage(browser, tracker, errors, { viewport = PHONE, clock = false, fleetRefresh = true } = {}) {
  const ctx = await browser.newContext({ viewport, colorScheme: 'dark', reducedMotion: 'reduce' });
  const page = tracker.attach(await ctx.newPage(), {
    collectConsole: errors.console,
    collectPage: errors.page,
  });
  await page.addInitScript(visibilityShim);
  if (!fleetRefresh) {
    // "Only when you refresh": the app's own fleet refresh stays out, so every call is the Overview's.
    await page.addInitScript(() => {
      try {
        localStorage.setItem('legion.settings.v1', JSON.stringify({ refreshSeconds: 0 }));
      } catch {
        // Storage may be unavailable; the counts below would then include the fleet refresh.
      }
    });
  }
  if (clock) await page.clock.install();
  return { ctx, page };
}

async function resetCalls(page) {
  await page.evaluate(() => {
    window.__LEGION_MOCK_CALLS__ = [];
  });
}

/** Overview calls to one machine since the last reset. The active node's calls carry no `on`. */
async function machineCalls(page, machine, { local = false } = {}) {
  const all = await page.evaluate(() => window.__LEGION_MOCK_CALLS__ || []);
  return all.filter(
    (c) => OVERVIEW_TOOLS.has(c.tool) && (c.on === machine || (local && (c.on === null || c.on === undefined))),
  );
}

/** Moves the page's clock on; every timer due on the way fires at its own time, answers in between. */
async function advance(page, ms) {
  await page.clock.runFor(ms);
}

/** The line saying that a machine is not answering or that updates are paused, or '' without one. */
async function statusLine(page) {
  return (await page.locator('.ov-status').allInnerTexts()).join('\n');
}

async function rowLabels(page) {
  return page.locator('.ov-rows .ov-line .ov-label, .ov-rows .ov-more .ov-label').allInnerTexts();
}

/** One part of the Overview in its own test: each starts from a fresh page, so they run side by side. */
function overviewTest(name, run) {
  browserTest(`Machine Overview: ${name}`, async (_t, tracker) => {
    const server = await startStaticUiServer();
    const browser = await launchBrowser();
    const errors = { console: [], page: [] };
    try {
      await run({ url: server.url, browser, tracker, errors });
      assert.deepEqual(errors.console, [], `Console errors: ${errors.console.join('\n')}`);
      assert.deepEqual(errors.page, [], `Page errors: ${errors.page.join('\n')}`);
    } finally {
      await browser.close();
      await server.stop();
    }
  });
}

overviewTest('a busy desktop with four disks', async ({ url, browser, tracker, errors }) => {
  const { ctx, page } = await openPage(browser, tracker, errors, { clock: true });
  await page.goto(`${url}/?mock=disks#/machines/tower`, { waitUntil: 'domcontentloaded' });
  await tracker.waitForLocator(page.locator('.ov-rows'), 'Overview rows');
  // What the machine is doing comes first, then what it has left.
  assert.deepEqual(await rowLabels(page), [
    'Processor',
    'Graphics',
    'Memory',
    'Graphics memory',
    'Storage',
    'Photos',
    'Backup',
    '1 more disk',
    'Fans',
  ]);
  await page.locator('.ov-line', { hasText: 'Fans' }).getByText('1,150 rpm').waitFor();
  await page.locator('.ov-line', { hasText: 'Photos' }).getByText('38 GB free').waitFor();
  assert.match(await page.locator('#ov-line-cpu').getAttribute('aria-label'), /^Processor, \d+ percent, \d+ degrees$/);
  assert.equal(await page.locator('.ov-line.warn').count(), 1, 'only the nearly full disk is amber');
  assert.equal(await page.locator('.trace').count(), 2, 'processor and graphics draw traces');
  assert.equal(await page.locator('.trace[aria-hidden="true"]').count(), 2);
  const stroked = await page.locator('.trace').evaluateAll((traces) =>
    traces.map((t) => (t.querySelector('.trace-dot') ? t.querySelectorAll('.trace-line').length : 1)),
  );
  assert.ok(stroked.every((n) => n > 0), `a trace with a dot always has a stroke into it: ${stroked}`);
  const mainText = await page.locator('main.main').innerText();
  assert.doesNotMatch(mainText, PLAIN_JARGON_RE, `plain mode leaked jargon: ${mainText}`);
  assert.doesNotMatch(mainText, /Temperature|Health/, 'no separate temperature row or Health label');

  // A figure that needs a look stays a word, not only a colour, for someone who listens.
  assert.match(await page.locator('.ov-line.warn').getAttribute('aria-label'), /^Photos, 38 GB free, 98 percent used$/);

  const strip = page.locator('.ov-strip');
  await strip.getByText('Storage almost full on Photos').waitFor();
  await page.evaluate(() => window.scrollTo(0, document.body.scrollHeight));
  await strip.click();
  await page.waitForFunction(() => {
    const el = document.querySelector('.ov-line.warn');
    if (!el) return false;
    const r = el.getBoundingClientRect();
    return r.top >= 0 && r.bottom <= window.innerHeight;
  });

  // Values move between ticks; after a second answer the trace has a line.
  await advance(page, 5_000);
  await page.locator('.trace-line').first().waitFor();
  await page.evaluate(() => {
    window.scrollTo(0, 0);
    document.querySelector('main.main')?.scrollTo(0, 0);
  });
  await shot(page, 'phone-overview-busy-disks');

  await page.locator('button.ov-more', { hasText: '1 more disk' }).click();
  const sheet = page.locator('.sheet');
  await sheet.getByRole('heading', { name: 'Storage on tower' }).waitFor();
  assert.equal(await sheet.locator('.ov-line').count(), 4, 'the sheet lists every disk');
  await sheet.getByText('38 GB free of 2 TB').waitFor();
  await sheet.getByText('900 GB free of 1 TB').waitFor();
  await shot(page, 'phone-disks-sheet');
  await sheet.getByRole('button', { name: 'Close' }).click();
  await sheet.waitFor({ state: 'hidden' });
  await ctx.close();
});

overviewTest('two running tasks of one name are heard apart', async ({ url, browser, tracker, errors }) => {
  const { ctx, page } = await openPage(browser, tracker, errors);
  await page.goto(`${url}/?mock=multi#/machines/tower`, { waitUntil: 'domcontentloaded' });
  await tracker.waitForLocator(page.locator('.ov-rows'), 'tower rows');
  await page.evaluate(() => window.__LEGION_MOCK_START_JOB__('tower', 'proj:web:build'));
  await page.waitForTimeout(1100);
  await page.evaluate(() => window.__LEGION_MOCK_START_JOB__('tower', 'PROJ:web:build'));
  const stops = page.getByRole('button', { name: /^Stop Build for web, started / });
  await tracker.waitForLocator(stops.nth(1), 'both tasks');
  const heard = await stops.evaluateAll((all) => all.map((el) => el.getAttribute('aria-label')));
  assert.equal(new Set(heard).size, 2, heard.join(' | '));
  await ctx.close();
});

overviewTest('what a Mac does not report', async ({ url, browser, tracker, errors }) => {
  const { ctx, page } = await openPage(browser, tracker, errors);
  await page.goto(`${url}/?mock=mac#/machines/studio`, { waitUntil: 'domcontentloaded' });
  await tracker.waitForLocator(page.locator('.ov-rows'), 'studio rows');
  await page.locator('.ov-line', { hasText: 'Graphics memory' }).getByText('0.8 GB, shared').waitFor();
  assert.equal(
    await page.locator('.ov-line', { hasText: 'Graphics memory' }).locator('.meter').count(),
    0,
    'shared graphics memory has no bar',
  );
  assert.equal(await page.locator('.ov-line', { hasText: 'Fans' }).count(), 0);
  const line = page.locator('button.ov-unreported');
  await line.getByText('Processor temperature, fan speed').waitFor();
  assert.match(await line.innerText(), /^Not reported/);
  await shot(page, 'phone-mac-overview');
  await line.click();
  const sheet = page.locator('.sheet');
  await sheet.getByRole('heading', { name: 'What studio does not report' }).waitFor();
  assert.equal(await sheet.getByText('macOS does not share this with apps like Legion.').count(), 2);
  await shot(page, 'phone-mac-not-reported-sheet');
  await sheet.getByRole('button', { name: 'Close' }).click();
  await ctx.close();
});

overviewTest('what polling costs live, hidden, relaxed, paused and resumed', async ({ url, browser, tracker, errors }) => {
  const { ctx, page } = await openPage(browser, tracker, errors, { clock: true, fleetRefresh: false });
  await page.goto(`${url}/?mock#/machines/tower`, { waitUntil: 'domcontentloaded' });
  await tracker.waitForLocator(page.locator('.ov-rows'), 'tower rows');
  await page.getByText('62% of the processor').waitFor();
  await advance(page, 100);

  // Twelve ticks: eleven ask for the moving parts only, one (a minute in) asks for everything.
  await resetCalls(page);
  await advance(page, 60_000);
  const live = await machineCalls(page, 'tower', { local: true });
  const infos = live.filter((c) => c.tool === 'sys.info');
  const procs = live.filter((c) => c.tool === 'sys.procs');
  assert.equal(infos.length, 12, `twelve sys.info in a minute: ${JSON.stringify(infos.map((c) => c.args))}`);
  assert.equal(procs.length, 12);
  const withParts = infos.filter((c) => Array.isArray(c.args?.parts));
  assert.equal(withParts.length, 11, 'every tick but the full one asks only for the moving parts');
  for (const c of withParts) assert.deepEqual(c.args.parts, TICK_PARTS);
  assert.ok(!withParts.some((c) => c.args.parts.includes('disks')), 'disks are not asked every 5 s');
  assert.ok(procs.every((c) => c.args.group === true && c.args.limit === 12 && c.args.sort === 'cpu'));
  const jobs = live.filter((c) => c.tool === 'job.list');
  assert.ok(jobs.length >= 6 && jobs.length <= 7, `running jobs every other tick, got ${jobs.length}`);
  assert.equal(live.filter((c) => c.tool === 'power.status').length, 1, 'power state once a minute');
  await shot(page, 'phone-overview-traces');

  // Hidden: nothing at all.
  await page.evaluate(() => window.__setTestVisibility('hidden'));
  await advance(page, 50);
  await resetCalls(page);
  await advance(page, 60_000);
  const hiddenCalls = await page.evaluate(() => window.__LEGION_MOCK_CALLS__ || []);
  assert.deepEqual(
    hiddenCalls.map((c) => c.tool),
    [],
    'a hidden screen asks nothing',
  );

  // Back: one tick at once, not a burst.
  await page.evaluate(() => window.__setTestVisibility('visible'));
  await advance(page, 300);
  const back = await machineCalls(page, 'tower', { local: true });
  assert.equal(back.filter((c) => c.tool === 'sys.procs').length, 1, 'one program list on return');
  // The app's resume check adds one fleet-wide sys.info of its own; the Overview adds one.
  const backInfo = back.filter((c) => c.tool === 'sys.info').length;
  assert.ok(backInfo >= 1 && backInfo <= 2, `one Overview sys.info on return, got ${backInfo}`);

  // Another tab of the same machine: the Overview asks nothing.
  await page.evaluate(() => {
    window.location.hash = '#/machines/tower/files';
  });
  await page.locator('.ov-rows').waitFor({ state: 'detached' });
  await resetCalls(page);
  await advance(page, 30_000);
  const elsewhere = await machineCalls(page, 'tower', { local: true });
  assert.deepEqual(
    elsewhere.filter((c) => c.tool === 'sys.procs' || Array.isArray(c.args?.parts)),
    [],
    'no Overview ticks from another tab',
  );
  await page.evaluate(() => {
    window.location.hash = '#/machines/tower';
  });
  await tracker.waitForLocator(page.locator('.ov-rows'), 'back on the Overview');
  await advance(page, 100);

  // Three minutes without input: one tick every 30 s.
  await advance(page, 3 * 60_000 + 5_000);
  await advance(page, 10_000);
  await resetCalls(page);
  await advance(page, 60_000);
  const relaxed = (await machineCalls(page, 'tower', { local: true })).filter((c) => c.tool === 'sys.procs');
  assert.ok(relaxed.length >= 1 && relaxed.length <= 2, `relaxed asks every 30 s, got ${relaxed.length} in a minute`);
  assert.equal(await statusLine(page), '', 'relaxed is not stale');

  // Fifteen minutes without input: paused, dimmed, one line to resume.
  await advance(page, 12 * 60_000);
  const paused = page.locator('.ov-status', { hasText: /^Paused\. (Click|Tap) to update\.$/ });
  await tracker.waitForLocator(paused, 'paused line');
  assert.equal(await paused.getAttribute('role'), 'status');
  assert.equal(await page.locator('.ov-rows.stale-values').count(), 1, 'paused values are dimmed');
  await resetCalls(page);
  await advance(page, 60_000);
  assert.deepEqual(await machineCalls(page, 'tower', { local: true }), [], 'paused asks nothing');
  await shot(page, 'phone-overview-paused');

  await page.locator('.ov-rows').click();
  await paused.waitFor({ state: 'hidden' });
  await advance(page, 200);
  const resumedCalls = await machineCalls(page, 'tower', { local: true });
  const resumed = resumedCalls.filter((c) => c.tool === 'sys.procs');
  assert.equal(resumed.length, 1, 'input resumes with exactly one tick');
  const resumedInfo = resumedCalls.filter((c) => c.tool === 'sys.info');
  assert.ok(
    resumedInfo.length === 1 && !Array.isArray(resumedInfo[0].args?.parts),
    'waking from a pause asks for everything',
  );
  assert.equal(await page.locator('.ov-rows.stale-values').count(), 0);

  // Waking when the machine does not answer: the old values stay dimmed and say so at once.
  await advance(page, 16 * 60_000);
  await tracker.waitForLocator(paused, 'paused again');
  await page.evaluate(() => {
    window.__LEGION_MOCK_FAIL_TOOLS__ = ['sys.info', 'sys.procs', 'job.list', 'power.status'];
  });
  await page.locator('.ov-rows').click();
  await tracker.waitForLocator(page.locator('.ov-status', { hasText: /^Not answering/ }), 'stale at once');
  assert.equal(await page.locator('.ov-rows.stale-values').count(), 1, 'old values stay dimmed');
  await page.evaluate(() => {
    window.__LEGION_MOCK_FAIL_TOOLS__ = [];
  });
  await ctx.close();
});

overviewTest('not answering, then recovering', async ({ url, browser, tracker, errors }) => {
  const { ctx, page } = await openPage(browser, tracker, errors, { clock: true });
  await page.goto(`${url}/?mock#/machines/tower`, { waitUntil: 'domcontentloaded' });
  await tracker.waitForLocator(page.locator('.ov-rows'), 'tower rows');
  await page.getByText('62% of the processor').waitFor();
  await page.evaluate(() => {
    window.__LEGION_MOCK_FAIL_TOOLS__ = ['sys.info', 'sys.procs', 'job.list', 'power.status'];
  });
  await resetCalls(page);
  await advance(page, 20_000);
  const status = page.locator('.ov-status', { hasText: /^Not answering, updated \d+ s ago$/ });
  await tracker.waitForLocator(status, 'stale line');
  assert.equal(await page.locator('.ov-rows.stale-values').count(), 1);
  assert.equal(await page.locator('.ov-programs.stale-values').count(), 1, 'the program list keeps its last values, dimmed');
  assert.equal(await page.locator('.notice.error').count(), 0, 'a few missed ticks are not an error');
  await advance(page, 20_000);
  const fleetChecks = (await page.evaluate(() => window.__LEGION_MOCK_CALLS__ || [])).filter((c) =>
    ['fleet.ping', 'fleet.list'].includes(c.tool),
  );
  assert.ok(fleetChecks.length >= 1, 'after three failed ticks the fleet re-checks the machine');
  await shot(page, 'phone-overview-stale');

  // Hidden, the "updated" clock stops too.
  const shownBefore = await status.innerText();
  await page.evaluate(() => window.__setTestVisibility('hidden'));
  await advance(page, 10_000);
  assert.equal(await status.innerText(), shownBefore, 'nothing ticks while hidden');
  await page.evaluate(() => window.__setTestVisibility('visible'));
  await advance(page, 100);

  await page.evaluate(() => {
    window.__LEGION_MOCK_FAIL_TOOLS__ = [];
  });
  await advance(page, 30_000);
  await status.waitFor({ state: 'hidden' });
  assert.equal(await page.locator('.ov-rows.stale-values').count(), 0);

  // Only the figures fail: a program list that still arrives does not keep the rows looking live.
  await page.evaluate(() => {
    window.__LEGION_MOCK_FAIL_TOOLS__ = ['sys.info'];
  });
  await advance(page, 20_000);
  await tracker.waitForLocator(status, 'stale without sys.info');
  assert.equal(await page.locator('.ov-rows.stale-values').count(), 1);
  await page.evaluate(() => {
    window.__LEGION_MOCK_FAIL_TOOLS__ = [];
  });
  await advance(page, 30_000);
  await status.waitFor({ state: 'hidden' });
  await ctx.close();
});

overviewTest('row and head name one age, and none while the machine answers', async ({ url, browser, tracker, errors }) => {
  const { ctx, page } = await openPage(browser, tracker, errors, { viewport: { width: 1180, height: 760 }, clock: true, fleetRefresh: false });
  await page.goto(`${url}/?mock#/machines/tower`, { waitUntil: 'domcontentloaded' });
  await tracker.waitForLocator(page.locator('.ov-rows'), 'tower rows');
  const said = async () => [
    await page.locator('.machine.selected .machine-word').innerText(),
    await page.locator('.machine-state').innerText(),
  ];
  // Long enough without input that it asks every 30 s instead of every 5.
  for (let t = 0; t < 230; t += 5) {
    await advance(page, 5_000);
    for (const words of await said()) assert.doesNotMatch(words, /ago/, `after ${t + 5} s`);
  }
  await page.evaluate(() => {
    window.__LEGION_MOCK_FAIL_TOOLS__ = ['sys.info', 'sys.procs', 'job.list', 'power.status'];
  });
  let aged = 0;
  for (let t = 0; t < 120; t += 1) {
    await advance(page, 1_000);
    const [row, head] = (await said()).map((words) => words.match(/pdated (.* ago)/)?.[1]);
    assert.equal(row, head);
    if (row) aged += 1;
  }
  assert.ok(aged > 10, 'both said an age');
  await ctx.close();
});

overviewTest('a machine whose tool list cannot be read', async ({ url, browser, tracker, errors }) => {
  const { ctx, page } = await openPage(browser, tracker, errors, { clock: true });
  await page.addInitScript(() => {
    window.__LEGION_MOCK_FAIL_TOOLS__ = ['pi:tools', 'pi:meta.whoami', 'pi:meta.tools'];
  });
  await page.goto(`${url}/?mock#/machines/pi`, { waitUntil: 'domcontentloaded' });
  await tracker.waitForLocator(page.locator('.ov-rows'), 'pi rows from the fleet');
  await advance(page, 25_000);
  const status = page.locator('.ov-status', { hasText: /^Not answering/ });
  await tracker.waitForLocator(status, 'cached values go stale');
  assert.equal(await page.locator('.ov-rows.stale-values').count(), 1);

  await page.evaluate(() => {
    window.__LEGION_MOCK_FAIL_TOOLS__ = [];
  });
  await advance(page, 40_000);
  await tracker.waitForLocator(status, 'recovered', { state: 'hidden' });
  assert.equal(await page.locator('.ov-rows.stale-values').count(), 0);
  const piInfo = (await machineCalls(page, 'pi')).filter((c) => c.tool === 'sys.info');
  assert.ok(piInfo.some((c) => Array.isArray(c.args?.parts)), 'the Overview polls once the tools are known');
  await ctx.close();
});

overviewTest('stopping programs', async ({ url, browser, tracker, errors }) => {
  const { ctx, page } = await openPage(browser, tracker, errors, { clock: true });
  await page.goto(`${url}/?mock#/machines/tower`, { waitUntil: 'domcontentloaded' });
  await tracker.waitForLocator(page.getByText('62% of the processor'), 'busy programs');

  // A swipe reveals Stop and stops nothing by itself.
  await resetCalls(page);
  const rustcRow = page.locator('.swipe-row', { hasText: 'rustc' });
  const box = await rustcRow.boundingBox();
  await rustcRow.evaluate(
    (target, { y, right }) => {
      const opts = (x) => ({ bubbles: true, cancelable: true, pointerId: 1, pointerType: 'touch', button: 0, clientX: x, clientY: y });
      target.dispatchEvent(new PointerEvent('pointerdown', opts(right - 20)));
      target.dispatchEvent(new PointerEvent('pointermove', opts(right - 120)));
      target.dispatchEvent(new PointerEvent('pointerup', opts(right - 200)));
    },
    { y: box.y + box.height / 2, right: box.x + box.width },
  );
  await rustcRow.locator('.swipe-action', { hasText: 'Stop' }).waitFor();
  await shot(page, 'phone-program-swipe');
  assert.equal(
    (await page.evaluate(() => window.__LEGION_MOCK_CALLS__ || [])).filter((c) => c.tool === 'sys.kill').length,
    0,
    'revealing Stop stops nothing',
  );
  await rustcRow.locator('.swipe-action', { hasText: 'Stop' }).click();
  const sheet = page.locator('.sheet');
  await sheet.getByText('Stop all 12 rustc programs on tower? Anything unsaved in them is lost.').waitFor();
  await sheet.getByRole('button', { name: 'Stop all 12' }).waitFor();
  await shot(page, 'phone-program-confirm-group');
  await sheet.getByRole('button', { name: 'Cancel' }).click();
  await sheet.waitFor({ state: 'hidden' });

  // One program that ignores the request until forced.
  await page.locator('button.row', { hasText: 'python3' }).click();
  await sheet.getByText('Running as').waitFor();
  assert.doesNotMatch(await sheet.innerText(), PLAIN_JARGON_RE);
  await shot(page, 'phone-program-sheet');
  await sheet.getByRole('button', { name: 'Stop', exact: true }).click();
  await sheet.getByText('Stop python3 on tower? Anything unsaved in it is lost.').waitFor();
  // A machine that takes long holds nobody up: the sheet can be closed, and what came of it is said then.
  await holdAnswer(page, 'sys.kill');
  await sheet.getByRole('button', { name: 'Stop python3' }).click();
  assert.ok(await sheet.getByRole('button', { name: 'Cancel' }).isDisabled());
  await sheet.getByRole('button', { name: 'Close' }).click();
  await sheet.waitFor({ state: 'hidden' });
  await letAnswer(page);
  await page.getByText('Stopping python3 on tower did not work.').waitFor();
  await page.evaluate(() => { window.__LEGION_MOCK_CALLS__ = []; });
  await page.locator('button.row', { hasText: 'python3' }).click();
  await sheet.getByRole('button', { name: 'Stop', exact: true }).click();
  await sheet.getByRole('button', { name: 'Stop python3' }).click();
  await sheet.getByText('python3 is still running.').waitFor();
  await shot(page, 'phone-program-still-running');
  await sheet.getByRole('button', { name: 'Force stop' }).click();
  await sheet.waitFor({ state: 'hidden' });
  const kills = (await page.evaluate(() => window.__LEGION_MOCK_CALLS__ || [])).filter((c) => c.tool === 'sys.kill');
  assert.equal(kills.length, 2);
  assert.ok(kills[0].args.targets.every((t) => t.pid && t.start_time), 'targets carry their start time');
  assert.notEqual(kills[0].args.force, true, 'the first ask is not forced');
  assert.equal(kills[1].args.force, true, 'Force stop sends force');
  assert.deepEqual(kills[1].args.targets, kills[0].args.targets, 'only what is still running is forced');
  await page.locator('button.row', { hasText: 'python3' }).waitFor({ state: 'detached' });
  const haptics = await page.evaluate(() => window.__LEGION_MOCK_HAPTIC_CALLS__ || []);
  assert.ok(haptics.length >= 1, 'a stop that worked gives a light tick');

  // A protected program explains itself and offers no Stop.
  await page.locator('button.row', { hasText: 'Xorg' }).click();
  await sheet.getByText('This program belongs to another account (root), so Legion is not allowed to stop it.').waitFor();
  assert.equal(await sheet.getByRole('button', { name: 'Stop', exact: true }).count(), 0);
  await shot(page, 'phone-program-protected');
  await sheet.getByRole('button', { name: 'Close' }).click();
  await sheet.waitFor({ state: 'hidden' });
  assert.equal(await page.locator('.swipe-row', { hasText: 'Xorg' }).count(), 0, 'no swipe on a protected row');

  // A refresh while the question is open does not change what Stop acts on.
  await page.locator('button.row', { hasText: 'rustc' }).click();
  await sheet.getByRole('button', { name: 'Stop', exact: true }).click();
  await sheet.getByRole('button', { name: 'Stop all 12' }).waitFor();
  await resetCalls(page);
  assert.equal(await page.evaluate(() => window.__LEGION_MOCK_RESPAWN__('tower', 'rustc')), true);
  await advance(page, 5_000);
  assert.ok(
    (await page.evaluate(() => window.__LEGION_MOCK_CALLS__ || [])).some((c) => c.tool === 'sys.procs'),
    'the list refreshes behind the question',
  );
  await sheet.getByRole('button', { name: 'Stop all 12' }).click();
  await sheet.waitFor({ state: 'hidden' });
  const respawnKill = (await page.evaluate(() => window.__LEGION_MOCK_CALLS__ || [])).find((c) => c.tool === 'sys.kill');
  assert.deepEqual(
    respawnKill.args.targets.map((t) => t.pid),
    Array.from({ length: 12 }, (_, i) => 3100 + i),
    'only the programs that were there when Stop was asked',
  );

  // All programs: thirty rows, sorted by the node; the Overview's own list pauses meanwhile.
  await resetCalls(page);
  await page.locator('button.ov-all-row').click();
  const all = page.locator('.sheet.ov-all-sheet');
  await all.getByRole('heading', { name: 'All programs' }).waitFor();
  await all.locator('button.row', { hasText: 'systemd' }).waitFor();
  await all.getByRole('radio', { name: 'Graphics' }).waitFor();
  await all.getByRole('radio', { name: 'Memory' }).click();
  await page.waitForFunction(() =>
    (window.__LEGION_MOCK_CALLS__ || []).some((c) => c.tool === 'sys.procs' && c.args?.sort === 'memory'),
  );
  const allProcs = (await page.evaluate(() => window.__LEGION_MOCK_CALLS__ || [])).filter((c) => c.tool === 'sys.procs');
  assert.ok(allProcs.every((c) => c.args.limit === 30), 'only the sheet asks while it is open');
  await shot(page, 'phone-all-programs');
  await all.getByRole('button', { name: 'Close' }).click();
  await ctx.close();
});

overviewTest('a restart is sent once, and a command goes on while its machine is taken to be off', async ({ url, browser, tracker, errors }) => {
  const { ctx, page } = await openPage(browser, tracker, errors, { viewport: DESKTOP });
  await page.goto(`${url}/?mock=multi#/machines/pi`, { waitUntil: 'domcontentloaded' });
  const sheet = page.locator('.sheet');
  const sent = (tool) => page.evaluate((name) => window.__LEGION_MOCK_CALLS__.filter((c) => c.tool === name).length, tool);
  const more = page.locator('.power-button');
  await more.click();
  await page.evaluate(() => (window.__LEGION_MOCK_CALL_GATE__ = ({ tool }) => (/^(power\.|exec\.run)/.test(tool) ? new Promise(() => {}) : null)));
  await page.getByRole('button', { name: 'Restart', exact: true }).click();
  await sheet.getByRole('button', { name: 'Restart pi' }).click();
  await sheet.getByRole('button', { name: 'Close' }).click();
  await page.locator('.toast-banner', { hasText: 'Restarting pi…' }).waitFor();
  await more.click();
  assert.ok(await page.getByRole('button', { name: 'Restart', exact: true }).isDisabled());
  await page.keyboard.press('Escape');

  await page.evaluate(() => (window.location.hash = '#/machines/pi/command'));
  await page.locator('.prompt input').fill('make all');
  await page.keyboard.press('Enter');
  await page.locator('.terminal', { hasText: 'make all' }).waitFor();
  await page.evaluate(() => {
    window.__LEGION_MOCK__.setMachineReachable('pi', false);
    document.activeElement.blur();
  });
  await page.keyboard.press('Control+k');
  await page.getByRole('option', { name: 'Check machines' }).click();
  await page.getByText('Off just now').first().waitFor();
  assert.match(await page.locator('.terminal').innerText(), /make all/);
  assert.doesNotMatch(await page.locator('.terminal').innerText(), /Stopped/);
  assert.equal(await sent('exec.run'), 1);
  await ctx.close();
});

overviewTest('roles', async ({ url, browser, tracker, errors }) => {
  const { ctx, page } = await openPage(browser, tracker, errors);
  await page.goto(`${url}/?mock=perrole#/machines/tower`, { waitUntil: 'domcontentloaded' });
  await tracker.waitForLocator(page.getByText('62% of the processor'), 'observer sees programs');
  assert.equal(await page.locator('.swipe-row').count(), 0, 'no swipe to stop for an observer');
  await page.locator('button.row', { hasText: 'rustc' }).click();
  const sheet = page.locator('.sheet');
  await sheet.getByText('This device may not stop programs on tower.').waitFor();
  assert.equal(await sheet.getByRole('button', { name: 'Stop', exact: true }).count(), 0);
  await shot(page, 'phone-program-may-not-stop');
  await sheet.getByRole('button', { name: 'Close' }).click();

  await page.goto(`${url}/?mock=perrole#/machines/pi`, { waitUntil: 'domcontentloaded' });
  await tracker.waitForLocator(page.locator('button.row', { hasText: 'restic' }), 'pi programs');
  await page.locator('button.row', { hasText: 'restic' }).click();
  await sheet.getByRole('button', { name: 'Stop', exact: true }).waitFor();
  await sheet.getByRole('button', { name: 'Close' }).click();
  await ctx.close();
});

overviewTest('two columns on a wide screen', async ({ url, browser, tracker, errors }) => {
  const { ctx, page } = await openPage(browser, tracker, errors, { viewport: DESKTOP });
  await page.goto(`${url}/?mock=disks#/machines/tower`, { waitUntil: 'domcontentloaded' });
  await tracker.waitForLocator(page.locator('.ov-rows'), 'wide rows');
  await page.getByText('62% of the processor').waitFor({ state: 'attached' });
  const cols = await page.locator('.ov-grid').evaluate((el) => getComputedStyle(el).gridTemplateColumns.split(' ').length);
  assert.equal(cols, 2, 'two columns at 1280 wide');
  // What the machine is doing stands beside its name, not on a line of its own above the columns.
  const title = page.locator('.split-right .pane-title');
  const state = title.locator('.machine-state', { hasText: /^Busy, on for 11 hours$/ });
  await state.waitFor();
  const titleBox = await title.boundingBox();
  const stateBox = await state.boundingBox();
  assert.ok(stateBox.y >= titleBox.y && stateBox.y + stateBox.height <= titleBox.y + titleBox.height + 1, 'the state is in the title line');
  const nowBox = await page.locator('.ov-col-now').boundingBox();
  const sideBox = await page.locator('.ov-col-side').boundingBox();
  assert.ok(Math.abs(nowBox.y - sideBox.y) < 1, 'both columns start on the same line');
  const usingLabel = await page.locator('.ov-using-label').boundingBox();
  assert.ok(Math.abs(usingLabel.x - sideBox.x) < 1.5, 'the label sits over its column');
  const stripBox = await page.locator('.ov-strip').boundingBox();
  assert.ok(Math.abs(stripBox.y - usingLabel.y) < 1, 'the strip starts level with the label of the programs');

  const th = page.locator('.ov-th[data-col="memory"]');
  await th.waitFor();
  await resetCalls(page);
  await th.click();
  assert.equal(await th.getAttribute('aria-pressed'), 'true');
  assert.equal(await th.getAttribute('aria-label'), 'Sort by Memory');
  await page.waitForFunction(() =>
    (window.__LEGION_MOCK_CALLS__ || []).some((c) => c.tool === 'sys.procs' && c.args?.sort === 'memory'),
  );
  const first = await page.locator('.ov-programs button.ov-prog').first().innerText();
  assert.match(first, /chromium/, 'memory sort puts the largest user first');
  await shot(page, 'desktop-overview-wide');

  await page.locator('button.ov-prog', { hasText: 'rustc' }).click();
  await page.locator('.sheet').getByRole('button', { name: 'Stop', exact: true }).waitFor();
  await shot(page, 'desktop-program-sheet');
  await page.locator('.sheet').getByRole('button', { name: 'Close' }).click();

  await page.goto(`${url}/?mock=mac#/machines/studio`, { waitUntil: 'domcontentloaded' });
  await tracker.waitForLocator(page.locator('button.ov-unreported'), 'wide Mac');
  await shot(page, 'desktop-overview-mac');

  await page.goto(`${url}/?mock=minimal#/machines/pi`, { waitUntil: 'domcontentloaded' });
  await tracker.waitForLocator(page.getByText('Nothing much is running.'), 'wide minimal');
  await shot(page, 'desktop-overview-minimal');

  await page.goto(`${url}/?mock#/machines/laptop`, { waitUntil: 'domcontentloaded' });
  await tracker.waitForLocator(page.getByText('laptop is off.'), 'off machine');
  assert.equal(await page.locator('.ov-rows').count(), 0, 'no cached rows for a machine that is off');
  assert.equal(await page.locator('.split-right .meter, .split-right .trace').count(), 0);
  await shot(page, 'desktop-overview-off');
  await ctx.close();
});

overviewTest('older nodes that do not take parts', async ({ url, browser, tracker, errors }) => {
  const { ctx, page } = await openPage(browser, tracker, errors, { clock: true });
  await page.goto(`${url}/?mock=rejectparts#/machines/tower`, { waitUntil: 'domcontentloaded' });
  await tracker.waitForLocator(page.locator('.ov-rows'), 'rows despite the refusal');
  await resetCalls(page);
  await advance(page, 20_000);
  await advance(page, 100);
  const infos = (await machineCalls(page, 'tower', { local: true })).filter((c) => c.tool === 'sys.info');
  const asked = infos.filter((c) => Array.isArray(c.args?.parts));
  assert.equal(asked.length, 1, `parts is tried once, then remembered: ${JSON.stringify(infos.map((c) => c.args))}`);
  assert.ok(infos.length >= 4, 'the plain call carries on every tick');
  assert.equal(await page.locator('.notice.error').count(), 0, 'no error for an older node');
  assert.equal(await statusLine(page), '', 'not stale');
  await page.locator('.ov-line', { hasText: 'Storage' }).waitFor();

  // `mixed`: studio runs an older Legion without `parts` in its schema; tower is current.
  await page.goto(`${url}/?mock=mixed#/machines/studio`, { waitUntil: 'domcontentloaded' });
  await tracker.waitForLocator(page.locator('.ov-rows'), 'older studio rows');
  await resetCalls(page);
  await advance(page, 15_000);
  await advance(page, 100);
  const studio = (await machineCalls(page, 'studio')).filter((c) => c.tool === 'sys.info');
  assert.ok(studio.length >= 2);
  assert.ok(studio.every((c) => !('parts' in (c.args || {}))), 'never sent to a node that does not take it');

  await page.evaluate(() => {
    window.location.hash = '#/machines/tower';
  });
  await tracker.waitForLocator(page.locator('.ov-rows'), 'tower rows in the same session');
  await resetCalls(page);
  await advance(page, 10_000);
  await advance(page, 100);
  const tower = (await machineCalls(page, 'tower', { local: true })).filter((c) => c.tool === 'sys.info');
  assert.ok(tower.some((c) => Array.isArray(c.args?.parts)), 'a current machine still gets parts');
  await ctx.close();
});

overviewTest('nothing carries over from the last machine', async ({ url, browser, tracker, errors }) => {
  const { ctx, page } = await openPage(browser, tracker, errors, { viewport: DESKTOP });
  await page.goto(`${url}/?mock#/machines/tower`, { waitUntil: 'domcontentloaded' });
  await tracker.waitForLocator(page.locator('.ov-rows'), 'tower rows');
  await page.locator('.split-right dd', { hasText: 'Linux 7.2' }).waitFor();
  await page.locator('.ov-th[data-col="memory"]').click();

  await page.locator('a.machine-link', { hasText: 'nas' }).click();
  await tracker.waitForLocator(page.getByText('nas is off.'), 'nas is off');
  const nasText = await page.locator('.split-right').innerText();
  for (const towerValue of ['Linux 7.2', '11 hours', '29 of 60 GB', 'rustc']) {
    assert.ok(!nasText.includes(towerValue), `nas shows nothing of tower: found ${towerValue}`);
  }
  assert.equal(await page.locator('.split-right .ov-rows').count(), 0);

  await page.evaluate(() => {
    window.location.hash = '#/machines/tower';
  });
  await tracker.waitForLocator(page.locator('.ov-th[data-col="cpu"]'), 'tower again');
  assert.equal(
    await page.locator('.ov-th[aria-pressed="true"]').getAttribute('data-col'),
    'cpu',
    'the sort starts over for each machine',
  );
  await ctx.close();
});

overviewTest('a load line runs on from the list into the Overview and back', async ({ url, browser, tracker, errors }) => {
  const { ctx, page } = await openPage(browser, tracker, errors, { clock: true });
  await page.goto(`${url}/?mock#/machines`, { waitUntil: 'domcontentloaded' });
  const row = page.locator('a.machine', { hasText: 'tower' });
  await tracker.waitForLocator(row, 'tower row');
  const points = (scope) =>
    scope.evaluate((el) =>
      [...el.querySelector('.trace').querySelectorAll('.trace-line')].reduce(
        (n, path) => n + path.getAttribute('d').split(/[ML]/).filter(Boolean).length,
        0,
      ),
    );
  await advance(page, 90_000);
  const inList = await points(row);
  assert.ok(inList >= 4, `the list draws every refresh, got ${inList} points`);
  // The time before the first sample is dotted, never a line that claims to know it.
  assert.ok((await row.locator('.trace-gap').count()) >= 1);

  await row.click();
  await tracker.waitForLocator(page.locator('#ov-line-cpu .trace-line').first(), 'processor line');
  assert.ok((await points(page.locator('#ov-line-cpu'))) >= inList, 'the Overview starts with what the list saw');
  await advance(page, 60_000);
  const inOverview = await points(page.locator('#ov-line-cpu'));
  await page.evaluate(() => {
    window.location.hash = '#/machines';
  });
  await tracker.waitForLocator(row, 'tower row again');
  assert.ok((await points(row)) >= inOverview - 1, 'and the list keeps what the Overview saw');
  await ctx.close();
});

for (const viewport of [DESKTOP, PHONE]) {
  overviewTest(`an answer moves no row in the list at ${viewport.width}`, async ({ url, browser, tracker, errors }) => {
    const { ctx, page } = await openPage(browser, tracker, errors, { viewport });
    await page.addInitScript(() => {
      let release;
      const held = new Promise((resolve) => {
        release = resolve;
      });
      window.__releaseFleet = () => release();
      window.__LEGION_MOCK_CALL_GATE__ = (call) =>
        JSON.stringify(call).includes('fleet.ping') ? held : undefined;
    });
    await page.goto(`${url}/?mock=multi#/machines`, { waitUntil: 'domcontentloaded' });
    await tracker.waitForLocator(page.locator('.machine.asking').first(), 'machines being asked');
    const places = () =>
      page.locator('.fleet .machine').evaluateAll((rows) =>
        rows.map((row) => {
          const box = row.getBoundingClientRect();
          return [row.querySelector('.machine-name').textContent.trim(), Math.round(box.top), Math.round(box.height)];
        }),
      );
    const asked = await places();
    await page.evaluate(() => window.__releaseFleet());
    await page.locator('.machine.asking').first().waitFor({ state: 'detached' });
    await page.locator('a.machine', { hasText: 'studio' }).getByText(/^Storage \d+%$/).waitFor();
    assert.deepEqual(await places(), asked, 'every row keeps its place and height');
    await ctx.close();
  });
}

for (const viewport of [DESKTOP, PHONE]) {
  overviewTest(`a long program name is read whole, with its count, at ${viewport.width}`, async ({ url, browser, tracker, errors }) => {
    const { ctx, page } = await openPage(browser, tracker, errors, { viewport });
    await page.goto(`${url}/?mock=longnames#/machines/studio-rendering-workstation-north-01`, {
      waitUntil: 'domcontentloaded',
    });
    const row = page.locator('button.ov-prog', { hasText: 'cycles-render-worker' });
    await tracker.waitForLocator(row, 'long program row');
    const fit = await row.evaluate((el) => {
      const title = el.querySelector('.title');
      const box = title.getBoundingClientRect();
      const count = el.querySelector('.proc-count').getBoundingClientRect();
      return {
        text: title.textContent,
        hidden: [title.scrollWidth - title.clientWidth, title.scrollHeight - title.clientHeight],
        countInside: count.width > 10 && count.right <= box.right + 0.5 && count.bottom <= box.bottom + 2,
      };
    });
    assert.equal(fit.text, 'cycles-render-worker-for-the-north-studio-scene × 12');
    assert.ok(Math.max(...fit.hidden) <= 1 && fit.countInside, `nothing of it is cut: ${JSON.stringify(fit)}`);

    await row.click();
    const heading = page.locator('.sheet h2');
    await heading.waitFor();
    const wraps = await heading.evaluate((el) => ({
      overflow: el.scrollWidth - el.clientWidth,
      right: el.getBoundingClientRect().right,
      sheetRight: el.closest('.sheet').getBoundingClientRect().right,
    }));
    assert.ok(wraps.overflow <= 1 && wraps.right <= wraps.sheetRight + 0.5, `the sheet title wraps: ${JSON.stringify(wraps)}`);
    await shot(page, `long-program-${viewport.width}`);
    await ctx.close();
  });
}

overviewTest('a link to the power menu waits for its button, and opens nothing where there is none', async ({ url, browser, tracker, errors }) => {
  const { ctx, page } = await openPage(browser, tracker, errors, { viewport: DESKTOP });
  await page.addInitScript(() => {
    window.__LEGION_MOCK_CALL_GATE__ = () => new Promise((resolve) => setTimeout(resolve, 700));
  });
  await page.goto(`${url}/?mock=multi#/machines/tower/power`, { waitUntil: 'domcontentloaded' });
  await page.locator('.ov-waiting-words').waitFor();
  assert.equal(await page.locator('dialog.menu').count(), 0, 'no menu while the machine is asked');
  await page.locator('dialog.menu').getByRole('button', { name: 'Sleep' }).waitFor();
  const gap = await page.evaluate(() =>
    document.querySelector('.menu-box').getBoundingClientRect().top - document.querySelector('.power-button').getBoundingClientRect().bottom);
  assert.ok(gap >= 0 && gap < 20, `the menu stands under its button: ${gap}px`);

  await page.goto(`${url}/?mock=multi&again#/machines/laptop/power`, { waitUntil: 'domcontentloaded' });
  await page.locator('.split-right').getByRole('button', { name: 'Wake' }).waitFor();
  assert.equal(await page.locator('dialog.menu').count(), 0, 'its page says already what can be done');

  await page.goto(`${url}/?mock=multi&covered#/machines/tower/power`, { waitUntil: 'domcontentloaded' });
  await page.locator('.ov-waiting-words').waitFor();
  await page.keyboard.press('Control+k');
  await page.locator('.jump input').waitFor();
  await page.locator('.power-button').waitFor();
  assert.equal(await page.locator('dialog.menu').count(), 0, 'what was opened meanwhile stays in front');
  await ctx.close();
});
