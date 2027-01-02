// Headless Chromium browser tests for Machine Overview, amber warnings, Stop/Force stop,
// minimal machines with no optional meters, and the "Wake it and continue" flow.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import {
  browserTest,
  launchBrowser,
  setTheme,
  startStaticUiServer,
} from './browser-helpers.mjs';

const SHOTS_DIR = process.env.LEGION_MACHINE_SHOTS_DIR || '';

async function captureShot(page, name) {
  if (!SHOTS_DIR) return;
  fs.mkdirSync(SHOTS_DIR, { recursive: true });
  await setTheme(page, 'dark');
  await page.screenshot({ path: path.join(SHOTS_DIR, `${name}-dark.png`) });
  await setTheme(page, 'light');
  await page.screenshot({ path: path.join(SHOTS_DIR, `${name}-light.png`) });
  await setTheme(page, 'dark');
}

const PLAIN_JARGON_RE = /\b(?:PID|PIDs|SIGTERM|SIGKILL|process|processes)\b/i;

browserTest(
  'Machine Overview: no empty meters on minimal machine, Stop then Force stop, amber warnings, and Wake it and continue',
  { timeout: 120_000 },
  async (_t, tracker) => {
    const server = await startStaticUiServer();
    const browser = await launchBrowser();
    const consoleErrors = [];
    const pageErrors = [];

    try {
      // ── 1. Minimal machine reports no optional values -> no empty meters ──────────────────────
      {
        tracker.setStep('minimal machine overview');
        const ctx = await browser.newContext({
          viewport: { width: 412, height: 915 },
          colorScheme: 'dark',
        });
        const page = tracker.attach(await ctx.newPage(), {
          collectConsole: consoleErrors,
          collectPage: pageErrors,
        });

      await page.goto(`${server.url}/?mock=minimal#/machines/pi`, { waitUntil: 'domcontentloaded' });
      await page.getByText('Nothing much is running.').waitFor({ timeout: 10_000 });
      assert.equal(await page.locator('.ov-line, .meter, .trace').count(), 0, 'Minimal machine must render zero empty meters');
      assert.equal(await page.locator('p.label', { hasText: /^Now$/ }).count(), 0, 'Now heading omitted when no rows exist');
      assert.equal(await page.locator('.machine-state').count(), 0, 'Phone already shows state in header subtitle');
      assert.equal(await page.locator('dt', { hasText: 'Status' }).count(), 0, 'About must not repeat Status');
      await captureShot(page, 'phone-minimal-overview');
      await ctx.close();
    }

    // ── 2. Overview busy, Stop -> still_running -> Force stop, plain language, and idle laptop ─
    {
      tracker.setStep('busy overview, stop and force stop');
      const ctx = await browser.newContext({
        viewport: { width: 412, height: 915 },
        colorScheme: 'dark',
      });
      const page = tracker.attach(await ctx.newPage(), {
        collectConsole: consoleErrors,
        collectPage: pageErrors,
      });

      await page.goto(`${server.url}/?mock#/machines/tower`, { waitUntil: 'domcontentloaded' });
      await page.getByText('Using it now').waitFor({ timeout: 10_000 });
      await page.getByText('62% of the processor').waitFor();
      await page.getByText('9.1 GB of graphics memory').waitFor();
      await page.locator('.ov-rows').waitFor();
      await page.getByText('Storage').waitFor();
      assert.equal(await page.locator('.machine-state').count(), 0, 'Phone must not duplicate state under header');

      const overviewText = await page.locator('main.main').innerText();
      assert.equal(PLAIN_JARGON_RE.test(overviewText), false, `Plain mode leaked jargon: ${overviewText}`);
      await captureShot(page, 'phone-overview-busy');

      // Tap rustc -> open program sheet -> verify plain details.
      await page.locator('button.row', { hasText: 'rustc' }).click();
      const sheet = page.locator('.sheet');
      await sheet.waitFor();
      await sheet.getByText('rustc × 12').waitFor();
      await sheet.getByText('Running as').waitFor();
      const sheetText = await sheet.innerText();
      assert.equal(PLAIN_JARGON_RE.test(sheetText), false, `Program sheet leaked jargon: ${sheetText}`);
      await captureShot(page, 'phone-program-sheet');
      await sheet.getByRole('button', { name: 'Close' }).click();
      await sheet.waitFor({ state: 'hidden' });

      // Tap stubborn python3 -> Stop -> confirm -> still_running -> Force stop -> removed!
      await page.locator('button.row', { hasText: 'python3' }).click();
      await sheet.waitFor();
      await sheet.getByRole('button', { name: 'Stop', exact: true }).click();
      await sheet.getByText('Stop python3 on tower? Anything unsaved in it is lost.').waitFor();
      await sheet.getByRole('button', { name: 'Stop python3' }).click();

      await sheet.getByText('python3 is still running.').waitFor({ timeout: 5_000 });
      const stillText = await sheet.innerText();
      assert.equal(PLAIN_JARGON_RE.test(stillText), false, `Still-running sheet leaked jargon: ${stillText}`);
      await captureShot(page, 'phone-program-still-running');

      await sheet.getByRole('button', { name: 'Force stop' }).click();
      await sheet.waitFor({ state: 'hidden', timeout: 5_000 });
      await page.waitForFunction(
        () => !document.body.innerText.includes('9.1 GB of graphics memory'),
        null,
        { timeout: 5_000 },
      );

      // Idle laptop with battery (studio).
      await page.goto(`${server.url}/?mock#/machines/studio`, { waitUntil: 'domcontentloaded' });
      await page.getByText('Battery').waitFor({ timeout: 10_000 });
      await page.getByText('Nothing much is running.').waitFor();
      await captureShot(page, 'phone-overview-idle-laptop');

      await ctx.close();
    }

    // ── 3. Amber words on Machines list and amber meters (phone & desktop) ───────────────────
    {
      tracker.setStep('amber warnings phone and desktop');
      const ctx = await browser.newContext({
        viewport: { width: 412, height: 915 },
        colorScheme: 'dark',
      });
      const page = tracker.attach(await ctx.newPage(), {
        collectConsole: consoleErrors,
        collectPage: pageErrors,
      });

      await page.goto(`${server.url}/?mock=amber#/machines`, { waitUntil: 'domcontentloaded' });
      await tracker.waitForLocator(page.getByText('Running hot'), 'Running hot warning');
      await page.getByText('Battery low').waitFor();
      await page.getByText('Storage almost full').waitFor();
      await page.locator('a.machine', { hasText: 'tower' }).getByText('Storage').waitFor();
      await captureShot(page, 'phone-machines-amber');
      await ctx.close();

      // Desktop 1280x800 split view: busy overview (amber), program sheet, still running, idle laptop, minimal, and wake sheet.
      const deskCtx = await browser.newContext({
        viewport: { width: 1280, height: 800 },
        colorScheme: 'dark',
      });
      const deskPage = tracker.attach(await deskCtx.newPage(), {
        collectConsole: consoleErrors,
        collectPage: pageErrors,
      });

      await deskPage.goto(`${server.url}/?mock=amber#/machines/tower`, { waitUntil: 'domcontentloaded' });
      await deskPage.locator('.ov-strip', { hasText: /running hot/ }).waitFor({ timeout: 10_000 });
      await deskPage.locator('.machine-state', { hasText: 'Busy, on for 11 hours' }).waitFor();
      // Wide is a table: the figure sits in the Processor column, not in a line of words.
      await deskPage.locator('button.ov-prog', { hasText: 'rustc' }).locator('.ov-cell[data-col="cpu"]', { hasText: '62%' }).waitFor();
      await captureShot(deskPage, 'desktop-overview-busy');

      await deskPage.locator('button.row', { hasText: 'rustc' }).click();
      const deskSheet = deskPage.locator('.sheet');
      await deskSheet.waitFor();
      await captureShot(deskPage, 'desktop-program-sheet');
      await deskSheet.getByRole('button', { name: 'Close' }).click();
      await deskSheet.waitFor({ state: 'hidden' });

      await deskPage.locator('button.row', { hasText: 'python3' }).click();
      await deskSheet.waitFor();
      await deskSheet.getByRole('button', { name: 'Stop', exact: true }).click();
      await deskSheet.getByRole('button', { name: 'Stop python3' }).click();
      await deskSheet.getByText('python3 is still running.').waitFor({ timeout: 5_000 });
      await captureShot(deskPage, 'desktop-program-still-running');
      await deskSheet.getByRole('button', { name: 'Close' }).click();
      await deskSheet.waitFor({ state: 'hidden' });
      // The sheet's step back in the history must be over, or it takes the next address away again.
      await deskPage.waitForFunction(() => !history.state);

      await deskPage.goto(`${server.url}/?mock#/machines/studio`, { waitUntil: 'domcontentloaded' });
      await deskPage.getByText('Battery').waitFor({ timeout: 10_000 });
      await deskPage.getByText('Nothing much is running.').waitFor();
      await captureShot(deskPage, 'desktop-overview-idle-laptop');

      await deskPage.goto(`${server.url}/?mock=minimal#/machines/pi`, { waitUntil: 'domcontentloaded' });
      await deskPage.getByText('Nothing much is running.').waitFor({ timeout: 10_000 });
      await captureShot(deskPage, 'desktop-minimal-overview');

      await deskPage.goto(`${server.url}/?mock=wake-ticks=2#/machines/tower`, { waitUntil: 'domcontentloaded' });
      await deskPage.locator('.machine.off a.machine-link', { hasText: 'laptop' }).waitFor({ timeout: 10_000 });
      await deskPage.locator('.machine.off a.machine-link', { hasText: 'laptop' }).click();
      await deskSheet.waitFor();
      await captureShot(deskPage, 'desktop-wake-prompt');
      await deskSheet.getByRole('button', { name: 'Not now' }).click();
      await deskSheet.waitFor({ state: 'hidden' });

      await deskCtx.close();
    }

    // ── 4. Wake it and continue: success, timeout (fake clock), and leaving the screen ───────
    {
      tracker.setStep('wake it and continue flows');
      const ctx = await browser.newContext({
        viewport: { width: 412, height: 915 },
        colorScheme: 'dark',
      });
      const page = tracker.attach(await ctx.newPage(), {
        collectConsole: consoleErrors,
        collectPage: pageErrors,
      });

      // Inject a deterministic controllable clock for the wake controller before the page loads.
      await page.addInitScript(() => {
        let nowMs = 1_000_000;
        let nextId = 1;
        const intervals = new Map();
        window.__LEGION_TEST_WAKE_CLOCK__ = {
          now: () => nowMs,
          setInterval(fn, ms) {
            const id = nextId++;
            const stepMs = Math.max(1, Number(ms) || 1);
            intervals.set(id, { fn, ms: stepMs, nextAt: nowMs + stepMs });
            return id;
          },
          clearInterval(id) {
            intervals.delete(id);
          },
          async advance(ms) {
            const target = nowMs + ms;
            let iterations = 0;
            while (true) {
              if (++iterations > 1000) {
                throw new Error(`Fake wake clock exceeded 1000 ticks advancing ${ms}ms`);
              }
              let soonest = null;
              for (const item of intervals.values()) {
                if (item.nextAt <= target && (!soonest || item.nextAt < soonest.nextAt)) {
                  soonest = item;
                }
              }
              if (!soonest) break;
              nowMs = soonest.nextAt;
              soonest.nextAt += soonest.ms;
              soonest.fn();
              await Promise.resolve();
              await Promise.resolve();
              await new Promise((r) => setTimeout(r, 5));
            }
            nowMs = target;
          },
        };
      });

      // 4a. Wake succeeds after 2 pings and opens laptop's screen.
      await page.goto(`${server.url}/?mock=wake-ticks=2#/machines`, { waitUntil: 'domcontentloaded' });
      await page.locator('.machine.off', { hasText: 'laptop' }).waitFor({ timeout: 10_000 });
      await page.locator('.machine.off a.machine-link', { hasText: 'laptop' }).click();

      const sheet = page.locator('.sheet');
      await sheet.waitFor();
      await sheet.getByRole('heading', { name: 'laptop is off' }).waitFor();
      await sheet.getByText('Then: open laptop').waitFor();
      await captureShot(page, 'phone-wake-prompt');

      await sheet.getByRole('button', { name: 'Wake it and continue' }).click();
      await sheet.getByRole('heading', { name: 'Waking laptop…' }).waitFor();
      await sheet.locator('.wake-elapsed', { hasText: '0:00' }).waitFor();
      await sheet.getByRole('button', { name: 'Stop waiting' }).waitFor();
      await page.evaluate(() => window.__LEGION_TEST_WAKE_CLOCK__.advance(3000));
      await sheet.locator('.wake-elapsed', { hasText: '0:03' }).waitFor();
      await captureShot(page, 'phone-wake-waking');

      // Second 3s tick -> laptop answers -> sheet closes and navigates to laptop Overview!
      await page.evaluate(() => window.__LEGION_TEST_WAKE_CLOCK__.advance(3000));
      await sheet.waitFor({ state: 'hidden', timeout: 5_000 });
      await page.locator('header.top h1', { hasText: 'laptop' }).waitFor({ timeout: 5_000 });

      // 4b. Wake never answers -> 3-minute timeout shows non-redundant body and Try again.
      await page.goto(`${server.url}/?mock=wake-never#/machines`, { waitUntil: 'domcontentloaded' });
      await page.locator('.machine.off a.machine-link', { hasText: 'laptop' }).click();
      await sheet.waitFor();
      await sheet.getByRole('button', { name: 'Wake it and continue' }).click();
      await sheet.getByRole('heading', { name: 'Waking laptop…' }).waitFor();

      await page.evaluate(() => window.__LEGION_TEST_WAKE_CLOCK__.advance(180_000));
      await sheet.getByRole('heading', { name: 'laptop did not answer' }).waitFor({ timeout: 5_000 });
      await sheet
        .getByText('It may need longer than 3 minutes, or waking it may not work.')
        .waitFor({ timeout: 5_000 });
      await sheet.getByRole('button', { name: 'Try again' }).waitFor();
      await captureShot(page, 'phone-wake-timeout');
      await sheet.getByRole('button', { name: 'Not now' }).click();
      await sheet.waitFor({ state: 'hidden' });

      // 4c. Leaving the screen while waiting forgets opening the screen.
      await page.goto(`${server.url}/?mock=wake-ticks=2#/machines`, { waitUntil: 'domcontentloaded' });
      await page.locator('.machine.off a.machine-link', { hasText: 'laptop' }).click();
      await sheet.waitFor();
      await sheet.getByRole('button', { name: 'Wake it and continue' }).click();
      await sheet.getByRole('heading', { name: 'Waking laptop…' }).waitFor();

      // Navigate away to Activity while waiting -> screen navigation is forgotten.
      await page.evaluate(() => { window.location.hash = '#/activity'; });
      await sheet.waitFor({ state: 'hidden', timeout: 5_000 });
      await page.locator('header.top h1', { hasText: 'Activity' }).waitFor();
      await page.evaluate(() => window.__LEGION_TEST_WAKE_CLOCK__.advance(9_000));
      // Still on Activity (did NOT jump to laptop)!
      await page.locator('header.top h1', { hasText: 'Activity' }).waitFor();

      // 4d. Explicit Wake button on Machines list enters waking state directly.
      await page.goto(`${server.url}/?mock=wake-ticks=3#/machines`, { waitUntil: 'domcontentloaded' });
      await page.locator('.machine.off', { hasText: 'laptop' }).getByRole('button', { name: 'Wake' }).click();
      await sheet.waitFor();
      await sheet.getByRole('heading', { name: 'Waking laptop…' }).waitFor();
      await sheet.getByRole('button', { name: 'Stop waiting' }).click();
      await sheet.waitFor({ state: 'hidden' });
      await page.locator('.machine.off', { hasText: 'laptop' }).getByText('Waking…').waitFor();

      // 4e. A command waits where it was typed: once, also after coming back, until it ran.
      const line = page.getByRole('textbox', { name: 'Command' });
      const runs = page.locator('.run-cmd', { hasText: 'echo hello' });
      const advance = (ms) => page.evaluate((n) => window.__LEGION_TEST_WAKE_CLOCK__.advance(n), ms);
      const begin = async () => {
        await page.goto('about:blank');
        await page.goto(`${server.url}/?mock=wake-ticks=2#/machines/laptop/command`, { waitUntil: 'domcontentloaded' });
        await line.fill('echo hello');
        await line.press('Enter');
        await sheet.getByRole('button', { name: 'Wake it and continue' }).click();
        await sheet.getByRole('heading', { name: 'Waking laptop…' }).waitFor();
      };
      const waits = page.getByText('Runs when laptop is on, even if you leave this screen');
      const escape = async () => {
        await page.keyboard.press('Escape');
        await sheet.waitFor({ state: 'hidden' });
        await page.waitForFunction(() => !window.history.state?.legionDialog);
      };
      await begin();
      await escape();
      await waits.waitFor();
      assert.equal(await page.getByRole('button', { name: 'Run', exact: true }).count(), 0);
      await line.press('Enter');
      await page.evaluate(() => { window.location.hash = '#/activity'; });
      await page.locator('header.top h1', { hasText: 'Activity' }).waitFor();
      await page.evaluate(() => { window.location.hash = '#/machines/laptop/command'; });
      await waits.waitFor();
      await captureShot(page, 'phone-wake-command-waits');
      await advance(6_000);
      await runs.waitFor();
      await waits.waitFor({ state: 'hidden' });
      assert.equal(await runs.count(), 1, 'a command that waited must run once');

      // "Stop waiting" and Cancel both call it off.
      for (const how of ['Stop waiting', 'Cancel']) {
        await begin();
        if (how === 'Cancel') await escape();
        await page.getByRole('button', { name: how, exact: true }).click();
        await page.getByRole('button', { name: 'Run', exact: true }).waitFor();
        await advance(9_000);
        assert.equal(await runs.count(), 0, `${how} must call the command off`);
      }

      // 4f. A tool form waits with what was filled in.
      await page.goto('about:blank');
      await page.goto(`${server.url}/?mock=wake-ticks=2#/actions/copy`, { waitUntil: 'domcontentloaded' });
      await page.locator('#arg-to').fill('laptop:/home/me/');
      await page.getByRole('button', { name: 'Run', exact: true }).click();
      await page.locator('#arg-from[aria-invalid="true"]:focus').fill('tower:/home/me/notes.txt');
      assert.equal(await page.locator('.field-err').count(), 0);
      await page.getByRole('button', { name: 'Run', exact: true }).click();
      await sheet.getByRole('button', { name: 'Wake it and continue' }).click();
      await sheet.getByRole('heading', { name: 'Waking laptop…' }).waitFor();
      await escape();
      await waits.waitFor();
      await page.evaluate(() => { window.location.hash = '#/activity'; });
      await waits.waitFor({ state: 'hidden' });
      await page.evaluate(() => { window.location.hash = '#/actions/copy'; });
      await waits.waitFor();
      assert.equal(await page.locator('#arg-from').inputValue(), 'tower:/home/me/notes.txt');
      await advance(6_000);
      await page.locator('dl.kv').first().waitFor();
      await page.getByRole('button', { name: 'Run', exact: true }).waitFor();

      // Cancel there is not a press on the Run that takes its place.
      await page.goto('about:blank');
      await page.goto(`${server.url}/?mock=wake-never#/actions/copy`, { waitUntil: 'domcontentloaded' });
      await page.locator('#arg-from').fill('tower:/home/me/notes.txt');
      await page.locator('#arg-to').fill('laptop:/home/me/');
      await page.getByRole('button', { name: 'Run', exact: true }).click();
      await sheet.getByRole('button', { name: 'Wake it and continue' }).click();
      await sheet.getByRole('heading', { name: 'Waking laptop…' }).waitFor();
      await escape();
      await page.getByRole('button', { name: 'Cancel', exact: true }).click();
      await page.getByRole('button', { name: 'Run', exact: true }).waitFor();
      await page.waitForTimeout(200);
      assert.equal(await sheet.count(), 0, 'Cancel must not start it again');
      // The machine is still waking, so nothing asks whether to wake it.
      await page.getByRole('button', { name: 'Run', exact: true }).click();
      await sheet.getByRole('heading', { name: 'Waking laptop…' }).waitFor();
      await sheet.getByRole('button', { name: 'Stop waiting' }).click();
      await sheet.waitFor({ state: 'hidden' });
      await page.waitForFunction(() => !window.history.state?.legionDialog);
      await page.evaluate(() => { window.location.hash = '#/files'; });
      await page.locator('main .row', { hasText: 'laptop' }).last().click();
      await sheet.getByRole('heading', { name: 'Waking laptop…' }).waitFor();

      await ctx.close();
    }

    assert.deepEqual(consoleErrors, [], `Console errors: ${consoleErrors.join('\n')}`);
    assert.deepEqual(pageErrors, [], `Page errors: ${pageErrors.join('\n')}`);
  } finally {
    await browser.close();
    await server.stop();
  }
},
);
