// Contrast themes of Windows (forced colours): the system drops backgrounds and shadows, so what is
// chosen, what is on and how full something is must still be seen.

import assert from 'node:assert/strict';
import { browserTest, launchBrowser, startStaticUiServer } from './browser-helpers.mjs';

browserTest('a contrast theme still shows what is chosen, on and full', async () => {
  const server = await startStaticUiServer();
  const browser = await launchBrowser();
  try {
    for (const colorScheme of ['dark', 'light']) {
      const context = await browser.newContext({
        viewport: { width: 1180, height: 760 },
        colorScheme,
        forcedColors: 'active',
      });
      const page = await context.newPage();
      // Two elements that differ only in state must not look alike, and text must stand out.
      const look = (selector, pseudo = null) =>
        page.locator(selector).first().evaluate((node, after) => {
          const style = getComputedStyle(node, after);
          return { ground: style.backgroundColor, ink: style.color, outline: style.outlineStyle };
        }, pseudo);

      await page.goto(`${server.url}/?mock=multi#/settings/appearance`);
      await page.locator('.seg button').first().waitFor();
      const canvas = (await look('body')).ground;
      const chosen = await look('.seg button[aria-pressed="true"]');
      assert.notEqual(chosen.ground, (await look('.seg button[aria-pressed="false"]')).ground, colorScheme);
      assert.notEqual(chosen.ground, chosen.ink, colorScheme);
      assert.equal(
        await page.locator('.seg button[aria-pressed="true"]').first()
          .evaluate((node) => getComputedStyle(node).getPropertyValue('forced-color-adjust')),
        'none',
        'the system would paint a plate behind the text',
      );
      const off = await look('.switch input:not(:checked)');
      await page.locator('.switch input').first().click();
      await page.evaluate(() => Promise.all(document.getAnimations().map((a) => a.finished)));
      const on = await look('.switch input:checked');
      assert.notEqual(on.ground, off.ground, colorScheme);
      assert.notEqual(on.ground, (await look('.switch input:checked', '::after')).ground, colorScheme);
      const swatches = await page.locator('.swatch').evaluateAll((nodes) =>
        nodes.map((node) => getComputedStyle(node).backgroundColor));
      assert.equal(new Set(swatches).size, swatches.length, 'every accent shows its own colour');
      assert.notEqual((await look('.swatch[aria-pressed="true"]')).outline, 'none');

      await page.goto(`${server.url}/?mock=multi#/machines/tower`);
      await page.locator('.meter i').first().waitFor();
      assert.notEqual((await look('.meter i')).ground, (await look('.meter')).ground, colorScheme);
      assert.notEqual((await look('.nav a[aria-current="page"]')).ground, canvas, colorScheme);
      assert.notEqual((await look('.machine.selected')).outline, 'none');
      assert.notEqual((await look('.dot:not(.off, .asking)')).ground, canvas, colorScheme);

      // Full and nearly full ones have colours of their own.
      await page.goto('about:blank');
      await page.goto(`${server.url}/?mock=amber#/machines/pi`);
      await page.locator('.meter:is(.warn, .high, .full) i').first().waitFor();
      for (const fill of await page.locator('.meter i').evaluateAll((nodes) =>
        nodes.map((node) => getComputedStyle(node).backgroundColor))) assert.notEqual(fill, canvas, colorScheme);
      await context.close();
    }
  } finally {
    await browser.close();
    await server.stop();
  }
});
