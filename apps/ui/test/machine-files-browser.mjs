// Headless Chromium tests for the Files tab of a machine: it is the Files screen itself, so what
// works in a folder there works here too.

import assert from 'node:assert/strict';
import { browserTest, launchBrowser, startStaticUiServer } from './browser-helpers.mjs';

const SIZES = {
  phone: { viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true },
  desk: { viewport: { width: 1180, height: 760 } },
};
const TAB = '#/machines/tower/files';
const entry = (page, name) => page.locator(`main a[data-entry-path="/home/me/${name}"]`);
const settled = (page, hash) => page.waitForFunction((h) => window.location.hash === h, hash);
const removed = (page) =>
  page.evaluate(() =>
    window.__LEGION_MOCK_CALLS__.filter((c) => c.tool === 'fs.remove' && !c.args.dry_run).map((c) => c.args.path),
  );

function tabTest(name, sizes, run) {
  for (const size of sizes) {
    browserTest(`machine files: ${name} (${size})`, async (_t, tracker) => {
      const server = await startStaticUiServer();
      const browser = await launchBrowser();
      try {
        const page = tracker.attach(await (await browser.newContext(SIZES[size])).newPage());
        page.setDefaultTimeout(8000);
        const open = async (hash) => {
          // A change of the hash alone would keep the page and its menus.
          await page.goto('about:blank');
          await page.goto(`${server.url}/?mock=multi${hash}`);
          await page.locator('main a[data-entry-path]').first().waitFor();
        };
        await run(page, open, size);
      } finally {
        await browser.close();
        await server.stop();
      }
    });
  }
}

/** Opens the menu of an item the way this size does, and returns what it offers. */
async function itemMenu(page, name, size) {
  const row = entry(page, name);
  await row.waitFor();
  if (size === 'phone') await page.getByRole('button', { name: `Options for ${name}` }).click();
  else await row.click({ button: 'right' });
  await page.locator('.sheet.files-menu').waitFor();
  return menuLabels(page);
}

const menuLabels = (page) =>
  page.locator('.sheet.files-menu .row').evaluateAll((rows) => rows.map((row) => row.textContent.trim()));

async function closeMenu(page) {
  await page.keyboard.press('Escape');
  await page.locator('.sheet').waitFor({ state: 'detached' });
}

tabTest('the menus offer what Files offers', ['phone', 'desk'], async (page, open, size) => {
  const seen = [];
  for (const hash of ['#/files/tower/~', TAB]) {
    await open(hash);
    const menus = {};
    for (const name of ['docs', 'notes.txt']) {
      menus[name] = await itemMenu(page, name, size);
      await closeMenu(page);
    }
    await page.getByRole('button', { name: 'More', exact: true }).click();
    await page.locator('.sheet.files-menu').waitFor();
    menus.folder = await menuLabels(page);
    await closeMenu(page);
    seen.push(menus);
  }
  assert.deepEqual(seen[1], seen[0]);
  for (const label of ['Send to', 'Select', 'Star', 'Rename', 'Copy path', 'Delete']) {
    assert.ok(seen[1].docs.includes(label), `${label} in ${seen[1].docs.join(', ')}`);
  }
  assert.ok(seen[1].folder.includes('Go to folder'), seen[1].folder.join(', '));
});

tabTest('files are selected, and Back stops selecting', ['phone', 'desk'], async (page, open, size) => {
  await open(TAB);
  await itemMenu(page, 'notes.txt', size);
  await page.locator('.sheet').getByRole('button', { name: 'Select', exact: true }).click();
  const title = page.locator(size === 'phone' ? 'header.top h1' : '.selection-count');
  const actions = page.locator(size === 'phone' ? '.dock .bar4 button' : '.folder-head .bar4 button');
  await title.filter({ hasText: /^1 selected/ }).waitFor();
  await entry(page, 'docs').click();
  await title.filter({ hasText: /^2 selected/ }).waitFor();
  assert.deepEqual(
    (await actions.allTextContents()).map((text) => text.trim()),
    ['Send to', 'Download', 'Star', 'Delete'],
  );
  assert.equal(await page.locator('.bar4').count(), 1);
  await page.getByRole('button', { name: 'Select all' }).click();
  await page.getByRole('button', { name: 'Deselect all' }).waitFor();
  assert.equal(await page.locator('main [aria-checked="true"]').count(), await page.locator('main [aria-checked]').count());

  await page.goBack();
  await page.locator('main [aria-checked]').first().waitFor({ state: 'detached' });
  assert.equal(await page.evaluate(() => window.location.hash), TAB);
  await page.getByRole('tab', { name: 'Files' }).waitFor();

  await page.locator('.folder-select').click();
  await page.getByRole('button', { name: 'Stop selecting' }).click();
  await page.locator('main [aria-checked]').first().waitFor({ state: 'detached' });
  assert.equal(await page.evaluate(() => window.location.hash), TAB);
});

