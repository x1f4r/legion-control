// Headless browser tests for the share screen (Share to Legion on Android), driven by the mock
// share target in link/mock-share.js: every state at phone, large phone, and tablet sizes, no
// layout shift between states, press feedback, the radio group, focus, Back, and announcements.
// Set LEGION_SHARE_SHOTS_DIR to keep light and dark screenshots of every state.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { browserTest, launchBrowser, setTheme, startStaticUiServer, waitForLayoutSettled } from './browser-helpers.mjs';

const SHOTS_DIR = process.env.LEGION_SHARE_SHOTS_DIR || '';

const SIZES = [
  { name: 'phone-small', width: 360, height: 640 },
  { name: 'phone', width: 412, height: 915 },
  { name: 'tablet', width: 600, height: 960 },
];

const FIRST_DONE = { state: 'done', bytes_done: 4_800_000 };

// Every state reached from a running send, as patches of the three mock items.
const STATES = [
  ['preparing', [{ state: 'running', phase: 'preparing', phase_bytes: 2_000_000 }, {}, {}], 'Preparing'],
  [
    'sending',
    [
      { state: 'done', bytes_done: 4_800_000, phase: undefined },
      { state: 'running', phase: 'sending', bytes_done: 1_300_000 },
      {},
    ],
    'Sending to pi',
  ],
  ['paused', [FIRST_DONE, { state: 'paused', pausedReason: 'user' }, { state: 'paused', pausedReason: 'user' }], 'Paused'],
  ['wifi', [FIRST_DONE, { state: 'paused', pausedReason: 'wifi_only' }, { state: 'paused', pausedReason: 'wifi_only' }], 'Waiting for Wi-Fi'],
  [
    'paused-android',
    [FIRST_DONE, { state: 'paused', pausedReason: 'fgs_timeout' }, { state: 'paused', pausedReason: 'fgs_timeout' }],
    'Paused by Android',
  ],
  ['done', 'done', 'Sent to pi'],
  ['unreachable', 'failed:unreachable', "Couldn't reach pi"],
  ['denied', 'failed:denied', "This phone can't add files to Downloads on pi"],
  ['failed', 'failed:failed', "Couldn't send to pi"],
  ['gone', 'failed:gone', 'These files can no longer be read'],
  ['no-space', 'failed:no_space', 'Not enough space on this phone to prepare IMG_2041.jpg'],
  [
    'partial',
    [
      { state: 'done', bytes_done: 4_800_000 },
      { state: 'failed', error: { code: 'unreachable', message: 'pi did not answer.' } },
      { state: 'failed', error: { code: 'unreachable', message: 'pi did not answer.' } },
    ],
    '1 of 3 sent',
  ],
  ['stopped', [{ state: 'done', bytes_done: 4_800_000 }, { state: 'cancelled' }, { state: 'cancelled' }], 'Stopped'],
];

const ERRORS = {
  unreachable: { code: 'unreachable', message: 'pi did not answer.' },
  denied: { code: 'denied', message: 'This device may not use fs.write on pi.' },
  failed: { code: 'failed', message: 'The disk on pi is full.' },
  gone: { code: 'not_found', message: 'Android withdrew access.', reason: 'share_source_gone' },
  no_space: { code: 'failed', message: 'Not enough space.', reason: 'no_space' },
};

async function shot(page, name) {
  if (!SHOTS_DIR) return;
  fs.mkdirSync(SHOTS_DIR, { recursive: true });
  for (const theme of ['dark', 'light']) {
    await setTheme(page, theme);
    await page.screenshot({ path: path.join(SHOTS_DIR, `${name}-${theme}.png`) });
  }
  await setTheme(page, 'dark');
}

async function openShare(browser, tracker, errors, { width = 412, height = 915, flags = 'share', largeText = false, clock = false, before = null } = {}) {
  const ctx = await browser.newContext({ viewport: { width, height }, colorScheme: 'dark', reducedMotion: 'reduce' });
  const page = tracker.attach(await ctx.newPage(), { collectConsole: errors.console, collectPage: errors.page });
  if (clock) await page.clock.install();
  if (before) await page.addInitScript(before);
  await page.goto(`${tracker.serverUrl}/?mock=${flags}#/machines`, { waitUntil: 'domcontentloaded' });
  await page.locator('.share').waitFor({ timeout: 10_000 });
  if (largeText) {
    // Android scales text with the system font size; double every text size the screen uses.
    // (A constructed sheet: the page's policy refuses inline styles.)
    await page.evaluate(() => {
      const sheet = new CSSStyleSheet();
      sheet.replaceSync(':root{--text-base:30px;--text-sub:26px;--text-small:24px}.share-title{font-size:38px}.share .label{font-size:22px}');
      document.adoptedStyleSheets = [...document.adoptedStyleSheets, sheet];
    });
  }
  return { ctx, page };
}

