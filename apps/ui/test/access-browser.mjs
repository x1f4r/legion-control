// Headless Chromium tests for fingers, keyboards and large text: a press that bounces, where the
// focus goes, where Back leads and what still fits.

import assert from 'node:assert/strict';
import { browserTest, launchBrowser, startStaticUiServer } from './browser-helpers.mjs';

const PHONE = { viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true };
const DESK = { viewport: { width: 1180, height: 760 } };

function accessTest(name, size, run) {
  browserTest(`access: ${name}`, async (_t, tracker) => {
    const server = await startStaticUiServer();
    const browser = await launchBrowser();
    try {
      const page = tracker.attach(await (await browser.newContext(size)).newPage());
      page.setDefaultTimeout(8000);
      await run(page, (hash) => page.goto(`${server.url}/?mock=1${hash}`), tracker);
    } finally {
      await browser.close();
      await server.stop();
    }
  });
}

const settled = (page, hash) => page.waitForFunction((h) => window.location.hash === h, hash);

accessTest('a press that bounces never forces a restart', DESK, async (page, open) => {
  const calls = () =>
    page.evaluate(() =>
      window.__LEGION_MOCK_CALLS__.filter((c) => c.tool === 'power.restart' && !c.args.dry_run).map((c) => Boolean(c.args.force)),
    );
  await open('#/machines/tower');
  await page.locator('.power-button').click();
  await page.getByRole('button', { name: 'Restart', exact: true }).click();
  const go = page.locator('.sheet .btn.danger');
  await go.focus();
  // A held Enter repeats.
  for (let i = 0; i < 10; i += 1) {
    await page.keyboard.down('Enter');
    await page.waitForTimeout(40);
  }
  await page.keyboard.up('Enter');
  await page.locator('.sheet .notice.bad').waitFor();
  assert.deepEqual(await calls(), [false]);
  assert.ok(await page.locator('.sheet .notice.bad').evaluate((el) => el.parentElement === document.activeElement));
  await page.waitForFunction(() => !document.querySelector('.sheet .btn.danger').disabled);
  await page.keyboard.press('Enter');
  assert.deepEqual(await calls(), [false], 'the refusal has the focus, not the button that forces');
  await go.click();
  await page.locator('.sheet').waitFor({ state: 'detached' });
  assert.deepEqual(await calls(), [false, true]);
});

accessTest('arrow keys pass through every section of a machine', DESK, async (page, open) => {
  await open('#/machines/tower');
  await page.getByRole('tab', { name: 'Overview' }).focus();
  for (const name of ['Files', 'Command', 'Services', 'Projects', 'Activity']) {
    await page.keyboard.press('ArrowRight');
    await page.locator('[role=tab][aria-selected=true]', { hasText: name }).waitFor();
    assert.equal(await page.evaluate(() => document.activeElement.textContent.trim()), name);
  }
  await page.getByRole('tab', { name: 'Command' }).click();
  await page.waitForFunction(() => document.activeElement?.getAttribute('aria-label') === 'Command');
});

accessTest('Back leads up, never down again, and the focus returns to the link', PHONE, async (page, open) => {
  await open('#/machines');
  await page.locator('a[href="#/settings"]').first().click();
  for (const id of ['history', 'agents']) {
    const link = page.locator(`main a[href="#/settings/${id}"]`);
    await link.focus();
    await page.keyboard.press('Enter');
    await settled(page, `#/settings/${id}`);
    await page.locator('.top .back').click();
    await settled(page, '#/settings');
    await page.waitForFunction((h) => document.activeElement?.getAttribute('href') === h, `#/settings/${id}`);
  }
  await page.goBack();
  await settled(page, '#/machines');

  // Opened from a link there is nothing to go back to, and still no way down again.
  await open('#/settings/history');
  await page.reload();
  await page.locator('.top .back').click();
  await settled(page, '#/settings');
});

accessTest('moving the focused file hands the focus to its neighbour', DESK, async (page, open) => {
  await open('#/files/tower/~');
  const file = page.locator('a[data-entry-path="/home/me/notes.txt"]');
  await file.focus();
  await page.keyboard.press('Space');
  await page.getByRole('button', { name: 'Send to' }).first().click();
  const sheet = page.locator('.sheet');
  await sheet.getByText('Another folder on this machine').click();
  await sheet.getByRole('button', { name: 'Move', exact: true }).click();
  await sheet.locator('.actions .btn.primary').click();
  await sheet.waitFor({ state: 'detached' });
  await file.waitFor({ state: 'detached' });
  await page.waitForFunction(() => document.activeElement?.dataset.entryPath);
});

accessTest('text at twice the size keeps its words', PHONE, async (page, open, tracker) => {
  for (const hash of ['#/machines/tower', '#/settings', '#/settings/history']) {
    tracker.setStep(hash);
    await open(hash);
    await page.locator('main .seg, main .ov-full').first().waitFor();
    await page.evaluate(() => {
      for (const [k, v] of [['base', 30], ['sub', 26], ['small', 23], ['title', 44], ['heading', 36]]) {
        document.documentElement.style.setProperty(`--text-${k}`, `${v}px`);
      }
    });
    await page.waitForTimeout(200);
    const cut = await page.evaluate(() =>
      [...document.querySelectorAll('main :is(.seg button, .ov-label, .ov-value, .ov-figure, .manage-entry .title, .state)')]
        .filter((el) => el.scrollWidth > el.clientWidth + 1 || el.getBoundingClientRect().right > window.innerWidth + 1)
        .map((el) => el.textContent.trim()),
    );
    assert.deepEqual(cut, [], hash);
    assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth));
  }
});

accessTest('two running jobs have two names to stop', PHONE, async (page, open) => {
  await open('#/machines/tower');
  const stops = page.locator('.act-ctl button');
  await stops.nth(1).waitFor();
  const names = await stops.evaluateAll((list) => list.map((el) => el.getAttribute('aria-label')));
  assert.equal(new Set(names).size, names.length, names.join(', '));
});

accessTest('every accent takes a finger', PHONE, async (page, open) => {
  await open('#/settings');
  await page.locator('.swatch').first().waitFor();
  const sizes = await page.locator('.swatch').evaluateAll((list) => list.map((el) => [el.offsetWidth, el.offsetHeight]));
  assert.ok(sizes.length > 3);
  for (const [w, h] of sizes) assert.ok(w >= 44 && h >= 44, `${w} x ${h}`);
});