tabTest('a file is renamed', ['phone', 'desk'], async (page, open, size) => {
  await open(TAB);
  if (size === 'phone') {
    await itemMenu(page, 'notes.txt', size);
    await page.locator('.sheet').getByRole('button', { name: 'Rename' }).click();
  } else {
    await entry(page, 'notes.txt').focus();
    await page.keyboard.press('F2');
  }
  await page.locator('.sheet input').fill('plans.txt');
  await page.locator('.sheet .btn.primary').click();
  await entry(page, 'plans.txt').waitFor();
  await entry(page, 'notes.txt').waitFor({ state: 'detached' });
  assert.equal(await page.evaluate(() => window.location.hash), TAB);
});

tabTest('files are deleted', ['phone', 'desk'], async (page, open, size) => {
  await open(TAB);
  if (size === 'phone') {
    await page.locator('.folder-select').click();
    await entry(page, 'docs').click();
    await entry(page, 'notes.txt').click();
    await page.locator('.dock').getByRole('button', { name: 'Delete' }).click();
  } else {
    await entry(page, 'notes.txt').focus();
    await page.keyboard.press('Delete');
  }
  await page.locator('.sheet .btn.danger').click();
  await entry(page, 'notes.txt').waitFor({ state: 'detached' });
  await page.locator('.sheet').waitFor({ state: 'detached' });
  assert.deepEqual(await removed(page), size === 'phone' ? ['/home/me/docs', '/home/me/notes.txt'] : ['/home/me/notes.txt']);
  await page.getByRole('tab', { name: 'Files' }).waitFor();
  assert.equal(await page.evaluate(() => window.location.hash), TAB);
});

tabTest('Back from a folder and from a file leads to the tab', ['phone', 'desk'], async (page, open) => {
  await open(TAB);
  await entry(page, 'docs').click();
  await settled(page, '#/files/tower//home/me/docs');
  await page.goBack();
  await settled(page, TAB);
  await entry(page, 'notes.txt').click();
  await page.locator('.viewer').waitFor();
  await page.keyboard.press('Escape');
  await page.locator('.viewer').waitFor({ state: 'detached' });
  await settled(page, TAB);
  await entry(page, 'notes.txt').waitFor();
});

tabTest('leaving while files are selected leaves nothing behind in history', ['desk'], async (page, open) => {
  await open('#/machines/pi/files');
  await page.locator('.fleet a[href="#/machines/tower"], main a[href="#/machines/tower"]').first().click();
  await page.getByRole('tab', { name: 'Files' }).click();
  await settled(page, TAB);
  await entry(page, 'docs').waitFor();
  await page.locator('.folder-select').click();
  await page.locator('.selection-tools').waitFor();
  // Two quick arrows: the second comes before the first has left the selection.
  await page.getByRole('tab', { name: 'Files' }).focus();
  await page.evaluate(() => {
    for (let i = 0; i < 2; i += 1) {
      document.activeElement.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowRight', bubbles: true, cancelable: true }));
    }
  });
  await settled(page, '#/machines/tower/services');
  assert.equal(await page.evaluate(() => document.activeElement.textContent.trim()), 'Services');
  await page.goBack();
  await settled(page, '#/machines/pi/files');
});

tabTest('the tools stay in reach in a long folder', ['desk'], async (page, open) => {
  await page.setViewportSize({ width: 1180, height: 380 });
  await open(TAB);
  await entry(page, 'docs').focus();
  await page.keyboard.press('End');
  const head = page.locator('.folder-head');
  const bottom = () => head.evaluate((el) => el.getBoundingClientRect().bottom);
  const at = await bottom();
  assert.ok(await page.locator('.split-right .split-body').evaluate((el) => el.scrollTop > 40), 'the folder scrolls');
  assert.equal(await page.evaluate(() => document.activeElement.dataset.entryPath), '/home/me/notes.txt');
  for (let i = 0; i < 8; i += 1) {
    await page.keyboard.press('ArrowUp');
    const top = await page.evaluate(() => document.activeElement.getBoundingClientRect().top);
    assert.ok(top >= (await bottom()) - 1, `row at ${top} under the tools at ${at}`);
  }
});