/** Lets the mock run a whole send: it moves the three pictures on every 300 ms, 15 times in all. */
async function runSend(page) {
  await page.clock.runFor(8_000);
}

async function waitForRows(page) {
  await page.locator('.share-machines[data-settled="1"]').waitFor({ timeout: 10_000 });
  await waitForLayoutSettled(page, 3);
}

async function regionBoxes(page) {
  return page.evaluate(() => {
    const box = (sel) => {
      const r = document.querySelector(sel)?.getBoundingClientRect();
      return r ? { x: r.x, y: r.y, w: r.width, h: r.height } : null;
    };
    return { head: box('.share-head'), summary: box('.share-summary'), bar: box('.share-bar') };
  });
}

function assertSameBoxes(actual, expected, label, keys = ['head', 'summary', 'bar']) {
  for (const key of keys) {
    assert.ok(actual[key] && expected[key], `${label}: missing ${key}`);
    for (const dim of ['x', 'y', 'w', 'h']) {
      assert.ok(
        Math.abs(actual[key][dim] - expected[key][dim]) < 0.5,
        `${label}: the ${key} moved (${dim} ${expected[key][dim]} -> ${actual[key][dim]})`,
      );
    }
  }
}

async function applyState(page, spec) {
  await page.evaluate(
    ({ spec, errors }) => {
      const mock = window.__LEGION_MOCK_SHARE__;
      const items = mock.items();
      const byId = new Map(items.map((t) => [t.id, t]));
      const ids = mock.ids();
      const reset = (i) => ({
        state: 'queued',
        bytes_done: 0,
        error: null,
        pausedReason: undefined,
        phase: undefined,
        phase_bytes: undefined,
        name: byId.get(ids[i]).name.replace(' (2)', ''),
      });
      ids.forEach((id, i) => {
        let patch;
        if (spec === 'done') patch = { state: 'done', bytes_done: byId.get(id).bytes_total };
        else if (typeof spec === 'string' && spec.startsWith('failed:')) patch = { state: 'failed', error: errors[spec.slice(7)] };
        else patch = spec[i] || {};
        mock.patch(i, { ...reset(i), ...patch });
      });
    },
    { spec, errors: ERRORS },
  );
}

/** One scene in its own test: each starts from a fresh page, so they run side by side. */
function shareTest(name, run) {
  browserTest(`Share screen: ${name}`, async (_t, tracker) => {
    const server = await startStaticUiServer();
    tracker.serverUrl = server.url;
    const browser = await launchBrowser();
    const errors = { console: [], page: [] };
    try {
      await run({ browser, tracker, errors });
      assert.deepEqual(errors.page, [], `Page errors: ${errors.page.join('\n')}`);
      assert.deepEqual(errors.console, [], `Console errors: ${errors.console.join('\n')}`);
    } finally {
      await browser.close();
      await server.stop();
    }
  });
}

