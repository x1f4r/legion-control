import assert from 'node:assert/strict';
import { browserTest, launchBrowser, startStaticUiServer, waitForLayoutSettled } from './browser-helpers.mjs';

browserTest('Files folder shortcuts, mixed-grid paging and touch range selection', async (_t, tracker) => {
  const server = await startStaticUiServer();
  const browser = await launchBrowser();
  const errors = [];
  try {
    const page = tracker.attach(await browser.newPage({ viewport: { width: 1100, height: 720 } }), {
      label: 'folder shortcuts', collectConsole: errors, collectPage: errors,
    });
    const focused = (name) => page.locator(`[data-entry-path][aria-label="${name}"]:focus`).waitFor();
    const picked = () => page.locator('[data-entry-path][aria-checked=true]').count();
    const press = (key) => page.keyboard.press(key);
    const sheet = page.getByRole('dialog');
    await page.goto(`${server.url}/?mock#/files`);
    await page.locator('[data-entry-path][aria-label="Documents"]').waitFor();
    await press('n');
    await focused('notes.txt');
    await press('Space');
    assert.equal(await picked(), 1);
    await press('Meta+a');
    assert.equal(await picked(), await page.locator('[data-entry-path]').count());
    await press('Escape');
    await focused('notes.txt');
    // Capture the first observable selection. A delayed focus effect can overwrite
    // Select All between a user's first interaction and the following text input.
    await page.evaluate(() => {
      const observer = new MutationObserver(() => {
        const input = document.querySelector('.sheet input');
        if (!input) return;
        observer.disconnect();
        window.initialRenameSelection = document.activeElement === input
          ? input.value.slice(input.selectionStart, input.selectionEnd) : null;
      });
      observer.observe(document.body, { childList: true, subtree: true });
    });
    await press('F2');
    const field = sheet.getByLabel('New name');
    await sheet.locator('input:focus').waitFor();
    assert.equal(await field.evaluate((el) => el.value.slice(el.selectionStart, el.selectionEnd)), 'notes');
    assert.equal(await page.evaluate(() => window.initialRenameSelection), 'notes');
    await press('Control+a');
    assert.equal(await picked(), 0);
    await press('Escape');
    await focused('notes.txt');
    await press('Meta+Shift+g');
    await sheet.locator('input:focus').fill('/home/me/Videos/Holiday');
    await press('Enter');
    const cells = page.locator('.grid a.cell');
    await cells.first().waitFor();
    for (const gesture of ['space', 'click']) {
      await press('a');
      await focused('Arrival.mp4');
      await press('Tab');
      await focused('Beach.mp4');
      if (gesture === 'space') await press('Shift+Space');
      else await cells.nth(3).click({ modifiers: ['Shift'] });
      assert.equal(await picked(), gesture === 'space' ? 1 : 2);
      await press('Escape');
      await page.waitForFunction(() => !history.state?.legionFilesSelect);
    }
    await press('a');
    await focused('Arrival.mp4');
    await press('Tab');
    await focused('Beach.mp4');
    await press('Shift+ArrowRight');
    await press('Delete');
    await sheet.getByText('Delete 2 items?').waitFor();
    await press('Shift+Tab');
    assert.ok(await sheet.locator(':focus').count(), 'focus must stay inside Delete');
    await press('Escape');
    await page.waitForFunction(() => !history.state?.legionFilesSheet);
    await press('Control+a');
    assert.equal(await picked(), await page.locator('[data-entry-path]').count());
    await press('Escape');
    await page.waitForFunction(() => !history.state?.legionFilesSelect);
    await cells.first().click({ modifiers: ['Control'] });
    await cells.nth(2).click({ button: 'right' });
    assert.equal(await picked(), 1, 'right-click must not extend the selection');
    await cells.nth(2).click({ modifiers: ['Shift'] });
    assert.equal(await picked(), 3);
    await press('Shift+ArrowLeft');
    assert.equal(await picked(), 2);
    await press('Delete');
    await sheet.getByText('Delete 2 items?').waitFor();
    await page.locator('.sheet:focus').waitFor();
    await press('Escape');
    await sheet.waitFor({ state: 'hidden' });
    assert.equal(await picked(), 2);
    await press('Escape');
    await focused('Arrival.mp4');
    await press('Alt+ArrowUp');
    await focused('Holiday');
    await press('Control+Shift+n');
    await sheet.locator('input:focus').fill('Review');
    await press('Enter');
    await page.locator('[data-entry-path][aria-label="Review"]').waitFor();

    await page.waitForFunction(() => !history.state?.legionFilesSheet);
    tracker.setStep('Delete preview keeps focus across the split view breakpoint');
    await page.goto(`${server.url}/?mock=tech#/files/tower//home/me/Documents`);
    await page.locator('[data-entry-path][aria-label="long-log.txt"]').focus();
    await press('Delete');
    await sheet.getByText('Dry run').click();
    await sheet.locator('.spaced:focus').waitFor();
    await press('Shift+Tab');
    assert.equal(await sheet.locator(':focus').innerText(), 'Cancel');
    await page.setViewportSize({ width: 819, height: 720 });
    await press('Escape');
    await page.locator('header.top h1', { hasText: 'Documents' }).waitFor();
    await focused('long-log.txt');

    tracker.setStep('Reverse a selection across the split view breakpoint');
    await page.waitForFunction(() => !history.state?.legionFilesSheet);
    await press('Shift+ArrowUp');
    await press('Shift+ArrowUp');
    assert.equal(await picked(), 3);
    await focused('Empty');
    await page.setViewportSize({ width: 1100, height: 720 });
    await page.locator('.files-wide-tools.selection-tools').waitFor();
    await focused('Empty');
    await press('Shift+ArrowDown');
    await press('Shift+ArrowDown');
    assert.equal(await picked(), 1);
    await press('Delete');
    await sheet.getByText('Delete long-log.txt?').waitFor();

    tracker.setStep('A refresh invalidates an open delete confirmation if the file disappears');
    await page.evaluate(() => {
      window.__LEGION_MOCK__.vanishPath('tower', '/home/me/Documents/long-log.txt');
      const now = Date.now;
      Date.now = () => now() + 20000;
      window.dispatchEvent(new Event('focus'));
    });
    await sheet.waitFor({ state: 'hidden' });
    await page.waitForFunction(() => !history.state?.legionSheet);
    assert.equal(await page.locator('[aria-label="long-log.txt"]').count(), 0);
    await press('Escape');
    await page.waitForFunction(() => !history.state?.legionFilesSelect);

    tracker.setStep('Selection keeps the same file under the pointer in a scrolled folder');
    await page.goto(`${server.url}/?mock=large#/files/tower//home/me/Archive5000`);
    await page.locator('.vlist-item').first().waitFor();
    const pane = page.locator('.split-right .split-body');
    await pane.evaluate(el => { el.scrollTop = 1500; });
    await waitForLayoutSettled(page);
    const bottom = await pane.locator('a[data-entry-path]').evaluateAll(rows =>
      // Playwright scrolls a row at the very edge into view before it clicks.
      rows.filter(row => row.getBoundingClientRect().bottom <= innerHeight - 8).at(-1).ariaLabel);
    const row = pane.locator(`a[data-entry-path][aria-label="${bottom}"]`);
    const before = await row.boundingBox();
    await row.click({ modifiers: ['Control'] });
    await waitForLayoutSettled(page);
    assert.equal((await row.boundingBox()).y, before.y);
    await press('Escape');
    await page.waitForFunction(() => !history.state?.legionFilesSelect);
    const visit = await page.evaluate(() => history.state.legionFolder);
    for (const selecting of [false, true]) {
      if (selecting) await row.click({ modifiers: ['Control'] });
      await page.locator('.nav a[href="#/activity"]').click();
      await page.locator('.split-right .split-body .vlist-item').first().waitFor({ state: 'detached' });
      await page.goBack();
      await page.waitForFunction(() => Math.abs(document.querySelector('.split-right .split-body')?.scrollTop - 1500) < 1);
      await focused(bottom);
      assert.equal(await page.evaluate(() => history.state.legionFolder), visit);
      assert.equal(await picked(), 0);
    }

    tracker.setStep('A missing folder on another machine cannot select the previous listing');
    await page.evaluate(() => { location.hash = '#/files/pi//home/me/missing'; });
    await page.getByText('It may have been moved, renamed or deleted.').waitFor();
    assert.equal(await page.locator('a[data-entry-path], .folder-select, .folder-pager').count(), 0);
    await page.getByRole('button', { name: 'More', exact: true }).last().click();
    await sheet.waitFor();
    assert.equal(await sheet.getByText('Select', { exact: true }).count(), 0);
    await press('Escape');
    await page.waitForFunction(() => !history.state?.legionFilesSheet);
    await page.goBack();
    await page.waitForFunction(() => document.querySelector('.split-right .split-body')?.scrollTop === 1500);

    tracker.setStep('paging inserts new pictures above the focused row');
    await pane.evaluate(el => { el.scrollTop = 0; });
    await page.getByRole('button', { name: 'Show as grid' }).click();
    await cells.first().focus();
    await press('End');
    await page.locator('.folder-pager', { hasText: '700 of' }).waitFor();
    await focused('item-0200.txt');
    await press('Home');
    await focused('item-0003.jpg');
    await press('Shift+End');
    await page.getByText('700 selected').waitFor();
    await focused('item-0700.txt');
    assert.ok(await page.locator('[data-entry-path]').count() < 150, 'keep offscreen entries virtualized');

    tracker.setStep('touch selection with a range and parent navigation');
    const phone = tracker.attach(await browser.newPage({
      viewport: { width: 360, height: 768 }, isMobile: true, hasTouch: true,
    }), { label: 'touch selection', collectConsole: errors, collectPage: errors });
    await phone.goto(`${server.url}/?mock#/files/tower//home/me/Videos/Holiday/Raw`);
    await phone.locator('.folder-select').waitFor();
    assert.ok(await phone.locator('.folder-trail').evaluate((el) =>
      el.scrollWidth - el.clientWidth - el.scrollLeft < 1), 'the current folder should be visible');
    await phone.getByRole('button', { name: 'Up one folder' }).tap();
    await phone.locator('.folder-select').tap();
    const tiles = phone.locator('.cell');
    await tiles.first().tap();
    await tiles.nth(2).dispatchEvent('pointerdown', { pointerType: 'touch', button: 0 });
    await phone.getByText('3 selected').waitFor();
    await tiles.nth(2).dispatchEvent('pointerup', { pointerType: 'touch', button: 0 });
    await tiles.nth(2).dispatchEvent('click');
    await waitForLayoutSettled(phone);
    assert.equal(await phone.locator('.cell.picked').count(), 3);
    await phone.getByRole('button', { name: 'Stop selecting' }).tap();
    await phone.getByRole('button', { name: 'Up one folder' }).tap();
    await phone.locator('header.top h1', { hasText: 'Videos' }).waitFor();
    assert.deepEqual(errors, []);
  } finally {
    await browser.close();
    await server.stop();
  }
});
