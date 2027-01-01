import assert from 'node:assert/strict';
import { browserTest, launchBrowser, startStaticUiServer, waitForLayoutSettled } from './browser-helpers.mjs';

browserTest('Shell: Jump to, keyboard and Back, filters and stable folder controls', async (_t, tracker) => {
  const server = await startStaticUiServer();
  const browser = await launchBrowser();
  try {
    for (const width of [390, 820, 1440]) {
      const touch = width !== 1440;
      const page = tracker.attach(await browser.newPage({
        viewport: { width, height: width === 820 ? 390 : 800 }, hasTouch: touch, isMobile: touch,
      }), { label: 'shell ' + width });
      await page.goto(server.url + '/?mock#/machines');
      await page.locator('a.machine').first().waitFor();
      const jump = page.getByRole('button', { name: 'Jump to', exact: true });
      const field = page.getByRole('combobox', { name: 'Jump to' });
      await jump.click();
      await field.fill('xyznoresult');
      await page.locator('.jump [role=status]').waitFor();
      await page.evaluate(() => history.back());
      await field.waitFor({ state: 'detached' });
      assert.equal(new URL(page.url()).hash, '#/machines');
      await jump.click();
      await field.press('Escape');
      await page.waitForFunction(() => !document.querySelector('.jump') && !history.state?.legionJump);
      if (width >= 820) {
        // A handful of machines is seen at a glance. Only a long list gets a filter.
        const filter = page.getByLabel('Filter machines');
        assert.equal(await filter.count(), 0);
        await page.goto(server.url + '/?mock=longlist#/machines');
        await filter.fill('studio');
        assert.equal(await page.locator('a.machine').count(), 1);
        await filter.press('Enter');
        await page.locator('.split-right .pane-title', { hasText: 'studio' }).waitFor();
        await page.goto(server.url + '/?mock#/machines/studio');
        await page.getByRole('tab', { name: 'Overview' }).press('End');
        await page.locator('[role=tab][aria-selected=true]', { hasText: 'Activity' }).waitFor();
        await page.keyboard.press('Control+k');
      } else {
        await jump.tap();
      }
      await field.waitFor();
      // A late hashchange from the tab switch can arrive after the dialog opens.
      await page.evaluate(() => window.dispatchEvent(new HashChangeEvent('hashchange')));
      await waitForLayoutSettled(page);
      assert.ok(await field.isVisible(), 'A pending route notification must not dismiss Jump to');
      await field.fill('tower reboot');
      await page.getByRole('option', { name: 'Restart tower', exact: true }).waitFor();
      await field.fill('tower files');
      assert.deepEqual(await page.getByRole('option').allInnerTexts(), [
        'Files on tower',
        'Search files for “tower files”',
      ]);
      await field.press('Enter');
      await page.locator('.folder-trail').waitFor();
      assert.match(new URL(page.url()).hash, /^#\/files\/tower\//);
      await page.goBack();
      await page.locator('a.machine').first().waitFor();
      assert.equal(await page.locator('dialog[open]').count(), 0);

      await page.goto(server.url + '/?mock#/files/tower//home/me/Videos/Holiday');
      const movie = page.locator('.grid a.cell[aria-label="Arrival.mp4"]');
      await movie.waitFor();
      const anchor = async () => {
        await waitForLayoutSettled(page);
        const { x, y, width, height } = await movie.boundingBox();
        return [x, y, width, height];
      };
      const initial = await anchor();
      await page.locator('.folder-select').click();
      await movie.click();
      await page.getByText('1 selected', { exact: false }).first().waitFor();
      assert.deepEqual(await anchor(), initial, 'Selecting must not move files at ' + width);
      await page.getByRole('button', { name: 'Stop selecting' }).click();
      await page.locator('.folder-select').waitFor();
      await movie.dispatchEvent('contextmenu');
      await page.locator('.sheet .row', { hasText: 'Rename' }).click();
      await page.getByLabel('New name').fill('Arrival-cut.mp4');
      await page.locator('.sheet button[type=submit]').click();
      const toast = page.locator('.toast-banner');
      await toast.waitFor();
      const renamed = page.locator('.grid a.cell[aria-label="Arrival-cut.mp4"]');
      await renamed.waitFor();
      // Its picture comes in meanwhile, and the square is then 1/64 px lower.
      const place = async () => Object.values(await renamed.boundingBox()).map(Math.round);
      const withToast = await place();
      await toast.getByLabel('Dismiss').click();
      await waitForLayoutSettled(page);
      assert.deepEqual(await place(), withToast, 'Dismissal must not move files at ' + width);
      await page.close();
    }
  } finally {
    await browser.close();
    await server.stop();
  }
});