for (const size of SIZES) {
  for (const largeText of [false, true]) {
    const label = `${size.name}${largeText ? '-200' : ''}`;
    shareTest(`every state on ${label} keeps the header, summary, bar, and card still`, async ({ browser, tracker, errors }) => {
      tracker.setStep(`${label}: choose`);
      const { ctx, page } = await openShare(browser, tracker, errors, { ...size, largeText });
      await waitForRows(page);
      const overflow = await page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth);
      assert.ok(overflow <= 1, `${label}: the page scrolls sideways by ${overflow}px`);

      // CHOOSE: the remembered or first reachable machine is selected and Send names it.
      const checked = page.locator('.share-machine[aria-checked="true"]');
      assert.equal(await checked.getAttribute('data-machine'), 'pi');
      assert.equal((await page.locator('.share-bar .btn').innerText()).trim(), 'Send to pi');
      for (const row of await page.locator('.share-machine').all()) {
        const h = (await row.boundingBox()).height;
        assert.ok(h >= 48, `${label}: machine rows are at least 48 high (${h})`);
      }
      // Each status dot is centred on the first line of its machine's name.
      const dotOff = await page.evaluate(() =>
        [...document.querySelectorAll('.share-machine')].map((row) => {
          const dot = row.querySelector('.share-machine-dot').getBoundingClientRect();
          const range = document.createRange();
          range.selectNodeContents(row.querySelector('.share-machine-name'));
          const line = range.getClientRects()[0];
          return Math.abs(dot.top + dot.height / 2 - (line.top + line.height / 2));
        }),
      );
      assert.ok(dotOff.every((d) => d <= 1), `${label}: status dots sit off their name's first line by ${dotOff}`);
      if (!largeText && size.height <= 640) {
        // Small phone: two machines and the folder row show without scrolling.
        const folderBottom = await page.evaluate(() => {
          const rows = document.querySelectorAll('.share-machine');
          const body = document.querySelector('.share-body').getBoundingClientRect();
          const second = rows[1].getBoundingClientRect();
          return { second: second.bottom <= body.bottom, body };
        });
        assert.ok(folderBottom.second, `${label}: the second machine row shows without scrolling`);
      }
      const base = await regionBoxes(page);
      await shot(page, `${label}-choose`);

      tracker.setStep(`${label}: send`);
      await page.evaluate(() => window.__LEGION_MOCK_SHARE__.manual(true));
      await page.locator('.share-bar .btn.primary').click();
      await page.locator('.share-card').waitFor();
      let cardHeight = null;
      const noun = await page.evaluate(() => document.documentElement.dataset.deviceNoun || 'phone');
      for (const [name, spec, phoneTitle] of STATES) {
        tracker.setStep(`${label}: ${name}`);
        const title = phoneTitle.replace(/this phone/i, (m) => `${m.slice(0, 5)}${noun}`);
        await applyState(page, spec);
        await page.locator('.share-card-title', { hasText: title }).waitFor({ timeout: 5_000 });
        await waitForLayoutSettled(page, 2);
        // At double text size two buttons that do not fit stack, which grows the bar by design.
        // Where only closing is left, the arrow does it and there is no bar.
        assertSameBoxes(await regionBoxes(page), base, `${label} ${name}`, largeText || name === 'gone' ? ['head', 'summary'] : undefined);
        const h = (await page.locator('.share-card').boundingBox()).height;
        assert.ok(h >= 132, `${label} ${name}: the status card is at least 132 high (${h})`);
        if (!largeText && size.width >= 412) {
          if (cardHeight == null) cardHeight = h;
          assert.ok(Math.abs(h - cardHeight) < 0.5, `${label} ${name}: the status card changed height (${cardHeight} -> ${h})`);
        }
        const overflowNow = await page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth);
        assert.ok(overflowNow <= 1, `${label} ${name}: sideways scroll ${overflowNow}px`);
        await shot(page, `${label}-${name}`);
      }

      if (largeText && size.width === 360) {
        // Two bar buttons that do not fit side by side stack.
        await applyState(page, 'done');
        await page.locator('.share-card-title', { hasText: 'Sent to pi' }).waitFor();
        const [a, b] = await page.locator('.share-bar .btn').all();
        const ba = await a.boundingBox();
        const bb = await b.boundingBox();
        assert.ok(bb.y >= ba.y + ba.height - 1 || Math.abs(ba.y - bb.y) < 1, `${label}: bar buttons either fit or stack`);
      }
      await ctx.close();
    });
  }
}

// Tablet: a 480 column on the dimmed app.
shareTest('a tablet shows a 480 column on the dimmed app', async ({ browser, tracker, errors }) => {
  const { ctx, page } = await openShare(browser, tracker, errors, { width: 600, height: 960 });
  const col = await page.locator('.share').boundingBox();
  assert.equal(Math.round(col.width), 480);
  assert.ok(Math.abs(col.x + col.width / 2 - 300) < 1, 'The column is centred');
  await ctx.close();
});

