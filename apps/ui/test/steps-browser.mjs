// A sheet or screen with an inner step: every way back takes one step, keeps what was chosen, and
// leaves nothing behind in the history.

import assert from 'node:assert/strict';
import { browserTest, launchBrowser, startStaticUiServer } from './browser-helpers.mjs';

const at = (page) => page.evaluate(() => window.navigation.currentEntry.index);
const reach = (page, index) => page.waitForFunction((i) => window.navigation.currentEntry.index === i, index);

function stepTest(name, options, fn) {
  browserTest(name, async (_t, tracker) => {
    const server = await startStaticUiServer();
    const browser = await launchBrowser();
    const errors = [];
    try {
      const page = tracker.attach(await browser.newPage({ viewport: { width: 1100, height: 720 }, ...options }), {
        label: name, collectConsole: errors, collectPage: errors,
      });
      await fn(page, server.url);
      assert.deepEqual(errors, []);
    } finally {
      await browser.close();
      await server.stop();
    }
  });
}

stepTest('choosing the folder in Send to is a step of its own', {}, async (page, url) => {
  await page.goto(`${url}/?mock=multi#/files`);
  await page.evaluate(() => { location.hash = '#/files/tower/~'; });
  const file = page.locator('[data-entry-path][aria-label="notes.txt"]');
  await file.click({ button: 'right' });
  const sheet = page.locator('.sheet');
  await sheet.getByText('Send to', { exact: true }).click();
  const change = sheet.locator('[data-step="folder"]');
  const chosen = sheet.locator('[role="radio"][aria-checked="true"]');
  await sheet.getByRole('radio', { name: /^pi/ }).click();
  const base = (await at(page)) - 1;

  for (const back of [() => page.goBack(), () => page.keyboard.press('Escape'), () => sheet.getByRole('button', { name: 'Back' }).click()]) {
    await change.click();
    await sheet.getByRole('heading', { name: 'Folder on pi' }).waitFor();
    await reach(page, base + 2);
    await back();
    await page.locator('.sheet [data-step="folder"]:focus').waitFor();
    await reach(page, base + 1);
    assert.match(await chosen.innerText(), /^pi/);
  }

  // A chosen folder stays chosen, also after looking further and going back.
  await sheet.getByRole('radio', { name: /^tower/ }).click();
  await change.click();
  const inside = sheet.locator('.row:has(.chev)').first();
  const folder = await inside.getAttribute('aria-label');
  await inside.click();
  await sheet.getByRole('button', { name: `Use ${folder}` }).click();
  await change.filter({ hasText: folder }).click();
  await reach(page, base + 2);
  await page.goBack();
  await change.filter({ hasText: folder }).waitFor();

  // Closed from the step, both entries are gone.
  await change.click();
  await reach(page, base + 2);
  await page.mouse.click(5, 5);
  await sheet.waitFor({ state: 'detached' });
  await reach(page, base);
  await page.goBack();
  await page.waitForFunction(() => location.hash === '#/files');
});

stepTest('stopping a program asks in a step of its own', {}, async (page, url) => {
  await page.goto(`${url}/?mock=multi#/machines`);
  await page.evaluate(() => { location.hash = '#/machines/tower'; });
  await page.locator('button.row', { hasText: 'python3' }).click();
  const sheet = page.locator('.sheet');
  const base = (await at(page)) - 1;
  for (const back of [() => page.goBack(), () => page.keyboard.press('Escape')]) {
    await sheet.getByRole('button', { name: 'Stop', exact: true }).click();
    await sheet.getByText('Anything unsaved in it is lost.').waitFor();
    await reach(page, base + 2);
    await back();
    await page.locator('.sheet [data-step="confirm"]:focus').waitFor();
    await reach(page, base + 1);
  }
  await sheet.getByRole('button', { name: 'Stop', exact: true }).click();
  await reach(page, base + 2);
  await page.mouse.click(5, 5);
  await sheet.waitFor({ state: 'detached' });
  await reach(page, base);

  // Closed from the question, a program leads back to all of them, and one step back closes those.
  await page.getByRole('button', { name: 'All programs' }).click();
  await sheet.locator('button.row', { hasText: 'python3' }).click();
  await sheet.getByRole('button', { name: 'Stop', exact: true }).click();
  await reach(page, base + 2);
  await page.mouse.click(5, 5);
  await sheet.getByRole('heading', { name: 'All programs' }).waitFor();
  await page.goBack();
  await sheet.waitFor({ state: 'detached' });
  await reach(page, base);
});