// Phone on its side: too short for a floating sheet, so a full-height 480 column whose status
// card shows whole while sending, with the system bars a Pixel has there (52 top, 24 bottom).
shareTest('a phone on its side keeps the status card whole', async ({ browser, tracker, errors }) => {
  const { ctx, page } = await openShare(browser, tracker, errors, { width: 915, height: 412 });
  await page.evaluate(() => {
    document.documentElement.style.setProperty('--safe-area-inset-top', '52px');
    document.documentElement.style.setProperty('--safe-area-inset-bottom', '24px');
  });
  await waitForRows(page);
  const col = await page.locator('.share').boundingBox();
  assert.equal(Math.round(col.width), 480);
  assert.ok(Math.abs(col.x + col.width / 2 - 915 / 2) < 1, 'The landscape column is centred');
  assert.ok(col.y < 0.5 && Math.abs(col.height - 412) < 1, `The landscape column keeps the full height (${col.y}, ${col.height})`);
  await page.evaluate(() => window.__LEGION_MOCK_SHARE__.manual(true));
  await page.locator('.share-bar .btn.primary').click();
  await page.locator('.share-card').waitFor();
  const [, sending, sendingTitle] = STATES.find(([name]) => name === 'sending');
  await applyState(page, sending);
  await page.locator('.share-card-title', { hasText: sendingTitle }).waitFor({ timeout: 5_000 });
  await waitForLayoutSettled(page, 2);
  const hidden = await page.evaluate(() => {
    const card = document.querySelector('.share-card').getBoundingClientRect();
    const body = document.querySelector('.share-body').getBoundingClientRect();
    return card.bottom - body.bottom;
  });
  assert.ok(hidden <= 0.5, `The landscape status card is cut off by ${hidden}px`);
  await shot(page, 'landscape-sending');
  await ctx.close();
});

shareTest('radio keys, unavailable rows, press feedback, and focus', async ({ browser, tracker, errors }) => {
  const { ctx, page } = await openShare(browser, tracker, errors, { flags: 'share,shareviewonly' });
  await waitForRows(page);
  const order = await page.locator('.share-machine').evaluateAll((els) => els.map((e) => e.dataset.machine));
  assert.deepEqual(order, ['studio', 'tower', 'laptop', 'nas', 'pi'], 'Able first, then off, then unable, alphabetical inside each');
  assert.equal(await page.getByRole('heading', { name: 'Send to a machine' }).evaluate((el) => el === document.activeElement), true, 'Focus starts on the header');

  const pi = page.locator('.share-machine[data-machine="pi"]');
  assert.equal(await pi.getAttribute('aria-disabled'), 'true');
  assert.equal(await pi.getAttribute('aria-label'), 'pi, look only from this phone');
  assert.equal(await pi.locator('.share-machine-sub').innerText(), 'Look only from this phone');
  assert.equal(await pi.evaluate((el) => getComputedStyle(el).opacity), '0.45');
  await pi.click({ force: true });
  assert.equal(await pi.getAttribute('aria-checked'), 'false', 'An unavailable machine cannot be chosen');
  await page.keyboard.press('Enter');
  assert.equal(await page.locator('.share').getAttribute('data-state'), 'choose', 'Enter on it does not send to another machine');

  const group = page.getByRole('radiogroup', { name: 'To' });
  assert.equal(await group.count(), 1);
  await page.locator('.share-machine[aria-checked="true"]').focus();
  assert.equal(await page.locator('.share-machine[aria-checked="true"]').getAttribute('data-machine'), 'studio');
  await page.keyboard.press('ArrowDown');
  assert.equal(await page.locator('.share-machine[aria-checked="true"]').getAttribute('data-machine'), 'tower');
  await page.keyboard.press('ArrowDown');
  await page.keyboard.press('ArrowDown');
  assert.equal(await page.locator('.share-machine[aria-checked="true"]').getAttribute('data-machine'), 'nas');
  await page.keyboard.press('ArrowDown');
  assert.equal(await page.locator('.share-machine[aria-checked="true"]').getAttribute('data-machine'), 'studio', 'Arrow keys skip the unavailable machine and wrap');
  await page.keyboard.press('ArrowUp');
  assert.equal(await page.locator('.share-machine[aria-checked="true"]').getAttribute('data-machine'), 'nas');
  assert.equal((await page.locator('.share-bar .btn').innerText()).trim(), 'Send to nas');
  assert.equal(await page.evaluate(() => document.activeElement?.dataset?.machine), 'nas', 'Focus follows the selection');

  // Focus stays inside the screen.
  for (let i = 0; i < 12; i += 1) {
    await page.keyboard.press('Tab');
    assert.ok(await page.evaluate(() => Boolean(document.activeElement?.closest('.share'))), 'Tab never leaves the share screen');
  }

  // Press feedback within one frame on a machine row and a bar button.
  for (const sel of ['.share-machine[data-machine="tower"]', '.share-bar .btn']) {
    const loc = page.locator(sel);
    const box = await loc.boundingBox();
    const before = await loc.evaluate((el) => getComputedStyle(el).backgroundColor);
    await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
    await page.mouse.down();
    const pressed = await loc.evaluate(
      (el) =>
        new Promise((resolve) => {
          requestAnimationFrame(() => {
            const cs = getComputedStyle(el);
            resolve({ transform: cs.transform, bg: cs.backgroundColor, touch: cs.touchAction });
          });
        }),
    );
    await page.mouse.up();
    assert.notEqual(pressed.bg, before, `${sel}: the surface steps within one frame`);
    assert.equal(pressed.touch, 'manipulation', `${sel}: touch-action manipulation`);
  }
  await ctx.close();
});

/** Holds back what pi lets this device do until `window.__answer()`. */
function holdRoleOfPi() {
  const held = new Promise((resolve) => {
    window.__answer = resolve;
  });
  window.__LEGION_MOCK_CALL_GATE__ = ({ tool, on }) => (tool === 'meta.whoami' && on === 'pi' ? held : null);
}

shareTest('a machine that turns out to take no files is never swapped for another', async ({ browser, tracker, errors }) => {
  for (const chosen of [true, false]) {
    tracker.setStep(chosen ? 'chosen by hand' : 'the last one sent to');
    const { ctx, page } = await openShare(browser, tracker, errors, {
      flags: 'share,shareviewonly',
      before: `(${holdRoleOfPi})();${chosen ? '' : `localStorage.setItem('legion.share.v1', '{"machine":"pi"}');`}`,
    });
    if (chosen) await page.locator('.share-machine[data-machine="pi"]').click();
    const send = page.locator('.share-bar .btn.primary');
    await send.filter({ hasText: 'Send to pi' }).waitFor();
    const { x, y, width, height } = await send.boundingBox();
    await page.mouse.move(x + width / 2, y + height / 2);
    await page.mouse.down();
    if (!chosen) await page.locator('.share-machine[data-machine="pi"]').focus();
    await page.evaluate(() => window.__answer());
    await page.locator('.share-machine[data-machine="pi"][aria-disabled="true"]', { hasText: 'Look only from this phone' }).waitFor();
    if (!chosen) assert.equal(await page.evaluate(() => document.activeElement?.dataset.machine), 'pi', 'Its row keeps its place and the focus');
    await page.mouse.up();
    await page.keyboard.press('Enter');
    assert.equal(await page.locator('.share-machine[aria-checked="true"]').count(), 0);
    assert.equal((await send.innerText()).trim(), 'Send');
    assert.equal(await send.isDisabled(), true);
    assert.equal(await page.evaluate(() => window.__LEGION_MOCK_SHARE__.sends.length), 0, 'Nothing was sent');
    await shot(page, `phone-cannot-take-files-${chosen ? 'chosen' : 'last'}`);

    await page.locator('.share-machine[data-machine="tower"]').click();
    await send.click();
    assert.deepEqual(await page.evaluate(() => window.__LEGION_MOCK_SHARE__.sends.map((each) => each.machine)), ['tower']);
    await ctx.close();
  }
});

shareTest('a double tap or a held Enter on Send does not cancel what it started', async ({ browser, tracker, errors }) => {
  for (const held of [false, true]) {
    const { ctx, page } = await openShare(browser, tracker, errors);
    await waitForRows(page);
    const send = page.locator('.share-bar .btn.primary');
    const { x, y, width, height } = await send.boundingBox();
    if (held) await send.focus();
    if (!held) await page.mouse.click(x + width / 2, y + height / 2, { clickCount: 6, delay: 10 });
    for (let i = 0; held && i < 6; i += 1) {
      await page.keyboard.down('Enter');
      await page.waitForTimeout(60);
    }
    await page.locator('.share[data-state="sending"], .share[data-state="preparing"], .share[data-state="done"]').waitFor();
    if (held) assert.equal(await page.evaluate(() => document.activeElement?.id), 'share-title');
    await ctx.close();
  }
});