stepTest('Back closes the menu of an open file, not the file', {}, async (page, url) => {
  await page.goto(`${url}/?mock=multi#/files/tower//home/me/Videos/Holiday`);
  await page.locator('a[aria-label="Arrival.mp4"]').click();
  const more = page.locator('.viewer').getByRole('button', { name: 'More options' });
  const sheet = page.locator('.sheet');
  await more.click();
  await sheet.waitFor();
  const base = (await at(page)) - 1;
  await page.goBack();
  await sheet.waitFor({ state: 'detached' });
  await more.click();

  // What it opens takes its place, so deleting still ends in the folder.
  await sheet.getByText('Rename', { exact: true }).click();
  await sheet.getByLabel('New name').waitFor();
  assert.equal(await at(page), base + 1);
  await page.keyboard.press('Escape');
  await sheet.waitFor({ state: 'detached' });
  await reach(page, base);
  await more.click();
  await sheet.getByText('Delete', { exact: true }).click();
  await sheet.getByRole('button', { name: 'Delete' }).click();
  await page.locator('.viewer').waitFor({ state: 'detached' });
  await reach(page, base - 1);

  // The next song takes over while the menu lies over it.
  await page.evaluate(() => { location.hash = '#/files/tower//home/me/Music/Album'; });
  await page.locator('[data-entry-path]', { hasText: 'Morning Light' }).click();
  await page.locator('.music-top').getByRole('button', { name: 'More options' }).click();
  await sheet.waitFor();
  await page.evaluate(() => document.querySelector('audio[data-legion-music-audio]').dispatchEvent(new Event('ended')));
  await page.locator('.music-title', { hasText: 'Rain on Glass' }).waitFor();
  await page.goBack();
  await sheet.waitFor({ state: 'detached' });
  await page.waitForTimeout(200);
  assert.match(await page.evaluate(() => decodeURIComponent(location.hash)), /Rain.on.Glass/);
  assert.match(await page.locator('.music-title').innerText(), /Rain on Glass/);

  // And gives its place back.
  await page.locator('.music-top').getByRole('button', { name: 'More options' }).click();
  await sheet.waitFor();
  await page.evaluate(() => document.querySelector('audio[data-legion-music-audio]').dispatchEvent(new Event('ended')));
  await page.locator('.music-title', { hasNotText: 'Rain on Glass' }).waitFor();
  await page.evaluate(() => document.querySelector('.viewer button[aria-label^="Previous"]').click());
  await page.locator('.music-title', { hasText: 'Rain on Glass' }).waitFor();
  await page.goBack();
  await sheet.waitFor({ state: 'detached' });
  await page.waitForTimeout(200);
  assert.match(await page.evaluate(() => decodeURIComponent(location.hash)), /Rain.on.Glass/);

  // And while the folder is chosen where a song goes, two entries above it.
  await page.locator('.music-top').getByRole('button', { name: 'More options' }).click();
  await sheet.getByText('Send to', { exact: true }).click();
  await sheet.locator('[data-step="folder"]').click();
  await sheet.getByRole('heading', { name: /^Folder on/ }).waitFor();
  await page.evaluate(() => document.querySelector('audio[data-legion-music-audio]').dispatchEvent(new Event('ended')));
  await page.locator('.music-title', { hasNotText: 'Rain on Glass' }).waitFor();
  const song = await page.locator('.music-title').innerText();
  await page.goBack();
  await sheet.locator('[data-step="folder"]').waitFor();
  await page.goBack();
  await sheet.waitFor({ state: 'detached' });
  await page.waitForTimeout(200);
  assert.equal(await page.locator('.music-title').innerText(), song);
});

stepTest('Back from a playback setting goes to the list, and a choice closes both', {}, async (page, url) => {
  await page.goto(`${url}/?mock=multi#/files/tower//home/me/Videos/Holiday`);
  await page.locator('a[aria-label="Arrival.mp4"]').click();
  const gear = page.getByRole('button', { name: 'Playback settings', exact: true });
  const sheet = page.locator('.video-settings');
  await gear.click();
  await sheet.waitFor();
  const base = (await at(page)) - 1;
  await sheet.locator('[data-step="sleep"]').click();
  await reach(page, base + 2);
  await page.goBack();
  await sheet.locator('[data-step="sleep"]').waitFor();
  // Twice in a row, faster than a step leaves its entry.
  for (let i = 0; i < 6; i += 1) {
    await sheet.locator('[data-step="sleep"]').click();
    await reach(page, base + 2);
    await page.keyboard.press('Escape');
    await page.keyboard.press('Escape');
    await sheet.waitFor({ state: 'detached' });
    await reach(page, base);
    await gear.click();
    await reach(page, base + 1);
  }
  await sheet.locator('[data-step="sleep"]').click();
  await reach(page, base + 2);
  await sheet.getByText('5 minutes', { exact: true }).click();
  await sheet.waitFor({ state: 'detached' });
  await reach(page, base);
  await page.goBack();
  await page.locator('.viewer').waitFor({ state: 'detached' });
});

stepTest('choosing another machine for a share leads back to what went wrong', { viewport: { width: 412, height: 915 }, hasTouch: true }, async (page, url) => {
  await page.goto(`${url}/?mock=multi,share#/machines`);
  await page.locator('.share-machine').first().waitFor();
  const base = (await at(page)) - 1;
  await page.evaluate(() => window.__LEGION_MOCK_SHARE__.outcome('pi', 'denied'));
  await page.locator('.share-machine[data-machine="pi"]').click();
  await page.locator('.share-bar .btn.primary').click();
  const refused = page.locator('.share-card-title', { hasText: "can't add files" });
  await refused.waitFor();
  for (const back of [() => page.goBack(), () => page.keyboard.press('Escape'), () => page.locator('.share-head').getByRole('button', { name: 'Back' }).click()]) {
    await page.getByRole('button', { name: 'Change machine' }).click();
    await page.locator('.share-machine').first().waitFor();
    await reach(page, base + 2);
    await back();
    await refused.waitFor();
    await reach(page, base + 1);
  }
  await page.getByRole('button', { name: 'Change machine' }).click();
  await page.locator('.share-machine[data-machine="tower"]').click();
  await page.locator('.share-bar .btn.primary', { hasText: 'Send to tower' }).click();
  await reach(page, base + 1);
  await page.getByRole('button', { name: 'Done' }).click({ timeout: 20_000 });
  await page.locator('.share').waitFor({ state: 'detached' });
  await reach(page, base);
});