shareTest('Escape answers after a press on plain text', async ({ browser, tracker, errors }) => {
  const { ctx, page } = await openShare(browser, tracker, errors);
  await waitForRows(page);
  await page.locator('.share-summary').click();
  await page.evaluate(() => document.activeElement?.blur());
  await page.keyboard.press('Escape');
  await page.locator('.share').waitFor({ state: 'detached' });
  await ctx.close();
});

shareTest('Back before sending cancels and leaves', async ({ browser, tracker, errors }) => {
  const { ctx, page } = await openShare(browser, tracker, errors);
  await waitForRows(page);
  assert.equal(await page.locator('.share-head .btn').getAttribute('aria-label'), 'Cancel');
  await page.goBack();
  await page.locator('.share').waitFor({ state: 'detached' });
  const calls = await page.evaluate(() => ({ leave: window.__LEGION_MOCK_SHARE__.leaveCalls.length, discards: window.__LEGION_MOCK_SHARE__.discards.length }));
  assert.deepEqual(calls, { leave: 1, discards: 1 });
  await ctx.close();
});

shareTest('Back while sending hides, and the send carries on', async ({ browser, tracker, errors }) => {
  const { ctx, page } = await openShare(browser, tracker, errors);
  await waitForRows(page);
  await page.evaluate(() => window.__LEGION_MOCK_SHARE__.manual(true));
  await page.keyboard.press('Enter');
  await page.locator('.share-card').waitFor();
  assert.ok(await page.evaluate(() => document.activeElement.matches('.share-title')), 'the pressed row is gone, the heading has the focus');
  assert.equal(await page.locator('.share-head .btn').getAttribute('aria-label'), 'Hide');
  await applyState(page, STATES[0][1]);
  await page.locator('.share-live', { hasText: 'Preparing' }).waitFor();
  assert.equal(await page.locator('.share-live').getAttribute('aria-live'), 'polite');
  const bar = page.getByRole('progressbar');
  assert.equal(await bar.getAttribute('aria-valuetext'), '2 of 14 megabytes');
  await applyState(page, 'failed:unreachable');
  await page.locator('.share-live', { hasText: "Couldn't reach pi" }).waitFor();
  assert.equal(await page.locator('.share-live').getAttribute('aria-live'), 'assertive');
  await applyState(page, STATES[1][1]);
  await page.locator('.share-card-title', { hasText: 'Sending to pi' }).waitFor();
  await page.keyboard.press('Escape');
  await page.locator('.share').waitFor({ state: 'detached' });
  const calls = await page.evaluate(() => ({ leave: window.__LEGION_MOCK_SHARE__.leaveCalls.length, discards: window.__LEGION_MOCK_SHARE__.discards.length }));
  assert.deepEqual(calls, { leave: 1, discards: 0 }, 'Hide leaves without dropping the share');
  await ctx.close();
});

shareTest('a cancelled folder says what has arrived, here and in Activity', async ({ browser, tracker, errors }) => {
  const { ctx, page } = await openShare(browser, tracker, errors, { flags: 'shareempty' });
  await page.evaluate(() => {
    window.__LEGION_MOCK_SHARE__.manual(true);
    window.__LEGION_MOCK_SHARE__.deliver({ kind: 'files', items: [{ name: 'Trip', size: 8_000_000, folder: true }] });
  });
  await waitForRows(page);
  await page.locator('.share-bar .btn.primary').click();
  await page.evaluate(() =>
    window.__LEGION_MOCK_SHARE__.patch(0, { state: 'running', phase: 'sending', bytes_done: 4_200_000, missing: { names: [], count: 19, total: 40 } }),
  );
  await page.waitForTimeout(700);
  await page.getByRole('button', { name: 'Cancel' }).click();
  await page.locator('.share-card-title', { hasText: 'Stopped' }).waitFor();
  assert.equal(await page.locator('.share-card-line').innerText(), '21 of 40 were already sent and stay on pi.');
  await page.getByRole('button', { name: 'Done' }).click();
  await page.locator('.share').waitFor({ state: 'detached' });
  await page.evaluate(() => {
    window.location.hash = '#/activity';
  });
  await page.locator('.act', { hasText: 'Upload Trip to pi' }).getByText('21 of 40 sent').waitFor();
  await shot(page, 'phone-activity-in-part');
  await ctx.close();
});

shareTest('a cancel after one folder failed in part offers no retry, which could send nothing any more', async ({ browser, tracker, errors }) => {
  const { ctx, page } = await openShare(browser, tracker, errors, { flags: 'shareempty' });
  await page.evaluate(() => {
    window.__LEGION_MOCK_SHARE__.manual(true);
    const folder = (name) => ({ name, size: 8_000_000, folder: true });
    window.__LEGION_MOCK_SHARE__.deliver({ kind: 'files', items: [folder('Trip'), folder('Work')] });
  });
  await waitForRows(page);
  await page.locator('.share-bar .btn.primary').click();
  await applyState(page, [
    { state: 'failed', error: { code: 'failed', message: 'No.' }, unsent: { names: ['Trip/a'], count: 1, total: 2 } },
    { state: 'running', phase: 'sending', bytes_done: 4_200_000 },
  ]);
  await page.waitForTimeout(700);
  await page.getByRole('button', { name: 'Cancel' }).click();
  await page.locator('.share-card-title', { hasText: 'Stopped' }).waitFor();
  assert.equal(await page.locator('.share-card-line').innerText(), 'What was already sent stays on pi.');
  assert.deepEqual(await page.locator('.share-bar .btn').allInnerTexts(), ['Done']);
  await shot(page, 'phone-stopped-in-part');
  await ctx.close();
});

shareTest('a cancel while the machine is away says what was already sent', async ({ browser, tracker, errors }) => {
  const { ctx, page } = await openShare(browser, tracker, errors);
  await waitForRows(page);
  await page.evaluate(() => window.__LEGION_MOCK_SHARE__.manual(true));
  await page.locator('.share-bar .btn.primary').click();
  await page.locator('.share-card').waitFor();
  const away = { state: 'queued', waiting: true };
  await applyState(page, [FIRST_DONE, away, away]);
  await page.locator('.share-card-title', { hasText: 'Waiting for pi' }).waitFor();
  await page.waitForTimeout(700);
  await page.locator('.share-bar').getByRole('button', { name: 'Cancel' }).click();
  await page.locator('.share-card-title', { hasText: 'Stopped' }).waitFor();
  assert.equal(await page.locator('.share-card-line').innerText(), '1 of 3 were already sent and stay on pi.');
  await ctx.close();
});

shareTest('Change machine does not offer the one that just refused', async ({ browser, tracker, errors }) => {
  const { ctx, page } = await openShare(browser, tracker, errors, { clock: true });
  await waitForRows(page);
  await page.evaluate(() => window.__LEGION_MOCK_SHARE__.outcome('pi', 'denied'));
  await page.locator('.share-bar .btn.primary').click();
  await runSend(page);
  await page.getByRole('button', { name: 'Change machine' }).click();
  await waitForRows(page);
  assert.equal(await page.locator('.share-machine[aria-checked="true"]').count(), 0);
  assert.equal(await page.locator('.share-bar .btn').isDisabled(), true);
  await page.locator('.share-machine[data-machine="tower"]').click();
  await page.locator('.share-bar .btn.primary', { hasText: 'Send to tower' }).click();
  await runSend(page);
  await page.locator('.share-card-title', { hasText: 'Sent to tower' }).waitFor();
  await ctx.close();
});

shareTest('Done remembers the machine, and Show in Files opens the folder', async ({ browser, tracker, errors }) => {
  const { ctx, page } = await openShare(browser, tracker, errors, { clock: true });
  await waitForRows(page);
  await page.locator('.share-machine[data-machine="tower"]').click();
  await page.locator('.share-bar .btn.primary', { hasText: 'Send to tower' }).click();
  await runSend(page);
  await page.locator('.share-card-title', { hasText: 'Sent to tower' }).waitFor({ timeout: 15_000 });
  assert.equal(await page.locator('.share-card-line').innerText(), '3 items, 14 MB in Downloads');
  const remembered = await page.evaluate(() => JSON.parse(localStorage.getItem('legion.share.v1')));
  assert.deepEqual(remembered, { machine: 'tower', dirByMachine: { tower: '~/Downloads' } });
  await page.getByRole('button', { name: 'Show in Files' }).click();
  await page.locator('.share').waitFor({ state: 'detached' });
  await page.waitForFunction(() => window.location.hash.startsWith('#/files/tower/'));
  const leave = await page.evaluate(() => window.__LEGION_MOCK_SHARE__.leaveCalls.length);
  assert.equal(leave, 0, 'Show in Files stays in Legion');

  // The next share preselects the machine last sent to.
  await page.evaluate(() => window.__LEGION_MOCK_SHARE__.deliver());
  await page.locator('.share').waitFor();
  await waitForRows(page);
  assert.equal(await page.locator('.share-machine[aria-checked="true"]').getAttribute('data-machine'), 'tower');
  await ctx.close();
});

shareTest('a name that already exists, and Done', async ({ browser, tracker, errors }) => {
  const { ctx, page } = await openShare(browser, tracker, errors, { flags: 'share1', clock: true });
  await waitForRows(page);
  await page.evaluate(() => window.__LEGION_MOCK_SHARE__.exists('IMG_2041.jpg'));
  await page.locator('.share-bar .btn.primary').click();
  await runSend(page);
  await page.locator('.share-card-title', { hasText: 'Sent to pi' }).waitFor({ timeout: 15_000 });
  assert.equal(await page.locator('.share-card-line').innerText(), 'IMG_2041 (2).jpg in Downloads');
  assert.equal(await page.locator('.share-card-detail').innerText(), 'IMG_2041.jpg already existed there.');
  await shot(page, 'phone-done-renamed');
  await page.getByRole('button', { name: 'Done' }).click();
  await page.locator('.share').waitFor({ state: 'detached' });
  assert.equal(await page.evaluate(() => window.__LEGION_MOCK_SHARE__.leaveCalls.length), 1);
  await ctx.close();
});

shareTest('Retry after an unreachable machine resends the same batch', async ({ browser, tracker, errors }) => {
  const { ctx, page } = await openShare(browser, tracker, errors, { clock: true });
  await waitForRows(page);
  await page.evaluate(() => window.__LEGION_MOCK_SHARE__.outcome('pi', 'unreachable'));
  await page.locator('.share-bar .btn.primary').click();
  await runSend(page);
  await page.locator('.share-card-title', { hasText: "Couldn't reach pi" }).waitFor({ timeout: 15_000 });
  await page.evaluate(() => window.__LEGION_MOCK_SHARE__.outcome('pi', 'done'));
  await page.getByRole('button', { name: 'Try again' }).click();
  await runSend(page);
  await page.locator('.share-card-title', { hasText: 'Sent to pi' }).waitFor({ timeout: 15_000 });
  const sends = await page.evaluate(() => window.__LEGION_MOCK_SHARE__.sends.length);
  assert.equal(sends, 2);
  await ctx.close();
});

// Text and links wait for PR 2.
shareTest('nothing to send, and no machines', async ({ browser, tracker, errors }) => {
  for (const [flags, title, name] of [
    ['sharetext', 'Nothing to send', 'text'],
    ['sharelink', 'Nothing to send', 'link'],
    ['shareempty', 'Nothing to send', 'empty'],
    ['pair,share', 'No machines yet', 'no-machines'],
  ]) {
    tracker.setStep(`empty: ${flags}`);
    const { ctx, page } = await openShare(browser, tracker, errors, { flags });
    await page.locator('.share-card-title', { hasText: title }).waitFor({ timeout: 10_000 });
    assert.equal(await page.locator('.share-head .btn').getAttribute('aria-label'), 'Close');
    assert.equal(await page.getByRole('button', { name: 'Close' }).count(), 1);
    await shot(page, `phone-${name}`);
    await ctx.close();
  }
});

shareTest('over the limit, the notes say what was left out', async ({ browser, tracker, errors }) => {
  const { ctx, page } = await openShare(browser, tracker, errors, { flags: 'sharemany' });
  await waitForRows(page);
  await page.getByText('Only the first 500 items are included. Share the rest again.').waitFor();
  await page.getByText('1 could not be read and will not be sent.').waitFor();
  assert.equal(await page.locator('.share-more').innerText(), 'and 499 more');
  await shot(page, 'phone-many');
  await ctx.close();
});
