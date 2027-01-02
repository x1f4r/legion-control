// Headless Chromium tests for the Files tab (full mock, old-node degradation, 5 000-entry paging,
// non-blocking transfers, media playback & seeking, history back stepping, and reference screenshots).

import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { SAMPLE_PNG_BASE64, SAMPLE_VIDEO_WEBM_BASE64 } from '../link/mock-media.js';
import {
  browserTest,
  holdAnswer,
  launchBrowser,
  letAnswer,
  seekAndWait,
  setTheme,
  startStaticUiServer,
  waitForLayoutSettled,
  waitForMediaReady,
} from './browser-helpers.mjs';

const FILES_SHOTS_DIR = process.env.LEGION_FILES_SHOTS_DIR || '';
const OLD_SHOTS_DIR = process.env.LEGION_OLD_SHOTS_DIR || '';

async function maybeFilesShot(page, name, { alsoLight = false } = {}) {
  if (!FILES_SHOTS_DIR) return;
  fs.mkdirSync(FILES_SHOTS_DIR, { recursive: true });
  await setTheme(page, 'dark');
  await page.screenshot({ path: path.join(FILES_SHOTS_DIR, `${name}-dark.png`) });
  if (alsoLight) {
    await setTheme(page, 'light');
    await page.screenshot({ path: path.join(FILES_SHOTS_DIR, `${name}-light.png`) });
    await setTheme(page, 'dark');
  }
}

async function dispatchSwipe(page, selector, { startX, startY, endX, endY }) {
  await page
    .locator(selector)
    .first()
    .evaluate(
      (target, { sx, sy, ex, ey }) => {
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
      { sx: startX, sy: startY, ex: endX, ey: endY },
    );
  await waitForLayoutSettled(page, 2);
}

const CATALOG_TOOL_RE =
  /\b(?:power|fs|fav|sync|exec|job|svc|proj|fleet|sys|meta|device|token|config|net|env)\.[a-z_]+\b/g;

async function assertNoToolNames(page, label) {
  const text = await page.locator('body').innerText();
  const matches = [...new Set(text.match(CATALOG_TOOL_RE) || [])];
  assert.deepEqual(matches, [], `Tool name(s) leaked in plain mode (${label}): ${matches.join(', ')}`);
}

/** One part of the Files tab in a context of its own, with no console or page error at the end. */
function filesTabTest(name, viewport, run) {
  browserTest(`Files tab: ${name}`, { timeout: 120_000 }, async (_t, tracker) => {
    const server = await startStaticUiServer();
    const browser = await launchBrowser({ autoplay: true });
    const consoleErrors = [];
    const pageErrors = [];

    try {
      const ctx = await browser.newContext({ viewport, colorScheme: 'dark' });
      const page = tracker.attach(await ctx.newPage(), {
        label: `${viewport.width}x${viewport.height}`,
        collectConsole: consoleErrors,
        collectPage: pageErrors,
      });
      await run({ server, page, tracker });
      await ctx.close();
      assert.deepEqual(pageErrors, [], `Uncaught page errors: ${pageErrors.join('\n')}`);
      assert.deepEqual(consoleErrors, [], `Console/CSP errors: ${consoleErrors.join('\n')}`);
    } finally {
      await browser.close();
      await server.stop();
    }
  });
}

const PHONE = { width: 390, height: 844 };

/** Opens Holiday, which defaults to a grid, as a list. */
async function openHolidayAsList(page, server) {
  await page.goto(`${server.url}/?mock#/files/tower//home/me/Videos/Holiday`, { waitUntil: 'domcontentloaded' });
  await page.locator('.dock button[aria-label="Show as list"]').click();
  await page.locator('.list a.row', { hasText: 'IMG_2041.jpg' }).waitFor();
}

filesTabTest(
  'first screen, three folders deep and back, and a reload on a deep address',
  PHONE,
  async ({ server, page }) => {
    // 1. Start on Machines, open Files 4th tab, inspect Files first screen.
    await page.goto(`${server.url}/?mock#/machines`, { waitUntil: 'domcontentloaded' });
    await page.getByText('3 are on, 2 are off').waitFor();
    assert.equal(await page.locator('nav.nav a').count(), 3);
    await page.locator('nav.nav a', { hasText: 'Files' }).click();
    await page.locator('header.top h1', { hasText: 'Files' }).waitFor();
    await page.getByText('Pinned').waitFor();
    await page.getByText('Kept in sync').waitFor();
    await page.locator('.tile', { hasText: 'Photos' }).waitFor();
    await page.locator('.tile', { hasText: 'Passport.pdf' }).waitFor();
    // Machine dots in Files mean on or off only (no amber busy dot).
    assert.equal(await page.locator('.dot.busy').count(), 0, 'Files home must not show amber busy dots');
    await assertNoToolNames(page, 'files home');
    await maybeFilesShot(page, '01-files-home', { alsoLight: true });

    // 2. Walk 3 folders deep: tower (Home) -> Videos -> Holiday.
    await page.locator('a.row[href="#/files/tower/~"]').click();
    await page.locator('header.top h1', { hasText: 'Home' }).waitFor();
    await page.locator('.list a.row', { hasText: 'Videos' }).click();
    await page.locator('header.top h1', { hasText: 'Videos' }).waitFor();
    await page.locator('.list a.row', { hasText: 'Holiday' }).click();
    await page.locator('header.top h1', { hasText: 'Holiday' }).waitFor();
    // Holiday is mostly pictures and video, so it defaults to grid view with thumbnails.
    await page.locator('.grid a.cell[aria-label="Arrival.mp4"]').waitFor();
    await page.locator('.grid a.cell img').first().waitFor({ timeout: 5000 });
    await assertNoToolNames(page, 'files folder grid');
    await maybeFilesShot(page, '03-folder-grid', { alsoLight: true });

    // Switch Holiday to list view (remembered per folder) and capture list view.
    await page.locator('.dock button[aria-label="Show as list"]').click();
    await page.locator('.list a.row', { hasText: 'Arrival.mp4' }).waitFor();
    await page.locator('.list a.row img').first().waitFor({ timeout: 5000 });
    await assertNoToolNames(page, 'files folder list');
    await maybeFilesShot(page, '02-folder-list', { alsoLight: true });

    // Sideways tab swiping must be OFF inside a folder.
    await dispatchSwipe(page, 'main.main', { startX: 310, startY: 360, endX: 90, endY: 362 });
    await page.locator('header.top h1', { hasText: 'Holiday' }).waitFor();

    // 3. Press back 3 times -> land on Files first screen; once more leaves Files (-> Machines).
    await page.goBack();
    await page.locator('header.top h1', { hasText: 'Videos' }).waitFor();
    await page.goBack();
    await page.locator('header.top h1', { hasText: 'Home' }).waitFor();
    await page.goBack();
    await page.locator('header.top h1', { hasText: 'Files' }).waitFor();
    await page.goBack();
    await page.locator('header.top h1', { hasText: 'Machines' }).waitFor();

    // 4. Reload on a deep address and verify remembered list view loads cleanly.
    await page.goto(`${server.url}/?mock#/files/tower//home/me/Videos/Holiday`, { waitUntil: 'domcontentloaded' });
    await page.locator('header.top h1', { hasText: 'Holiday' }).waitFor();
    await page.locator('.list a.row', { hasText: 'IMG_2041.jpg' }).waitFor();
    await page.reload({ waitUntil: 'domcontentloaded' });
    await page.locator('header.top h1', { hasText: 'Holiday' }).waitFor();
    await page.locator('.list a.row', { hasText: 'IMG_2041.jpg' }).waitFor();
  },
);

filesTabTest(
  'viewer pictures, video seek, unplayable video, PDF, sound and long names',
  PHONE,
  async ({ server, page, tracker }) => {
    await openHolidayAsList(page, server);

    // 5. Open a picture and swipe to the next picture in the current sort order.
    await page.locator('.list a.row', { hasText: 'IMG_2041.jpg' }).click();
    await page.locator('.viewer').waitFor();
    await page.locator('.viewer-top .name', { hasText: 'IMG_2041.jpg' }).waitFor();
    await page.locator('.viewer img.viewer-img').waitFor();
    await maybeFilesShot(page, '04-viewer-picture', { alsoLight: true });

    await dispatchSwipe(page, '.viewer-stage', { startX: 310, startY: 420, endX: 80, endY: 422 });
    await page.locator('.viewer-top .name', { hasText: 'IMG_2042.jpg' }).waitFor();
    // Back closes viewer and returns to Holiday.
    await page.goBack();
    await page.locator('.viewer').waitFor({ state: 'hidden' });
    await page.locator('header.top h1', { hasText: 'Holiday' }).waitFor();

    // 7. Play the sample video and seek.
    tracker.setStep('open Arrival.mp4 and seek');
    await page.locator('.list a.row', { hasText: 'Arrival.mp4' }).click();
    const videoEl = page.locator('.viewer video.viewer-video[src]');
    await tracker.waitForLocator(videoEl, 'Arrival.mp4 video element with src');
    await waitForMediaReady(videoEl, 'Arrival.mp4 video metadata', { tracker, minReadyState: 1 });
    await tracker.waitForFn(
      page,
      () => {
        const v = document.querySelector('.viewer video.viewer-video');
        return v && v.readyState >= 1 && Number.isFinite(v.duration) && v.duration > 1;
      },
      null,
      'Arrival.mp4 duration > 1s',
    );
    await videoEl.evaluate((v) => v.play().catch(() => {}));
    const seekedTime = await seekAndWait(videoEl, 1.5, 'Arrival.mp4 seek to 1.5s', { tracker });
    await videoEl.evaluate((v) => v.pause());
    assert.equal(seekedTime.err, null);
    assert.ok(seekedTime.duration > 1, `Expected sample video duration > 1s, got ${seekedTime.duration}`);
    assert.ok(seekedTime.currentTime >= 1.0, `Expected video seek >= 1.0s, got ${seekedTime.currentTime}`);
    await maybeFilesShot(page, '05-viewer-video', { alsoLight: true });
    await page.locator('.viewer-top button[aria-label="Close"]').click();
    await page.locator('.viewer').waitFor({ state: 'hidden' });

    // 8. Unplayable H.264 video hits the player's real error (not extension) and shows two actions.
    tracker.setStep('verify unplayable H.264 video error');
    await page.locator('.list a.row', { hasText: 'Concert (H.264).mp4' }).click();
    await tracker.waitForLocator(
      page.locator('.viewer').getByText("This phone can't play this kind of video"),
      'unplayable video message',
    );
    await page.locator('.viewer').getByRole('button', { name: 'Open in another app' }).waitFor();
    await page.locator('.viewer').getByRole('button', { name: 'Download', exact: true }).waitFor();
    await maybeFilesShot(page, '06-viewer-unsupported', { alsoLight: true });
    await page.locator('.viewer-top button[aria-label="Close"]').click();
    await page.locator('.viewer').waitFor({ state: 'hidden' });

    // 8b. PDF is treated as an "everything else" file (no inline iframe/embed/object).
    tracker.setStep('verify PDF non-inline view');
    await page.locator('.list a.row', { hasText: 'Tickets.pdf' }).click();
    await page.locator('.viewer .said strong', { hasText: 'Tickets.pdf' }).waitFor();
    await page.locator('.viewer .said', { hasText: 'Document, 310 KB' }).waitFor();
    assert.equal(await page.locator('.viewer iframe, .viewer embed, .viewer object').count(), 0);
    await page.locator('.viewer').getByRole('button', { name: 'Open in another app' }).waitFor();
    await page.locator('.viewer').getByRole('button', { name: 'Download', exact: true }).waitFor();
    await page.locator('.viewer-top button[aria-label="Close"]').click();
    await page.locator('.viewer').waitFor({ state: 'hidden' });

    // 9. Royalty-free Opus Ogg audio playback loads cleanly in the music player.
    tracker.setStep('open Voice note.ogg in music player');
    await page.locator('.list a.row', { hasText: 'Voice note.ogg' }).click();
    await page.locator('.viewer .music-screen').waitFor();
    await tracker.waitForLocator(
      page.locator('audio[data-legion-music-audio][src]'),
      'Voice note.ogg audio[src]',
      { state: 'attached' },
    );
    await tracker.waitForFn(
      page,
      () => {
        const a = document.querySelector('audio[data-legion-music-audio]');
        return a && a.readyState >= 1 && Number.isFinite(a.duration) && a.duration > 0.5;
      },
      null,
      'Voice note.ogg metadata',
    );
    await page.locator('.viewer-top button[aria-label="Close"]').click();
    await tracker.waitForLocator(page.locator('.viewer'), 'Voice note viewer closed', { state: 'hidden' });
    // Dismiss the small player bar via swipe down before continuing.
    await tracker.waitForLocator(page.locator('.mini-player'), 'Voice note small player bar');
    const miniBox = await page.locator('.mini-player').boundingBox();
    if (miniBox) {
      await page.mouse.move(miniBox.x + miniBox.width / 2, miniBox.y + 12);
      await page.mouse.down();
      await page.mouse.move(miniBox.x + miniBox.width / 2, miniBox.y + 56, { steps: 6 });
      await page.mouse.up();
      await tracker.waitForLocator(page.locator('.mini-player'), 'small player dismissed after swipe', {
        state: 'detached',
      });
    }

    // 9b. 123-char no-spaces filename fits cleanly with zero horizontal overflow in list, viewer, and Send to.
    const longNamePrefix = 'quarterly_photogrammetry_orthomosaic';
    const longRow = page.locator(`.list a.row[aria-label^="${longNamePrefix}"]`);
    await longRow.scrollIntoViewIfNeeded();
    await tracker.waitForLocator(longRow.locator('.fn-slot[data-fn-ready="1"]'), '123-char long row fitted name');
    const listOverflow = await page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth);
    assert.ok(listOverflow <= 1, `List horizontal overflow with 123-char name: ${listOverflow}px`);
    const longRowDrawn = await longRow.locator('.fn-slot').evaluate((slot) =>
      [...slot.querySelectorAll('.fn-line')].map((l) => l.textContent || '').join(''),
    );
    assert.ok(!longRowDrawn.endsWith('…'), `Long name must not end-truncate: "${longRowDrawn}"`);
    assert.ok(longRowDrawn.endsWith('fied_v12.txt'), `Long name must preserve its ending: "${longRowDrawn}"`);
    await maybeFilesShot(page, '15-long-name-list', { alsoLight: true });
    await longRow.click();
    await page.locator('.viewer').waitFor();
    const viewerBox = await page.evaluate(() => {
      const more = document.querySelector('.viewer-top button[aria-label="More options"]')?.getBoundingClientRect();
      return { overflow: document.documentElement.scrollWidth - window.innerWidth, moreRight: more?.right || 0, vw: window.innerWidth };
    });
    assert.ok(viewerBox.overflow <= 1, `Viewer overflow with long name: ${viewerBox.overflow}px`);
    assert.ok(viewerBox.moreRight <= viewerBox.vw + 1, `Viewer More button pushed off screen: ${viewerBox.moreRight} > ${viewerBox.vw}`);
    // Open Send to from viewer for the 123-char file and verify sheet stacks above viewer with zero overflow.
    tracker.setStep('Send to sheet with 123-char filename');
    await page.locator('.viewer-bar button', { hasText: 'Send to' }).click();
    await page.locator('.sheet').waitFor();
    await tracker.waitForFn(
      page,
      () => document.activeElement?.classList?.contains('sheet'),
      null,
      'Send to sheet focus',
    );
    const sheetOverflow = await page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth);
    assert.ok(sheetOverflow <= 1, `Send to sheet overflow with long name: ${sheetOverflow}px`);
    await page.keyboard.press('Escape');
    await page.locator('.sheet').waitFor({ state: 'hidden' });
    // Escape must close only Send to and leave the viewer open behind it.
    await page.locator('.viewer').waitFor();
    await page.locator('.viewer-top button[aria-label="Close"]').click();
    await page.locator('.viewer').waitFor({ state: 'hidden' });
  },
);

filesTabTest(
  'selection, Send to, star, pin and search',
  PHONE,
  async ({ server, page, tracker }) => {
    await openHolidayAsList(page, server);

    // 10. Select files + folder: size hidden when a folder is selected, shown when only sized files are selected.
    await page.locator('.folder-select').click();
    await page.locator('.list a.row', { hasText: 'Raw' }).click();
    await page.locator('.list a.row', { hasText: 'Arrival.mp4' }).click();
    await page.locator('header.top h1', { hasText: '2 selected' }).waitFor();
    assert.equal(await page.locator('header.top h1 small').count(), 0, 'Total size must hide when a folder is selected');
    // Unselect Raw, select Beach.mp4 -> size appears.
    await page.locator('.list a.row', { hasText: 'Raw' }).click();
    await page.locator('.list a.row', { hasText: 'Beach.mp4' }).click();
    await page.locator('header.top h1 small', { hasText: '2 GB' }).waitFor();
    await maybeFilesShot(page, '08-folder-selecting', { alsoLight: true });

    await page.locator('.dock .bar4 button', { hasText: 'Send to' }).click();
    const sendSheet = page.locator('.sheet', { hasText: 'Send 2 items' });
    await sendSheet.getByRole('heading', { name: 'Send 2 items' }).waitFor();
    // No amber busy dot in Send to; source machine (`tower`) is last among machines with "Another folder on this machine".
    assert.equal(await sendSheet.locator('.dot.busy').count(), 0, 'Send to must not show amber busy dots');
    await sendSheet.getByText('Another folder on this machine').waitFor();
    const machineTitles = await sendSheet.locator('[role="radiogroup"] .title').allTextContents();
    assert.ok(
      machineTitles.indexOf('tower') > machineTitles.indexOf('nas'),
      `Expected source machine tower after other machines, got ${JSON.stringify(machineTitles)}`,
    );
    await sendSheet.locator('.title', { hasText: 'Films' }).waitFor();
    await maybeFilesShot(page, '07-sheet-send-to', { alsoLight: true });

    // Wake an off machine (`laptop`) right inside Send to via the shared wake sheet: shows
    // "Then: choose laptop", keeps Send to open underneath, and selects laptop once awake.
    await sendSheet.locator('.row', { hasText: 'laptop' }).getByRole('button', { name: 'Wake' }).click();
    const wakePrompt = page.locator('.sheet', { hasText: 'laptop is off' });
    await wakePrompt.waitFor();
    await wakePrompt.getByText('Then: choose laptop', { exact: true }).waitFor();
    await wakePrompt.getByRole('button', { name: 'Wake it and continue' }).click();
    const wakingSheet = page.locator('.sheet', { hasText: 'Waking laptop…' });
    await tracker.waitForLocator(wakingSheet, 'Waking laptop sheet visible');
    await tracker.waitForLocator(wakingSheet, 'Waking laptop sheet to finish', { state: 'hidden' });
    // Send to sheet is still open; laptop transitions to a selected radio button once awake!
    const laptopRadio = sendSheet.locator('button[role="radio"]', { hasText: 'laptop' });
    await tracker.waitForLocator(laptopRadio, 'laptop selected radio button after wake');
    assert.equal(await laptopRadio.getAttribute('aria-checked'), 'true');

    // Send to sheet offers only Copy when sending to another machine (no Move button).
    assert.equal(
      await sendSheet.getByRole('radio', { name: 'Move', exact: true }).count(),
      0,
      'Cross-machine Send to must offer only Copy when move capability is absent',
    );
    await sendSheet.locator('button[role="radio"]', { hasText: 'pi' }).click();
    assert.equal(
      await sendSheet.getByRole('radio', { name: 'Move', exact: true }).count(),
      0,
      'Cross-machine Send to must offer only Copy when move capability is absent',
    );
    await sendSheet.getByRole('button', { name: 'Copy to pi' }).click();
    await sendSheet.waitFor({ state: 'hidden' });
    // Non-blocking toast confirms transfer started while user remains free to browse (no em-dash).
    const copyToast = page.locator('.toast-banner', {
      hasText: 'Copying 2 items to pi.',
    });
    await copyToast.waitFor();
    assert.ok(!(await copyToast.innerText()).includes('—'), 'Toast wording must not contain an em-dash');

    // 10b. Same-machine Copy uses `fs.copy` instantaneously (no background job).
    await dispatchSwipe(page, '.swipe-row:has-text("notes.txt")', { startX: 310, startY: 220, endX: 140, endY: 222 });
    await page.locator('.swipe-row:has-text("notes.txt") .swipe-action', { hasText: 'Send to' }).click();
    const localSend = page.locator('.sheet');
    await localSend.locator('button[role="radio"]', { hasText: 'tower' }).click();
    const callsBefore = await page.evaluate(() => (window.__LEGION_MOCK_CALLS__ || []).length);
    await localSend.getByRole('button', { name: 'Copy here' }).click();
    await localSend.waitFor({ state: 'hidden' });
    await page.locator('.toast-banner', { hasText: /Copied notes\.txt to/ }).waitFor();
    // The folder reloads right after the copy, so look at every call since the button was
    // pressed rather than at the last one.
    const toolsSince = await page.evaluate(
      (from) => (window.__LEGION_MOCK_CALLS__ || []).slice(from).map((call) => call.tool),
      callsBefore,
    );
    assert.ok(toolsSince.includes('fs.copy'), `Same-machine copy must call fs.copy: ${toolsSince}`);
    assert.ok(!toolsSince.includes('fs.transfer'), `Same-machine copy must not start a transfer: ${toolsSince}`);

    // 11. Star and Pin via swipe + folder More, then verify on Files first screen.
    await dispatchSwipe(page, '.swipe-row:has-text("Beach.mp4")', { startX: 310, startY: 220, endX: 140, endY: 222 });
    await page.locator('.swipe-row:has-text("Beach.mp4") .swipe-action', { hasText: 'Star' }).click();
    await page.locator('.list a.row:has-text("Beach.mp4") .star').waitFor();

    await page.locator('.dock button[aria-label="More"]').click();
    await page.locator('.sheet button.row', { hasText: 'Pin to Files' }).click();
    await page.locator('nav.nav a', { hasText: 'Files' }).click();
    await page.locator('.tile', { hasText: 'Holiday' }).waitFor();
    const dismissToast = page.locator('.toast-banner button[aria-label="Dismiss"]');
    if (await dismissToast.count()) await dismissToast.click();

    // 12. Search and filter across all machines; off machine named.
    await page.locator('.dock input[aria-label="Search all machines"]').fill('arrival');
    await page.locator('header.top h1', { hasText: 'Search' }).waitFor();
    await page.locator('.filters button', { hasText: 'Videos' }).click();
    await page.locator('.list a.row', { hasText: 'Arrival.mp4' }).first().waitFor();
    await page.locator('.list a.row', { hasText: 'Arrival (2016).mkv' }).waitFor();
    await page.getByText(/nas .* not searched/i).waitFor();
    await assertNoToolNames(page, 'files search');
    await maybeFilesShot(page, '09-search', { alsoLight: true });

    // 12b. Search with nothing found offers Clear filters when filters are active.
    await page.locator('.dock input[type="search"]').fill('zzzz_nonexistent_query');
    await page.getByText('Nothing found. Hidden files were not searched.').waitFor();
    await page.getByRole('button', { name: 'Clear filters' }).click();
    assert.equal(await page.locator('.filters button[aria-pressed="true"]').count(), 0);
  },
);

filesTabTest(
  'a synced folder, empty and denied folders, and the text viewer',
  PHONE,
  async ({ server, page, tracker }) => {
    // 13. Kept in sync folder screen.
    await page.goto(`${server.url}/?mock#/files/@sync/sync-camera`, { waitUntil: 'domcontentloaded' });
    await page.locator('header.top h1', { hasText: 'Camera' }).waitFor();
    await page.getByText('Getting 3 files, 410 MB left').waitFor();
    await page.locator('.list button.row', { hasText: '1 file has two versions' }).waitFor();
    await page.locator('.list button.row', { hasText: '6 deleted files' }).getByText('Kept for 30 days').waitFor();
    // Amber means "needs a look": the file with two versions, and the copy that is still syncing.
    assert.equal(await page.locator('button.row .dot.look').count(), 1);
    assert.equal(await page.locator('a.row .dot.busy').count(), 1);
    await assertNoToolNames(page, 'sync folder');
    await maybeFilesShot(page, '10-sync-folder', { alsoLight: true });

    // 13b. Single-picture folder has no "1 of 1" in viewer header.
    await page.goto(`${server.url}/?mock#/files/studio//home/me/Pictures/Camera`, { waitUntil: 'domcontentloaded' });
    await page.locator('.list a.row', { hasText: 'PXL_1003.jpg' }).click();
    await page.locator('.viewer-top .name', { hasText: 'PXL_1003.jpg' }).waitFor();
    const singlePicHead = await page.locator('.viewer-top').innerText();
    assert.ok(!singlePicHead.includes('1 of 1'), `Viewer must omit "1 of 1", got: ${singlePicHead}`);
    assert.equal(await page.locator('.viewer-top .name small').count(), 0);
    await page.locator('.viewer-top button[aria-label="Close"]').click();

    // 13c. Empty folder & denied folder states with helpful actions.
    await page.goto(`${server.url}/?mock#/files/tower//home/me/Documents/Empty`, { waitUntil: 'domcontentloaded' });
    await page.getByText('Nothing here. Hidden files are not shown.').waitFor();
    await page.getByRole('button', { name: 'New folder' }).waitFor();
    await page.goto(`${server.url}/?mock#/files/tower//home/me/Private`, { waitUntil: 'domcontentloaded' });
    await page.getByText("You're not allowed to open this folder.").waitFor();
    await page.getByRole('button', { name: 'Back to Files' }).waitFor();

    // 14. Text viewer with 128 KiB chunk, its size, remembered "Wrap lines" toggle, and Load more.
    await page.goto(`${server.url}/?mock#/files/tower//home/me/Documents`, { waitUntil: 'domcontentloaded' });
    // Broken thumbnail stays silently as the kind icon without errors.
    await page.locator('.list a.row', { hasText: 'broken-preview.jpg' }).waitFor();
    await page.locator('.list a.row', { hasText: 'long-log.txt' }).click();
    await page.locator('.viewer pre.viewer-text').waitFor();
    await page.locator('.viewer-text-bar .reader-percent.partial', { hasText: /^\d+%\s+of \d+(\.\d+)? [KM]B$/ }).waitFor();
    const textSettings = page.locator('.viewer-top button[aria-label="Text settings"]');
    const wrapBtn = page.locator('.viewer-text-tools button', { hasText: 'Wrap lines' });
    await textSettings.click();
    assert.equal(await wrapBtn.getAttribute('aria-pressed'), 'true');
    await maybeFilesShot(page, '16-viewer-text', { alsoLight: true });
    await wrapBtn.click();
    assert.equal(await wrapBtn.getAttribute('aria-pressed'), 'false');
    await page.locator('.viewer pre.viewer-text.nowrap').waitFor();
    const loadMoreBtn = page.locator('.viewer').getByRole('button', { name: 'Load more' });
    await loadMoreBtn.waitFor();
    const lenBefore = await page.locator('.viewer pre.viewer-text').evaluate((el) => el.textContent.length);
    await loadMoreBtn.click();
    await tracker.waitForFn(
      page,
      (prevLen) => (document.querySelector('.viewer pre.viewer-text')?.textContent?.length || 0) > prevLen,
      lenBefore,
      'text viewer Load more append',
    );
    await page.locator('.viewer-top button[aria-label="Close"]').click();
    // A wide log must not force prose offscreen. Each preference survives reopening.
    await page.locator('.list a.row', { hasText: 'README.md' }).click();
    await page.locator('.viewer pre.viewer-text.prose').waitFor();
    if (!(await wrapBtn.isVisible())) await textSettings.click();
    assert.equal(await wrapBtn.getAttribute('aria-pressed'), 'true');
    await page.locator('.viewer-top button[aria-label="Close"]').click();
    await page.locator('.list a.row', { hasText: 'long-log.txt' }).click();
    await page.locator('.viewer pre.viewer-text.nowrap').waitFor();
    if (!(await wrapBtn.isVisible())) await textSettings.click();
    await wrapBtn.click(); // restore default wrap
    await page.locator('.viewer-top button[aria-label="Close"]').click();
  },
);

filesTabTest(
  'a tap counts although the row settles under the finger',
  PHONE,
  async ({ server, page, tracker }) => {
    // A name that comes into an open folder is fitted in the next frame, so without one it stays as it is first shown.
    await page.addInitScript(() => {
      const next = window.requestAnimationFrame.bind(window);
      let held = null;
      window.requestAnimationFrame = (run) => (held ? held.push(run) && -1 : next(run));
      window.holdFrames = () => (held = []);
      window.releaseFrames = () => {
        const runs = held;
        held = null;
        runs.forEach(next);
      };
    });
    await page.goto(`${server.url}/?mock#/files/tower//home/me/Documents`, { waitUntil: 'domcontentloaded' });
    await tracker.waitForLocator(page.locator('.list a.row .fn-slot[data-fn-ready="1"]', { hasText: 'README.md' }), 'README.md row');
    await page.evaluate(() => {
      window.holdFrames();
      window.__LEGION_MOCK__.addExternalFile('tower', '/home/me/Documents', 'NEW.md');
      const now = Date.now.bind(Date);
      Date.now = () => now() + 11_000;
      document.dispatchEvent(new Event('visibilitychange'));
    });
    const name = page.locator('.list a.row', { hasText: 'NEW.md' }).locator('.fn-slot');
    await tracker.waitForLocator(name, 'NEW.md row');
    assert.equal(await name.getAttribute('data-fn-ready'), '0');
    const box = await name.boundingBox();
    await page.mouse.move(box.x + 20, box.y + box.height / 2);
    await page.mouse.down();
    await page.evaluate(() => window.releaseFrames());
    await tracker.waitForLocator(page.locator('.list a.row .fn-slot[data-fn-ready="1"]', { hasText: 'NEW.md' }), 'fitted name');
    await page.mouse.up();
    await tracker.waitForLocator(page.locator('.viewer'), 'viewer for NEW.md');

    // An icon becomes a picture whenever its thumbnail arrives, in a list and in a grid.
    const pressed = (selector) =>
      page.locator(selector).first().evaluate((el) => {
        const { x, y, width, height } = el.getBoundingClientRect();
        const target = document.elementFromPoint(x + width / 2, y + height / 2);
        return target === el ? 'the picture' : target.className;
      });
    await openHolidayAsList(page, server);
    await tracker.waitForLocator(page.locator('.list .thumb img').first(), 'thumbnail in the list');
    assert.equal(await pressed('.list .thumb img'), 'thumb');
    await page.locator('.dock button[aria-label="Show as grid"]').click();
    await tracker.waitForLocator(page.locator('.grid .cell img').first(), 'thumbnail in the grid');
    assert.equal(await pressed('.grid .cell img'), 'cell');
  },
);

filesTabTest(
  'transfers in Activity, a large folder, and a thumbnail that is busy',
  PHONE,
  async ({ server, page, tracker }) => {
    // 15. Activity screen with transfers & non-blocking device transfer queue controls (pause/resume/open).
    await page.goto(`${server.url}/?mock=transfers#/activity`, { waitUntil: 'domcontentloaded' });
    await page.getByText('Copying Arrival.mp4 to pi').waitFor();
    await page.getByText('Downloading Beach.mp4').waitFor();
    await page.getByText('Downloaded Tickets.pdf').waitFor();
    await assertNoToolNames(page, 'activity transfers plain');
    await maybeFilesShot(page, '11-activity-transfers', { alsoLight: true });

    // Pause then Resume running download, and Resume failed download.
    const beachRow = page.locator('.act', { hasText: 'Beach.mp4' });
    await beachRow.getByRole('button', { name: 'Pause' }).click();
    await beachRow.locator('.state', { hasText: 'Paused' }).waitFor();
    await beachRow.getByRole('button', { name: 'Resume' }).click();
    await beachRow.locator('.state.running').waitFor();

    const failedRow = page.locator('.act', { hasText: 'photos-backup.zip' });
    await failedRow.getByRole('button', { name: 'Resume' }).click();
    await failedRow.locator('.state.running').waitFor();

    // Tap finished download to open it.
    await page.locator('button.row', { hasText: 'Downloaded Tickets.pdf' }).click();
    await page.locator('.viewer .name', { hasText: 'Tickets.pdf' }).waitFor();
    await page.locator('.viewer-top button[aria-label="Close"]').click();

    tracker.setStep('Large folder manual and automatic paging, then scroll restoration on Back');
    await page.goto(`${server.url}/?mock=large,inexact#/files/tower//home/me/Archive5000`, { waitUntil: 'domcontentloaded' });
    await page.locator('header.top h1', { hasText: 'Archive5000' }).waitFor();
    await page.getByText('Showing 120 of more than 5,000').waitFor();
    // Not with the pointer, which would scroll there first. The list loads more by itself while its
    // end is near the viewport, so the button would move on from under every click.
    await page.getByRole('button', { name: 'Show more' }).dispatchEvent('click');
    await page.getByText(/Showing (?!120 )[\d,]+ of more than 5,000/).waitFor();
    await page.evaluate(() => {
      const m = document.querySelector('main.main');
      if (m) m.scrollTop = 900;
    });
    await page.locator('.list a.row').nth(15).click();
    await page.locator('.viewer').waitFor();
    // Close immediately (even while loading) and verify scroll position comes back.
    await page.locator('.viewer-top button[aria-label="Close"]').click();
    await page.locator('.viewer').waitFor({ state: 'hidden' });
    await tracker.waitForFn(
      page,
      () => (document.querySelector('main.main')?.scrollTop || 0) >= 700,
      null,
      'Archive5000 scroll position restoration',
    );

    // 16b. Retryable `fs.thumb` error (`busy`) retries quietly with backoff and fills thumbnail.
    tracker.setStep('thumb-retry backoff');
    await page.goto(`${server.url}/?mock=thumb-retry#/files/tower//home/me/Videos/Holiday`, { waitUntil: 'domcontentloaded' });
    await tracker.waitForLocator(
      page.locator('.list a.row:has-text("IMG_2042.jpg") img, .grid a.cell[aria-label="IMG_2042.jpg"] img').first(),
      'retried IMG_2042.jpg thumbnail',
    );

    // 17. Kept in sync section hidden when sync.list does not exist (`?mock=nosync`).
    await page.goto(`${server.url}/?mock=nosync#/files`, { waitUntil: 'domcontentloaded' });
    await page.getByText('Pinned').waitFor();
    assert.equal(await page.getByText('Kept in sync').count(), 0);
  },
);

filesTabTest(
  'wide desktop layout',
  { width: 1100, height: 720 },
  async ({ server, page, tracker }) => {
    // 18. Wide desktop layout (1100x720) screenshots and assertions.
    tracker.setStep('wide desktop Files layout');
    await page.goto(`${server.url}/?mock#/files/tower//home/me/Videos/Holiday`, { waitUntil: 'domcontentloaded' });
    await page.locator('.split').waitFor();
    await page.locator('nav.nav a', { hasText: 'Files' }).waitFor();
    await page.locator('.grid .cell').first().waitFor();
    await tracker.waitForLocator(page.locator('.grid .cell img').first(), 'wide grid first thumbnail');
    await maybeFilesShot(page, '13-wide-grid');

    await page.locator('.files-wide-tools button[aria-label="Show as list"]').click();
    await page.locator('.list a.row', { hasText: 'Arrival.mp4' }).waitFor();
    await maybeFilesShot(page, '12-wide-files', { alsoLight: true });

    await page.goto(`${server.url}/?mock=transfers#/activity`, { waitUntil: 'domcontentloaded' });
    await page.locator('.split-left').getByText('Copying Arrival.mp4 to pi').waitFor();
    await maybeFilesShot(page, '14-wide-activity-transfers');
  },
);

const names = (page) =>
  page.locator('.split-right a[data-entry-path]').evaluateAll((rows) => rows.map((row) => row.getAttribute('aria-label')));
const places = (page) =>
  page
    .locator('.split a.row, .split a.tile')
    .evaluateAll((rows) => rows.map((row) => Math.round(row.getBoundingClientRect().top)).join());

filesTabTest(
  'wide window: heads sort, one menu opens beside its row, and choosing moves nothing',
  { width: 1180, height: 760 },
  async ({ server, page }) => {
    await page.goto(`${server.url}/?mock#/files/tower//home/me/Documents`, { waitUntil: 'domcontentloaded' });
    await page.locator('a.row', { hasText: 'README.md' }).waitFor();
    const byName = ['Empty', 'broken-preview.jpg', 'long-log.txt', 'Passport.pdf', 'README.md'];
    const largest = ['Empty', 'Passport.pdf', 'long-log.txt', 'broken-preview.jpg', 'README.md'];
    const sorted = (want) =>
      page.waitForFunction(
        (list) =>
          JSON.stringify([...document.querySelectorAll('.split-right a[data-entry-path]')].map((el) => el.getAttribute('aria-label'))) === list,
        JSON.stringify(want),
      );
    await sorted(byName);

    const unsorted = await places(page);
    // A head sorts by its column, a second press turns it round, and the pressed one says which.
    await page.getByRole('button', { name: 'Size', exact: true }).click();
    await sorted(largest);
    await page.locator('.file-head[aria-pressed="true"]', { hasText: 'Size' }).click();
    await sorted(['Empty', ...largest.slice(1).reverse()]);
    assert.equal(await places(page), unsorted, 'sorting reorders the rows and moves nothing else');
    await page.getByRole('button', { name: 'Name', exact: true }).click();
    await sorted(byName);

    // Right click and the button at the end of the row open the same menu, next to that row.
    const row = page.locator('a.row', { hasText: 'broken-preview.jpg' });
    const box = await row.boundingBox();
    await row.click({ button: 'right', position: { x: 200, y: 20 } });
    const menu = page.locator('.sheet.files-menu');
    await menu.waitFor();
    const items = await menu.locator('button.row').allInnerTexts();
    const at = await menu.boundingBox();
    assert.ok(Math.abs(at.x - (box.x + 200)) < 12 && at.y - (box.y + 20) < 12, `menu opens at the pointer: ${JSON.stringify({ at, box })}`);
    await page.keyboard.press('Escape');
    await menu.waitFor({ state: 'detached' });
    await row.hover();
    await page.getByRole('button', { name: 'Options for broken-preview.jpg' }).click();
    await menu.waitFor();
    assert.deepEqual(await menu.locator('button.row').allInnerTexts(), items, 'one menu per item');
    await page.keyboard.press('ArrowDown');
    assert.equal(await page.evaluate(() => document.activeElement.innerText.trim()), 'Send to');
    await page.keyboard.press('Escape');
    await menu.waitFor({ state: 'detached' });

    const before = await places(page);
    await page.locator('.folder-select').click();
    await page.locator('.selection-tools').waitFor();
    assert.equal(await places(page), before, 'choosing files must not move them');
  },
);

filesTabTest(
  'wide window: files dragged onto a folder move there, can come back, and go to another machine',
  { width: 1180, height: 760 },
  async ({ server, page }) => {
    await page.goto(`${server.url}/?mock#/files/tower//home/me/Documents`, { waitUntil: 'domcontentloaded' });
    await page.locator('a.row', { hasText: 'README.md' }).waitFor();
    const centre = async (selector) => {
      const box = await page.locator(selector).first().boundingBox();
      return [box.x + box.width / 2, box.y + box.height / 2];
    };
    const drag = async (name, target) => {
      await page.mouse.move(...(await centre(`a.row[aria-label="${name}"]`)));
      await page.mouse.down();
      await page.mouse.move(...(await centre(target)), { steps: 10 });
      await page.locator('.drop-target').waitFor();
      assert.equal((await page.locator('.file-drag').innerText()).trim(), name);
    };
    const folder = 'a.row[data-kind="folder"]';

    // Escape gives up: nothing moves and nothing opens.
    await drag('README.md', folder);
    await page.keyboard.press('Escape');
    await page.mouse.up();
    assert.equal(await page.locator('.file-drag, .drop-target').count(), 0);
    assert.ok((await names(page)).includes('README.md'));
    assert.match(page.url(), /Documents$/);

    await drag('README.md', folder);
    await page.mouse.up();
    await page.getByText('Moved README.md to Empty.').waitFor();
    await page.locator('a.row[aria-label="README.md"]').waitFor({ state: 'detached' });
    await page.getByRole('button', { name: 'Undo' }).click();
    await page.locator('a.row[aria-label="README.md"]').waitFor();

    // Another machine needs a choice of folder, so it opens Send to with that machine chosen.
    await drag('README.md', '.split-left [data-drop-machine="pi"]');
    await page.mouse.up();
    await page.locator('.sheet h2', { hasText: 'Send README.md' }).waitFor();
    await page.locator('.sheet [aria-checked="true"]', { hasText: 'pi' }).waitFor();
  },
);

browserTest(
  'Files tab degrades cleanly against an old node with none of the new tools (?mock=old)',
  { timeout: 90_000 },
  async (_t, tracker) => {
    const server = await startStaticUiServer();
    const browser = await launchBrowser();
    const consoleErrors = [];
    const pageErrors = [];

    try {
      const ctx = await browser.newContext({
        viewport: { width: 390, height: 844 },
        colorScheme: 'dark',
      });
      const page = tracker.attach(await ctx.newPage(), {
        label: 'old-node',
        collectConsole: consoleErrors,
        collectPage: pageErrors,
      });

    // 1. Start on Machines -> tap Files -> no Pinned, no Kept in sync, no Favourites.
    await page.goto(`${server.url}/?mock=old#/machines`, { waitUntil: 'domcontentloaded' });
    await page.getByText('3 are on, 2 are off').waitFor();
    await page.locator('nav.nav a', { hasText: 'Files' }).click();
    await page.locator('header.top h1', { hasText: 'Files' }).waitFor();
    await page.locator('.list a.row', { hasText: 'tower' }).waitFor();
    assert.equal(await page.getByText('Pinned').count(), 0, 'Pinned must be hidden without fav.*');
    assert.equal(await page.getByText('Kept in sync').count(), 0, 'Kept in sync must be hidden without sync.*');
    assert.equal(await page.locator('.list a.row', { hasText: 'Favourites' }).count(), 0, 'Favourites hidden without fav.*');
    await assertNoToolNames(page, 'old node files home');

    // 2. Walk 3 folders deep and Back 3 times -> Files home -> Back once more leaves Files.
    await page.locator('a.row[href="#/files/tower/~"]').click();
    await page.locator('.list a.row', { hasText: 'Videos' }).click();
    await page.locator('.list a.row', { hasText: 'Holiday' }).click();
    // Even without server categories, client extension table recognizes Holiday as media -> grid default!
    await page.locator('.grid a.cell[aria-label="Arrival.mp4"]').waitFor();
    await page.locator('.dock button[aria-label="Show as list"]').click();
    await page.locator('.list a.row', { hasText: 'Arrival.mp4' }).waitFor();
    // Client-side extension table still classifies each kind: as its picture in the row, in words in its menu.
    await page.locator('.list a.row', { hasText: 'Arrival.mp4' }).locator('.thumb[data-kind="video"]').waitFor();
    await page.locator('.list a.row', { hasText: 'IMG_2041.jpg' }).locator('.thumb[data-kind="image"]').waitFor();
    await page.getByRole('button', { name: 'Options for Arrival.mp4' }).click();
    await page.locator('.sheet .sheet-sub', { hasText: /^\s*Video/ }).waitFor();
    await page.keyboard.press('Escape');
    await page.locator('.sheet').waitFor({ state: 'detached' });
    // No star indicator when fav.* absent.
    assert.equal(await page.locator('.list .star').count(), 0);

    await page.goBack();
    await page.locator('header.top h1', { hasText: 'Videos' }).waitFor();
    await page.goBack();
    await page.locator('header.top h1', { hasText: 'Home' }).waitFor();
    await page.goBack();
    await page.locator('header.top h1', { hasText: 'Files' }).waitFor();
    await page.goBack();
    await page.locator('header.top h1', { hasText: 'Machines' }).waitFor();

    // 3. Reload deep address on old node; open text file and picture fallback cleanly.
    await page.goto(`${server.url}/?mock=old#/files/tower//home/me/Videos/Holiday`, { waitUntil: 'domcontentloaded' });
    await page.locator('.list a.row', { hasText: 'notes.txt' }).click();
    await page.locator('.viewer pre.viewer-text', { hasText: 'Holiday itinerary' }).waitFor();
    // Download, Star, Open in... are hidden when link/node does not offer them.
    assert.equal(await page.locator('.viewer-bar button', { hasText: 'Download' }).count(), 0);
    assert.equal(await page.locator('.viewer-bar button', { hasText: 'Star' }).count(), 0);
    assert.equal(await page.locator('.viewer-bar button', { hasText: 'Open in' }).count(), 0);
    await page.locator('.viewer-top button[aria-label="Close"]').click();

    await page.locator('.list a.row', { hasText: 'IMG_2041.jpg' }).click();
    await page.locator('.viewer').getByText('Legion on tower needs an update to show pictures here.').waitFor();
    await page.locator('.viewer-top button[aria-label="Close"]').click();

    // 4. Select two files and Send to (Copy only; "This phone" hidden without download).
    await page.locator('.folder-select').click();
    await page.locator('.list a.row', { hasText: 'notes.txt' }).click();
    await page.locator('.list a.row', { hasText: 'Tickets.pdf' }).click();
    await page.locator('.dock .bar4 button', { hasText: 'Send to' }).click();
    const sheet = page.locator('.sheet');
    await sheet.waitFor();
    assert.equal(await sheet.getByText('This phone').count(), 0, 'This phone must hide without download');
    await sheet.getByRole('button', { name: 'Copy to pi' }).click();
    await sheet.waitFor({ state: 'hidden' });

    // 5. Search works on old node via client-filtered fs.find.
    await page.goto(`${server.url}/?mock=old#/files`, { waitUntil: 'domcontentloaded' });
    await page.locator('.dock input[aria-label="Search all machines"]').fill('arrival');
    await page.locator('.list a.row', { hasText: 'Arrival.mp4' }).waitFor();
    await assertNoToolNames(page, 'old node search');

    await ctx.close();

    assert.deepEqual(pageErrors, [], `Uncaught page errors (old node): ${pageErrors.join('\n')}`);
    assert.deepEqual(consoleErrors, [], `Console/CSP errors (old node): ${consoleErrors.join('\n')}`);
  } finally {
    await browser.close();
    await server.stop();
  }
});

browserTest(
  'Files: a move within one machine is reported only once the machine answers, and a refused one says why',
  { timeout: 60_000 },
  async (_t, tracker) => {
    const server = await startStaticUiServer();
    const browser = await launchBrowser();
    const consoleErrors = [];
    const pageErrors = [];

    try {
      const ctx = await browser.newContext({
        viewport: { width: 390, height: 844 },
        colorScheme: 'dark',
      });
      const page = tracker.attach(await ctx.newPage(), {
        label: 'local-move',
        collectConsole: consoleErrors,
        collectPage: pageErrors,
      });

      // Send to on tower offers the pinned Pictures folder, which already holds a Tickets.pdf.
      await page.goto(`${server.url}/?mock#/files/tower//home/me/Pictures/Camera`, { waitUntil: 'domcontentloaded' });
      await page.locator('header.top h1', { hasText: 'Camera' }).waitFor();
      await page.locator('.dock button[aria-label="Show as list"]').click();
      await page.locator('.list a.row', { hasText: 'Tickets.pdf' }).waitFor();

      // Hold every answer to a move until the test lets it through.
      await page.evaluate(() => {
        window.__heldMoves = [];
        window.__LEGION_MOCK_CALL_GATE__ = ({ tool }) =>
          tool === 'fs.move' ? new Promise((resolve) => window.__heldMoves.push(resolve)) : undefined;
      });
      const moveHere = async (name) => {
        await dispatchSwipe(page, `.swipe-row:has-text("${name}")`, { startX: 310, startY: 220, endX: 140, endY: 222 });
        await page.locator(`.swipe-row:has-text("${name}") .swipe-action`, { hasText: 'Send to' }).click();
        const sheet = page.locator('.sheet');
        await sheet.locator('button[role="radio"]', { hasText: 'tower' }).click();
        await sheet.getByRole('radio', { name: 'Move', exact: true }).click();
        await sheet.getByRole('button', { name: 'Move here' }).click();
        await sheet.waitFor({ state: 'hidden' });
        await page.waitForFunction(() => window.__heldMoves.length === 1);
      };
      const answerMove = () => page.evaluate(() => window.__heldMoves.shift()());

      // 1. Nothing is claimed while tower has not answered; then its refusal is shown as an
      //    error in plain words, the file stays where it was, and nothing ever says Moved.
      await moveHere('Tickets.pdf');
      assert.equal(await page.locator('.toast-banner').count(), 0, 'No toast may appear before tower answers');
      await answerMove();
      await page
        .locator('.toast-banner.error', {
          hasText: 'Could not move Tickets.pdf. Something with that name already exists.',
        })
        .waitFor();
      assert.equal(await page.locator('.toast-banner', { hasText: 'Moved' }).count(), 0, 'A refused move must never say Moved');
      await page.locator('.list a.row', { hasText: 'Tickets.pdf' }).waitFor();
      await assertNoToolNames(page, 'refused move');
      await page.locator('.toast-banner button[aria-label="Dismiss"]').click();

      // 2. A free name: still nothing until tower answers, then Moved, and the file leaves Camera.
      await moveHere('PXL_1003.jpg');
      assert.equal(await page.locator('.toast-banner').count(), 0, 'No toast may appear before tower answers');
      await answerMove();
      await page.locator('.toast-banner', { hasText: 'Moved PXL_1003.jpg to Pictures.' }).waitFor();
      assert.equal(await page.locator('.toast-banner.error').count(), 0);
      await page.locator('.list a.row', { hasText: 'PXL_1003.jpg' }).waitFor({ state: 'detached' });

      await page.evaluate(() => {
        window.__LEGION_MOCK_CALL_GATE__ = null;
      });
      await ctx.close();

      assert.deepEqual(pageErrors, [], `Uncaught page errors (local move): ${pageErrors.join('\n')}`);
      assert.deepEqual(consoleErrors, [], `Console/CSP errors (local move): ${consoleErrors.join('\n')}`);
    } finally {
      await browser.close();
      await server.stop();
    }
  },
);

async function assertToastDoesNotCoverFirstRow(page, label) {
  // Measure `.toast-banner` and the first list row synchronously in the same animation frame
  // across two consecutive settled frames so a torn read across auto-dismissal is impossible,
  // while still catching any single-frame or persistent overlap.
  const result = await page.evaluate(
    () =>
      new Promise((resolve) => {
        const readBoxes = () => {
          const toast = document.querySelector('.toast-banner');
          const row = document.querySelector('main .list .row');
          if (!toast || !row) {
            return { toast: null, row: null };
          }
          const t = toast.getBoundingClientRect();
          const r = row.getBoundingClientRect();
          if (t.width <= 0 || t.height <= 0 || r.width <= 0 || r.height <= 0) {
            return { toast: null, row: null };
          }
          return {
            toast: { x: t.x, y: t.y, width: t.width, height: t.height, bottom: t.bottom },
            row: { x: r.x, y: r.y, width: r.width, height: r.height, bottom: r.bottom },
          };
        };
        const same = (a, b) =>
          Boolean(a && b) &&
          Math.abs(a.x - b.x) < 0.01 &&
          Math.abs(a.y - b.y) < 0.01 &&
          Math.abs(a.width - b.width) < 0.01 &&
          Math.abs(a.height - b.height) < 0.01;

        let prev = null;
        let frames = 0;
        let overlapFrame = null;
        let done = false;
        const finish = (val) => {
          if (done) return;
          done = true;
          clearTimeout(timer);
          resolve(val);
        };
        const timer = setTimeout(() => {
          const cur = readBoxes();
          finish({ settled: false, timedOut: true, frames, toast: cur.toast, row: cur.row, overlapFrame });
        }, 5_000);
        const step = () => {
          if (done) return;
          frames += 1;
          const cur = readBoxes();
          if (!cur.toast || !cur.row) {
            finish({
              settled: false,
              missing: !cur.toast ? 'toast' : 'row',
              frames,
              overlapFrame,
            });
            return;
          }
          if (!overlapFrame && cur.toast.bottom > cur.row.y + 0.5 && cur.toast.y < cur.row.bottom - 0.5) {
            overlapFrame = { frame: frames, toast: cur.toast, row: cur.row };
          }
          if (prev && same(prev.toast, cur.toast) && same(prev.row, cur.row)) {
            finish({ settled: true, frames, toast: cur.toast, row: cur.row, overlapFrame });
            return;
          }
          prev = cur;
          if (frames >= 30) {
            finish({ settled: false, frames, toast: cur.toast, row: cur.row, overlapFrame });
            return;
          }
          requestAnimationFrame(step);
        };
        requestAnimationFrame(step);
      }),
  );

  assert.ok(
    !result.overlapFrame,
    `${label}: toast overlapped first row on frame ${result.overlapFrame?.frame}: toast (${result.overlapFrame?.toast.y}..${result.overlapFrame?.toast.bottom}) vs first row (${result.overlapFrame?.row.y}..${result.overlapFrame?.row.bottom})`,
  );
  assert.ok(
    result.settled,
    `${label}: expected two consecutive settled frames with visible .toast-banner and first row (${JSON.stringify(result)})`,
  );
  assert.ok(
    result.toast.bottom <= result.row.y + 0.5 || result.toast.y >= result.row.bottom - 0.5,
    `${label}: toast (${result.toast.y}..${result.toast.bottom}) must not overlap first row (${result.row.y}..${result.row.bottom})`,
  );
}

browserTest(
  'Transfer toast rules: Files vs Activity, never covers rows, auto-dismisses on finish or failure',
  { timeout: 90_000 },
  async (_t, tracker) => {
    const server = await startStaticUiServer();
    const browser = await launchBrowser();
    const consoleErrors = [];
    const pageErrors = [];

    try {
      const ctx = await browser.newContext({
        viewport: { width: 390, height: 844 },
        colorScheme: 'dark',
      });
      const page = tracker.attach(await ctx.newPage(), {
        label: 'phone-toast',
        collectConsole: consoleErrors,
        collectPage: pageErrors,
      });

      const withPausedTransferPump = async (p, fn) => {
        await p.evaluate(() => {
          window.__LEGION_MOCK_PAUSE_TRANSFER_PUMP__ = true;
        });
        try {
          await fn();
        } finally {
          await p.evaluate(() => {
            window.__LEGION_MOCK_PAUSE_TRANSFER_PUMP__ = false;
          });
        }
      };

      // Case 1: Started from Files -> dash-free wording, never overlaps the top row,
      // and its Activity button navigates to Activity and clears the banner.
      tracker.setStep('Case 1: upload toast from Files');
      await page.goto(`${server.url}/?mock#/files/tower//home/me/Documents`, { waitUntil: 'domcontentloaded' });
      await page.locator('.list a.row', { hasText: 'README.md' }).waitFor();

      await withPausedTransferPump(page, async () => {
        await page.locator('.dock button[aria-label="More"]').click();
        await page.locator('.sheet button.row', { hasText: /Add from this/ }).click();

        const uploadToast = page.locator('.toast-banner');
        await tracker.waitForLocator(uploadToast, 'upload toast banner');
        const uploadText = await uploadToast.innerText();
        assert.ok(
          uploadText.includes('Uploading to tower.'),
          `Unexpected upload toast text: ${uploadText}`,
        );
        assert.ok(!uploadText.includes('—'), `Upload toast must not contain an em-dash: ${uploadText}`);
        await assertToastDoesNotCoverFirstRow(page, 'narrow upload toast');

        await uploadToast.locator('a', { hasText: 'Activity' }).click();
        await page.locator('header.top h1', { hasText: 'Activity' }).waitFor();
        assert.equal(await page.locator('.toast-banner').count(), 0, 'Toast must dismiss when opening Activity');
        await page.locator('.row', { hasText: /Upload-\d+\.jpg/ }).first().waitFor();
      });

      // Download wording (no em-dash) + navigating via bottom nav Activity tab also clears the banner.
      tracker.setStep('Case 1b: download toast from Files');
      await page.goto(`${server.url}/?mock#/files/tower//home/me/Documents`, { waitUntil: 'domcontentloaded' });
      await page.locator('.list a.row', { hasText: 'Passport.pdf' }).waitFor();
      await withPausedTransferPump(page, async () => {
        await dispatchSwipe(page, '.swipe-row:has-text("Passport.pdf")', {
          startX: 310,
          startY: 220,
          endX: 140,
          endY: 222,
        });
        await page.locator('.swipe-row:has-text("Passport.pdf") .swipe-action', { hasText: 'Send to' }).click();
        const dlSheet = page.locator('.sheet');
        await dlSheet.locator('button[role="radio"]', { hasText: 'This phone' }).click();
        await dlSheet.getByRole('button', { name: /Download to this phone/ }).click();
        await dlSheet.waitFor({ state: 'hidden' });

        const dlToast = page.locator('.toast-banner');
        await tracker.waitForLocator(dlToast, 'download toast banner');
        const dlText = await dlToast.innerText();
        assert.ok(
          dlText.includes('Downloading Passport.pdf.'),
          `Unexpected download toast text: ${dlText}`,
        );
        assert.ok(!dlText.includes('—'), `Download toast must not contain an em-dash: ${dlText}`);
        await assertToastDoesNotCoverFirstRow(page, 'narrow download toast');

        await page.locator('nav.nav a', { hasText: 'Activity' }).click();
        await page.locator('header.top h1', { hasText: 'Activity' }).waitFor();
        assert.equal(
          await page.locator('.toast-banner').count(),
          0,
          'Transfer-started toast must dismiss when switching to Activity via nav',
        );
      });

      // Send-to another machine at phone width also keeps the toast clear of the first row.
      tracker.setStep('Case 1c: send-to toast from Files');
      await page.goto(`${server.url}/?mock#/files/tower//home/me/Documents`, { waitUntil: 'domcontentloaded' });
      await page.locator('.list a.row', { hasText: 'Passport.pdf' }).waitFor();
      await withPausedTransferPump(page, async () => {
        await dispatchSwipe(page, '.swipe-row:has-text("Passport.pdf")', {
          startX: 310,
          startY: 220,
          endX: 140,
          endY: 222,
        });
        await page.locator('.swipe-row:has-text("Passport.pdf") .swipe-action', { hasText: 'Send to' }).click();
        const sendSheet = page.locator('.sheet');
        await sendSheet.locator('button[role="radio"]', { hasText: 'pi' }).click();
        await sendSheet.getByRole('button', { name: 'Copy to pi' }).click();
        await sendSheet.waitFor({ state: 'hidden' });
        const sendToast = page.locator('.toast-banner', {
          hasText: 'Copying Passport.pdf to pi.',
        });
        await tracker.waitForLocator(sendToast, 'send-to toast banner');
        await assertToastDoesNotCoverFirstRow(page, 'narrow send-to toast');
      });

      // Case 2: Started while already on Activity -> no transfer-started toast is shown.
      // Hold the mock upload picker with a deterministic gate until Activity is mounted so heavy
      // CPU load can never race the slow-upload timer.
      tracker.setStep('Case 2: slow upload resolves while already on Activity');
      await page.goto(`${server.url}/?mock=slow-upload#/files/tower//home/me/Documents`, {
        waitUntil: 'domcontentloaded',
      });
      await page.locator('.list a.row', { hasText: 'README.md' }).waitFor();
      await page.evaluate(() => {
        let release = () => {};
        const promise = new Promise((r) => {
          release = r;
        });
        window.__TEST_UPLOAD_GATE_RELEASE__ = release;
        window.__LEGION_MOCK_UPLOAD_GATE__ = () => promise;
      });
      try {
        await page.locator('.dock button[aria-label="More"]').click();
        await page.locator('.sheet button.row', { hasText: /Add from this/ }).click();
        // Switch to Activity before releasing the async upload picker.
        await page.locator('nav.nav a', { hasText: 'Activity' }).click();
        await page.locator('header.top h1', { hasText: 'Activity' }).waitFor();
      } finally {
        await page.evaluate(() => {
          window.__TEST_UPLOAD_GATE_RELEASE__?.();
          delete window.__TEST_UPLOAD_GATE_RELEASE__;
          delete window.__LEGION_MOCK_UPLOAD_GATE__;
        });
      }
      await tracker.waitForLocator(
        page.locator('.row', { hasText: /Upload-\d+\.jpg/ }).first(),
        'gated upload row on Activity',
      );
      await waitForLayoutSettled(page, 2);
      assert.equal(
        await page.locator('.toast-banner').count(),
        0,
        'Transfer-started toast must not be shown when already on Activity',
      );

      // Resuming a failed transfer on Activity also shows no started toast.
      tracker.setStep('Case 2b: resume failed transfer on Activity');
      await page.goto(`${server.url}/?mock=transfers#/activity`, { waitUntil: 'domcontentloaded' });
      const failedRow = page.locator('.act', { hasText: 'photos-backup.zip' });
      await failedRow.getByRole('button', { name: 'Resume' }).click();
      await failedRow.locator('.state.running').waitFor();
      assert.equal(await page.locator('.toast-banner').count(), 0);

      // Case 3: Transfer finishes on its own -> toast goes away by itself without clicking Dismiss,
      // strictly before the 8s fallback timeout.
      tracker.setStep('Case 3: toast auto-dismisses on transfer completion');
      await page.goto(`${server.url}/?mock#/files/tower//home/me/Documents`, { waitUntil: 'domcontentloaded' });
      await page.locator('.list a.row', { hasText: 'README.md' }).waitFor();
      await page.locator('.dock button[aria-label="More"]').click();
      await page.locator('.sheet button.row', { hasText: /Add from this/ }).click();
      await tracker.waitForLocator(
        page.locator('.toast-banner', { hasText: 'Uploading to tower.' }),
        'upload started toast',
      );
      const toastShownAt = Date.now();
      await tracker.waitForLocator(page.locator('.toast-banner'), 'upload toast to auto-dismiss on finish', {
        state: 'hidden',
        timeout: 7_500,
      });
      const elapsedMs = Date.now() - toastShownAt;
      assert.ok(
        elapsedMs < 7_500,
        `Expected toast to auto-dismiss on transfer finish (before 8s fallback TTL), took ${elapsedMs}ms`,
      );

      // Case 3b: Transfer fails -> started toast goes away and is replaced by its own failure message.
      tracker.setStep('Case 3b: toast replaced by failure banner');
      await page.goto(`${server.url}/?mock=fail-upload#/files/tower//home/me/Documents`, {
        waitUntil: 'domcontentloaded',
      });
      await page.locator('.list a.row', { hasText: 'README.md' }).waitFor();
      await page.locator('.dock button[aria-label="More"]').click();
      await page.locator('.sheet button.row', { hasText: /Add from this/ }).click();
      await tracker.waitForLocator(
        page.locator('.toast-banner', { hasText: 'Uploading to tower.' }),
        'failing upload started toast',
      );
      const failToast = page.locator('.toast-banner.error', {
        hasText: /Upload-\d+\.jpg may not have been uploaded\. Can't reach tower right now\./,
      });
      await tracker.waitForLocator(failToast, 'upload failure toast');
      await assertToastDoesNotCoverFirstRow(page, 'narrow failure toast');

      await ctx.close();

      // Wide desktop check: toast sits in its own row above main and never overlaps the first row.
      tracker.setStep('Case 4: wide desktop upload toast layout');
      const wideCtx = await browser.newContext({
        viewport: { width: 1100, height: 720 },
        colorScheme: 'dark',
      });
      const widePage = tracker.attach(await wideCtx.newPage(), {
        label: 'wide-toast',
        collectConsole: consoleErrors,
        collectPage: pageErrors,
      });

      await widePage.goto(`${server.url}/?mock#/files/tower//home/me/Documents`, {
        waitUntil: 'domcontentloaded',
      });
      await widePage.locator('.list a.row', { hasText: 'README.md' }).waitFor();
      await withPausedTransferPump(widePage, async () => {
        await widePage.locator('.files-wide-tools button[aria-label="More"]').click();
        await widePage.locator('.sheet button.row', { hasText: /Add from this/ }).click();
        await tracker.waitForLocator(
          widePage.locator('.toast-banner', { hasText: 'Uploading to tower.' }),
          'wide upload toast banner',
        );
        await assertToastDoesNotCoverFirstRow(widePage, 'wide upload toast');
      });
      await wideCtx.close();

      assert.deepEqual(pageErrors, [], `Uncaught page errors (toast rules): ${pageErrors.join('\n')}`);
      assert.deepEqual(consoleErrors, [], `Console/CSP errors (toast rules): ${consoleErrors.join('\n')}`);
    } finally {
      await browser.close();
      await server.stop();
    }
  },
);

browserTest(
  'Files viewer: honest media errors, in-place Open in another app progress/cancel/no-handler, refused-type gating, machine previews, and extensionless text',
  { timeout: 90_000 },
  async (_t, tracker) => {
    const server = await startStaticUiServer();
    const browser = await launchBrowser();
    const consoleErrors = [];
    const pageErrors = [];

    try {
      const ctx = await browser.newContext({
        viewport: { width: 390, height: 844 },
        colorScheme: 'dark',
      });
      const page = tracker.attach(await ctx.newPage(), {
        label: 'formats',
        collectConsole: consoleErrors,
        collectPage: pageErrors,
      });

    await page.goto(`${server.url}/?mock=formats#/files/tower//home/me/Formats`, {
      waitUntil: 'domcontentloaded',
    });
    await page.locator('header.top h1', { hasText: 'Formats' }).waitFor();

    // 1. Server 413, 502, mid-stream truncation, and unrouted mint errors NEVER claim "can't play".
    for (const [fileName, expectedText] of [
      ['fail-413.flac', 'Too large to show here.'],
      ['fail-502.flac', "Can't reach tower right now."],
      ['fail-truncated.flac', "Can't reach tower right now."],
      ['no-route.flac', 'Machine tower is not paired on this device.'],
    ]) {
      await page.locator('.list a.row', { hasText: fileName }).click();
      await page.locator('.viewer').getByText(expectedText).first().waitFor({ timeout: 5000 });
      const text = await page.locator('.viewer').innerText();
      assert.ok(
        !/can't play/i.test(text),
        `${fileName} must NEVER say "can't play": ${text}`,
      );
      if (fileName === 'fail-truncated.flac') {
        assert.ok(
          !text.includes('stream_failed') && !text.includes('HTTP 206'),
          `plain mode must hide stream_failed/HTTP status: ${text}`,
        );
      }
      await page.locator('.viewer-top button[aria-label="Close"]').click();
      await page.locator('.viewer').waitFor({ state: 'hidden' });
    }

    // 1b. Relayed mid-stream failures (audio + picture) and old-relay errors on `studio` reach
    // the viewer as the plain transport sentence — never "can't play" or "can't show".
    await page.goto(`${server.url}/?mock=formats#/files/studio//home/me/Formats`, {
      waitUntil: 'domcontentloaded',
    });
    await page.locator('header.top h1', { hasText: 'Formats' }).waitFor();
    for (const [fileName, expectedSentence, forbiddenRe] of [
      ['relay-mid-fail.flac', "Can't reach studio right now.", /can't play/i],
      ['relay-mid-fail.png', "Can't reach studio right now.", /can't show/i],
      [
        'relay-too-old.flac',
        'tower needs an update before it can pass files along from studio.',
        /can't play|isn't available/i,
      ],
    ]) {
      await page.locator('.list a.row', { hasText: fileName }).click();
      await page.locator('.viewer').getByText(expectedSentence).first().waitFor({ timeout: 5000 });
      const text = await page.locator('.viewer').innerText();
      assert.ok(
        !forbiddenRe.test(text),
        `${fileName} must never show format/decode blame: ${text}`,
      );
      assert.ok(
        !text.includes('stream_failed') && !text.includes('relay_too_old'),
        `${fileName} must hide raw technical reasons in plain mode: ${text}`,
      );
      await page.locator('.viewer-top button[aria-label="Close"]').click();
      await page.locator('.viewer').waitFor({ state: 'hidden' });
    }
    await page.goto(`${server.url}/?mock=formats#/files/tower//home/me/Formats`, {
      waitUntil: 'domcontentloaded',
    });
    await page.locator('header.top h1', { hasText: 'Formats' }).waitFor();

    // 2. Known-unplayable formats (WMA, AVI) skip the media player and offer Open in another app.
    await page.locator('.list a.row', { hasText: 'legacy-track.wma' }).click();
    await page.locator('.viewer').getByText("This phone can't play WMA audio.").waitFor();
    assert.equal(await page.locator('audio[data-legion-music-audio][src]').count(), 0);
    await page.locator('.viewer').getByRole('button', { name: 'Open in another app' }).waitFor();
    await page.locator('.viewer-top button[aria-label="Close"]').click();

    await page.locator('.list a.row', { hasText: 'legacy-clip.avi' }).click();
    await page.locator('.viewer').getByText("This phone can't play AVI video.").waitFor();
    assert.equal(await page.locator('.viewer video').count(), 0);
    await page.locator('.viewer-top button[aria-label="Close"]').click();

    // 3. HEIC tries machine-made fs.thumb preview with quiet note; DNG with failed thumb falls back cleanly.
    await page.locator('.list a.row', { hasText: 'iphone-shot.heic' }).click();
    await page.locator('.viewer img.viewer-img').waitFor();
    await page.locator('.viewer-preview-note', { hasText: 'Preview' }).waitFor();
    await page.locator('.viewer-bar').getByRole('button', { name: 'Open in…' }).waitFor();
    await page.locator('.viewer-top button[aria-label="Close"]').click();

    await page.locator('.list a.row', { hasText: 'camera-raw.dng' }).click();
    await page.locator('.viewer').getByText("This phone can't show this kind of picture.").waitFor();
    await page.locator('.viewer').getByRole('button', { name: 'Open in another app' }).waitFor();
    await page.locator('.viewer-top button[aria-label="Close"]').click();

    // 4. Extensionless README probes fs.read and opens as text; hides Open in...
    await page.locator('.list a.row', { hasText: 'README' }).click();
    await page.locator('.viewer pre.viewer-text', { hasText: 'Plain text without an extension.' }).waitFor();
    assert.equal(await page.locator('.viewer-bar button', { hasText: 'Open in' }).count(), 0);
    await page.locator('.viewer-top button[aria-label="Close"]').click();

    // 5. Refused types (.apk, .svg) NEVER offer "Open in another app" or bottom-bar "Open in...".
    for (const refused of ['installer.apk', 'diagram.svg']) {
      await page.locator('.list a.row', { hasText: refused }).click();
      await page.locator('.viewer').waitFor();
      assert.equal(
        await page.locator('.viewer button', { hasText: 'Open in another app' }).count(),
        0,
        `${refused} must not offer Open in another app`,
      );
      assert.equal(
        await page.locator('.viewer-bar button', { hasText: 'Open in' }).count(),
        0,
        `${refused} must not offer Open in…`,
      );
      await page.locator('.viewer-top button[aria-label="Close"]').click();
    }

    // 6. "Open in another app" shows visible in-place "Getting it ready… X of Y" progress + Cancel,
    // leaving the song's screen keeps it in the small player, and dismissing the small player revokes its URL.
    await page.locator('.list a.row', { hasText: 'studio-master.flac' }).click();
    await page.locator('.viewer .music-screen').waitFor();
    const flacAudio = page.locator('audio[data-legion-music-audio][src]');
    await flacAudio.waitFor({ state: 'attached' });
    const flacUrl = await flacAudio.getAttribute('src');
    assert.ok(flacUrl, 'expected minted audio content URL');
    await page.locator('.music-top button[aria-label="More options"]').click();
    await page.locator('.sheet button', { hasText: 'Open in another app' }).click();
    const banner = page.locator('.viewer-open-banner');
    await banner.waitFor();
    await banner.getByText(/Getting it ready…/).waitFor();
    await banner.getByRole('button', { name: 'Cancel' }).click();
    await banner.waitFor({ state: 'hidden' });
    await page.locator('.music-top button[aria-label="Close"]').click();
    await tracker.waitForLocator(page.locator('.viewer'), 'FLAC viewer closed', { state: 'hidden' });
    await tracker.waitForLocator(page.locator('.mini-player'), 'FLAC small player bar');
    const miniRect = await page.locator('.mini-player').boundingBox();
    await page.mouse.move(miniRect.x + miniRect.width / 2, miniRect.y + 12);
    await page.mouse.down();
    await page.mouse.move(miniRect.x + miniRect.width / 2, miniRect.y + 56, { steps: 6 });
    await page.mouse.up();
    await tracker.waitForLocator(page.locator('.mini-player'), 'FLAC small player dismissed', {
      state: 'detached',
    });
    const revokedAfterClose = await page.evaluate(() => window.__LEGION_MOCK_REVOKED_URLS__ || []);
    assert.ok(
      revokedAfterClose.includes(flacUrl),
      `closing viewer must revoke minted URL ${flacUrl}, saw ${JSON.stringify(revokedAfterClose)}`,
    );

    // 6b. Moving to another picture in the mounted viewer immediately revokes the previous URL,
    // and closing revokes the active one.
    await page.goto(`${server.url}/?mock=formats#/files/tower//home/me/Videos/Holiday`, {
      waitUntil: 'domcontentloaded',
    });
    await page.locator('.grid a.cell[aria-label="IMG_2041.jpg"]').click();
    const imgEl = page.locator('.viewer img.viewer-img');
    await imgEl.waitFor();
    const firstPicUrl = await imgEl.getAttribute('src');
    assert.ok(firstPicUrl, 'expected first picture URL');
    await page.keyboard.press('ArrowRight');
    await page.locator('.viewer-top .name', { hasText: 'IMG_2042.jpg' }).waitFor();
    await tracker.waitForFn(
      page,
      (prev) => {
        const cur = document.querySelector('.viewer img.viewer-img')?.getAttribute('src');
        return Boolean(cur && cur !== prev);
      },
      firstPicUrl,
      'next picture src after ArrowRight',
    );
    const secondPicUrl = await imgEl.getAttribute('src');
    const revokedAfterSwitch = await page.evaluate(() => window.__LEGION_MOCK_REVOKED_URLS__ || []);
    assert.ok(
      revokedAfterSwitch.includes(firstPicUrl),
      'switching files in viewer must revoke the previous picture URL',
    );
    await page.locator('.viewer-top button[aria-label="Close"]').click();
    await page.locator('.viewer').waitFor({ state: 'hidden' });
    const revokedAfterSecondClose = await page.evaluate(() => window.__LEGION_MOCK_REVOKED_URLS__ || []);
    assert.ok(
      revokedAfterSecondClose.includes(secondPicUrl),
      'closing viewer after switching files must revoke the second picture URL',
    );

    // 7. When no app handles the file type (?mock=formats,no-handler), viewer shows an honest
    // message in place and offers Download instead of silently doing nothing.
    tracker.setStep('no-handler fallback message');
    await page.goto(`${server.url}/?mock=formats,no-handler#/files/tower//home/me/Formats`, {
      waitUntil: 'domcontentloaded',
    });
    await page.locator('.list a.row', { hasText: 'legacy-track.wma' }).click();
    await page.locator('.viewer').getByRole('button', { name: 'Open in another app' }).click();
    await page.locator('.viewer').getByText(/Getting it ready…/).waitFor();
    await tracker.waitForLocator(
      page.locator('.viewer').getByText('No app on this phone can open this file.'),
      'no-handler error message',
    );
    await page.locator('.viewer').getByRole('button', { name: 'Download', exact: true }).waitFor();

    await ctx.close();

    assert.deepEqual(pageErrors, [], `Uncaught page errors (formats): ${pageErrors.join('\n')}`);
    assert.deepEqual(consoleErrors, [], `Console/CSP errors (formats): ${consoleErrors.join('\n')}`);
  } finally {
    await browser.close();
    await server.stop();
  }
});

browserTest(
  'Files viewer: a file on this computer opens in place, shows in its folder, and is never downloaded; other machines keep the copy flow',
  { timeout: 90_000 },
  async (_t, tracker) => {
    const server = await startStaticUiServer();
    const browser = await launchBrowser();
    const consoleErrors = [];
    const pageErrors = [];

    try {
      const ctx = await browser.newContext({ viewport: { width: 760, height: 860 }, colorScheme: 'dark' });
      const page = tracker.attach(await ctx.newPage(), {
        label: 'local-open',
        collectConsole: consoleErrors,
        collectPage: pageErrors,
      });
      const viewer = page.locator('.viewer');
      const openCalls = () => page.evaluate(() => window.__LEGION_MOCK_OPEN_IN_PLACE_CALLS__ || []);
      const revealCalls = () => page.evaluate(() => window.__LEGION_MOCK_REVEAL_CALLS__ || []);
      const openTrack = async () => {
        await page.locator('.list a.row', { hasText: 'legacy-track.wma' }).click();
        await viewer.getByRole('button', { name: 'Open in another app' }).waitFor();
      };
      const closeViewer = async () => {
        await page.locator('.viewer-top button[aria-label="Close"]').click();
        await viewer.waitFor({ state: 'hidden' });
      };

      tracker.setStep('local file: in place, no download');
      await page.goto(`${server.url}/?mock=formats,local=tower#/files/tower//home/me/Formats`, {
        waitUntil: 'domcontentloaded',
      });
      await page.locator('header.top h1', { hasText: 'Formats' }).waitFor();
      await openTrack();
      assert.equal(await viewer.locator('button', { hasText: /Download/ }).count(), 0, 'no Download for a local file');
      await viewer.getByRole('button', { name: 'Show in folder' }).waitFor();
      // One set of actions: the card's. The bar belongs to a file that is on screen.
      assert.equal(await page.locator('.viewer-bar').count(), 0);
      const cardActions = page.locator('.viewer .viewer-card-actions');
      const cardOpen = cardActions.getByRole('button', { name: 'Open in another app' });
      const widthBefore = await cardOpen.evaluate((el) => el.offsetWidth);

      // Pressing twice opens once; the button turns, with no progress card or banner.
      const opening = cardActions.locator('button[aria-busy="true"]', { hasText: 'Open in another app' });
      await Promise.all([opening.waitFor(), cardActions.locator('button').first().dblclick()]);
      assert.equal(await opening.evaluate((el) => el.offsetWidth), widthBefore, 'the busy label keeps the button size');
      assert.equal(await page.locator('.viewer-track, .viewer-open-banner').count(), 0);
      await cardOpen.waitFor();
      assert.deepEqual(await openCalls(), [{ machine: 'tower', path: '/home/me/Formats/legacy-track.wma' }]);
      assert.equal(await page.locator('.viewer-track, .viewer-open-banner').count(), 0);

      // More holds only what the card does not show, and still no Download.
      await page.locator('.viewer-top button[aria-label="More options"]').click();
      const sheet = page.locator('.sheet');
      await sheet.waitFor();
      assert.equal(await sheet.locator('button', { hasText: /Download/ }).count(), 0);
      assert.equal(await sheet.getByRole('button', { name: 'Show in folder' }).count(), 0, 'already on the card');
      assert.equal(await sheet.getByRole('button', { name: 'Open in another app' }).count(), 0, 'already on the card');
      await page.keyboard.press('Escape');
      await sheet.waitFor({ state: 'hidden' });
      await viewer.getByRole('button', { name: 'Show in folder' }).click();
      assert.deepEqual(await revealCalls(), [{ machine: 'tower', path: '/home/me/Formats/legacy-track.wma' }]);

      tracker.setStep('local file: no app, failure, gone');
      await page.evaluate(() => window.__LEGION_MOCK__.setLocalOpenOutcome('no_handler'));
      await viewer.getByRole('button', { name: 'Open in another app' }).click();
      await viewer.getByText('No app on this computer can open this file.', { exact: true }).waitFor();
      const noAppReveal = viewer.getByRole('button', { name: 'Show in folder' });
      assert.match(await noAppReveal.getAttribute('class'), /\bprimary\b/, 'reveal is the primary action');
      assert.equal(await viewer.getByRole('button', { name: 'Try again' }).count(), 0);
      await noAppReveal.click();
      assert.equal((await revealCalls()).length, 2);

      // The card no longer offers opening, so the menu does.
      await page.evaluate(() => window.__LEGION_MOCK__.setLocalOpenOutcome('failed'));
      await page.locator('.viewer-top button[aria-label="More options"]').click();
      await sheet.getByRole('button', { name: 'Open in another app' }).click();
      await viewer.getByText("This computer couldn't start an app for this file.").waitFor();
      assert.match(await viewer.getByRole('button', { name: 'Try again' }).getAttribute('class'), /\bprimary\b/);
      assert.doesNotMatch(
        await viewer.getByRole('button', { name: 'Show in folder' }).getAttribute('class'),
        /\bprimary\b/,
      );

      await page.evaluate(() => window.__LEGION_MOCK__.setLocalOpenOutcome('not_found'));
      await viewer.getByRole('button', { name: 'Try again' }).click();
      await viewer.getByText('This file is no longer there.').waitFor();
      assert.equal(await viewer.getByRole('button', { name: 'Try again' }).count(), 0);
      assert.equal(await viewer.getByRole('button', { name: 'Show in folder' }).count(), 0);
      await closeViewer();

      // The item sheet offers Show in folder in Download's place.
      await page.locator('.list a.row', { hasText: 'legacy-track.wma' }).click({ button: 'right' });
      const itemSheet = page.locator('.sheet');
      await itemSheet.getByRole('button', { name: 'Show in folder' }).waitFor();
      assert.equal(await itemSheet.locator('button.row', { hasText: /Download/ }).count(), 0);
      await itemSheet.getByRole('button', { name: 'Show in folder' }).click();
      await itemSheet.waitFor({ state: 'hidden' });
      assert.equal((await revealCalls()).length, 3);

      // Nothing was copied: Activity has no row for the file.
      await page.goto(`${server.url}/?mock=formats,local=tower#/activity`, { waitUntil: 'domcontentloaded' });
      await page.locator('main.main .list').first().waitFor();
      assert.equal(await page.locator('main.main .row', { hasText: 'legacy-track.wma' }).count(), 0);

      tracker.setStep('other machine: copy flow unchanged');
      await page.goto(`${server.url}/?mock=formats,local=studio#/files/tower//home/me/Formats`, {
        waitUntil: 'domcontentloaded',
      });
      await page.locator('header.top h1', { hasText: 'Formats' }).waitFor();
      await page.locator('.list a.row', { hasText: 'legacy-track.wma' }).click({ button: 'right' });
      await page.locator('.sheet button.row', { hasText: /Download to this/ }).waitFor();
      assert.equal(await page.locator('.sheet').getByRole('button', { name: 'Show in folder' }).count(), 0);
      await page.locator('.scrim').click({ position: { x: 10, y: 10 } });
      await page.locator('.sheet').waitFor({ state: 'hidden' });
      await openTrack();
      await viewer.getByRole('button', { name: 'Download', exact: true }).waitFor();
      assert.equal(await viewer.getByRole('button', { name: 'Show in folder' }).count(), 0);
      await page.locator('.viewer-top button[aria-label="More options"]').click();
      await page.locator('.sheet').waitFor();
      assert.equal(await page.locator('.sheet').getByRole('button', { name: 'Show in folder' }).count(), 0);
      await page.locator('.scrim').click({ position: { x: 10, y: 10 } });
      await page.locator('.sheet').waitFor({ state: 'hidden' });
      await viewer.getByRole('button', { name: 'Open in another app' }).click();
      await viewer.getByText(/Getting it ready…/).waitFor();
      await viewer.getByRole('button', { name: 'Cancel' }).click();
      assert.deepEqual(await openCalls(), []);

      tracker.setStep('Activity: show a finished download in its folder');
      await page.goto(`${server.url}/?mock#/activity`, { waitUntil: 'domcontentloaded' });
      const doneRow = '.act:has-text("Tickets.pdf")';
      await page.locator(doneRow).waitFor();
      const showCalls = () => page.evaluate(() => window.__LEGION_MOCK_SHOW_IN_FOLDER_CALLS__ || []);
      // A visible button at the end of the row.
      const inlineReveal = page.locator(doneRow).getByRole('button', { name: 'Show in folder, Downloaded Tickets.pdf', exact: true });
      await inlineReveal.waitFor();
      assert.equal(await inlineReveal.locator('use').getAttribute('href'), '#i-files');
      const geometry = await inlineReveal.evaluate((btn) => {
        const box = btn.getBoundingClientRect();
        const glyph = btn.querySelector('svg').getBoundingClientRect();
        const row = btn.closest('.act').getBoundingClientRect();
        return {
          dx: glyph.left + glyph.width / 2 - (box.left + box.width / 2),
          dy: glyph.top + glyph.height / 2 - (box.top + box.height / 2),
          rowDy: box.top + box.height / 2 - (row.top + row.height / 2),
          glyphRightInset: row.right - glyph.right,
          textInset: Number.parseFloat(getComputedStyle(btn.closest('.act').querySelector('.row')).paddingRight),
          restColor: getComputedStyle(btn).color,
        };
      });
      assert.ok(Math.abs(geometry.dx) <= 0.5 && Math.abs(geometry.dy) <= 0.5, `glyph centred: ${JSON.stringify(geometry)}`);
      assert.ok(Math.abs(geometry.rowDy) <= 0.5, `button centred on the row: ${JSON.stringify(geometry)}`);
      assert.ok(Math.abs(geometry.glyphRightInset - geometry.textInset) <= 0.5, `glyph on the row's content edge: ${JSON.stringify(geometry)}`);
      await page.locator(doneRow).hover();
      await page.waitForTimeout(200);
      assert.notEqual(
        await inlineReveal.evaluate((btn) => getComputedStyle(btn).color),
        geometry.restColor,
        'quiet at rest, clearer when the row is hovered',
      );
      await inlineReveal.click();
      assert.deepEqual(await showCalls(), [{ id: 'dt-done-1' }]);
      assert.ok(page.url().endsWith('#/activity'), 'the button does not open the download');
      await page.mouse.move(0, 0);
      // Tab from the row itself reaches the button next.
      await page.locator(doneRow).locator('button.row').focus();
      await page.keyboard.press('Tab');
      assert.ok(
        await inlineReveal.evaluate((btn) => btn === document.activeElement && btn.matches(':focus-visible')),
        'keyboard focus lands on the button and is visible',
      );
      await page.keyboard.press('Enter');
      assert.deepEqual(await showCalls(), [{ id: 'dt-done-1' }, { id: 'dt-done-1' }]);
      // A download moved or deleted since says so in the same words as opening it.
      await page.evaluate(() => {
        window.__LEGION_MOCK_GONE_DOWNLOADS__ = ['dt-done-1'];
      });
      await inlineReveal.click();
      await page.locator('.toast-banner', { hasText: /^No longer on this computer\./ }).waitFor();
      assert.equal((await showCalls()).length, 3);

      await ctx.close();
      assert.deepEqual(pageErrors, [], `Uncaught page errors (local open): ${pageErrors.join('\n')}`);
      assert.deepEqual(consoleErrors, [], `Console/CSP errors (local open): ${consoleErrors.join('\n')}`);
    } finally {
      await browser.close();
      await server.stop();
    }
  },
);

async function maybeOldShot(page, name) {
  if (!OLD_SHOTS_DIR) return;
  fs.mkdirSync(OLD_SHOTS_DIR, { recursive: true });
  await setTheme(page, 'dark');
  await page.screenshot({ path: path.join(OLD_SHOTS_DIR, `${name}-dark.png`) });
  await setTheme(page, 'light');
  await page.screenshot({ path: path.join(OLD_SHOTS_DIR, `${name}-light.png`) });
  await setTheme(page, 'dark');
}

async function assertNoPlainLeaks(page, label) {
  const text = await page.locator('body').innerText();
  const toolMatches = [...new Set(text.match(CATALOG_TOOL_RE) || [])];
  assert.deepEqual(toolMatches, [], `Tool name(s) leaked in plain mode (${label}): ${toolMatches.join(', ')}`);
  assert.ok(!/legion\s+help\b/i.test(text), `CLI help hint leaked in plain mode (${label}): ${text}`);
  assert.ok(!text.includes('`'), `Backtick leaked in plain mode (${label}): ${text}`);
}

async function assertNoProtocolErrors(page, label) {
  const bad = await page.evaluate(() =>
    (window.__LEGION_MOCK_ERRORS__ || []).filter(
      (e) => e.code === 'invalid_args' || e.code === 'unknown_tool',
    ),
  );
  assert.deepEqual(bad, [], `Unexpected invalid_args/unknown_tool errors (${label}): ${JSON.stringify(bad)}`);
}

browserTest(
  'Old machine (05ba1ef fixture) at 412x915: quiet note, bottom dock in machine > Files, client sort/filter, 500-cap, search, viewer & download',
  { timeout: 90_000 },
  async (_t, tracker) => {
    const server = await startStaticUiServer();
    const browser = await launchBrowser();
    const consoleErrors = [];
    const pageErrors = [];

    try {
      const ctx = await browser.newContext({
        viewport: { width: 412, height: 915 },
        colorScheme: 'dark',
      });
      const page = tracker.attach(await ctx.newPage(), {
        label: 'old-machine',
        collectConsole: consoleErrors,
        collectPage: pageErrors,
      });

    // 1. Open studio from Machines list -> Overview shows the quiet one-line note once, with no button.
    await page.goto(`${server.url}/?mock=multi,mixed#/machines`, { waitUntil: 'domcontentloaded' });
    await page.locator('a.machine', { hasText: 'studio' }).waitFor();
    await assertNoPlainLeaks(page, 'machines list');

    await page.locator('a.machine', { hasText: 'studio' }).click();
    await page.locator('header.top h1', { hasText: 'studio' }).waitFor();
    const overviewNote = page.locator('.older-note');
    await overviewNote.waitFor();
    assert.equal(await overviewNote.count(), 1);
    assert.equal(
      (await overviewNote.innerText()).trim(),
      'studio runs an older Legion, so some things are simpler here.',
    );
    assert.equal(await overviewNote.locator('button, a').count(), 0, 'Older note must not contain a button');
    // Overview shows the meters studio actually reports, omits "Using it now" (no sys.procs group),
    // and produces zero rejected protocol calls.
    await page.locator('.ov-line', { hasText: 'Processor' }).waitFor();
    await page.locator('.ov-line', { hasText: 'Memory' }).waitFor();
    await page.locator('.ov-line', { hasText: 'Storage' }).waitFor();
    assert.equal(
      await page.locator('.label', { hasText: 'Using it now' }).count(),
      0,
      'Old machine Overview must omit "Using it now" when sys.procs lacks group',
    );
    await waitForLayoutSettled(page, 2);
    await assertNoProtocolErrors(page, 'studio overview');
    await assertNoPlainLeaks(page, 'studio overview');
    await maybeOldShot(page, '01-old-machine-overview');

    // 2. Open studio > Files -> search/sort/grid/more live in bottom thumb dock (not at top!).
    await page.getByRole('tab', { name: 'Files' }).click();
    await page.locator('.list a.row', { hasText: 'Documents' }).waitFor();
    assert.equal(await page.locator('.files-wide-tools').count(), 0, 'Phone machine > Files must not put tools at top');
    const dock = page.locator('.dock.tools');
    await dock.waitFor();
    const layoutBoxes = await page.evaluate(() => {
      const main = document.querySelector('main.main')?.getBoundingClientRect();
      const d = document.querySelector('.dock.tools')?.getBoundingClientRect();
      const nav = document.querySelector('nav.nav')?.getBoundingClientRect();
      return {
        mainBottom: main?.bottom || 0,
        dockTop: d?.top || 0,
        dockBottom: d?.bottom || 0,
        navTop: nav?.top || 0,
        overflow: document.documentElement.scrollWidth - window.innerWidth,
      };
    });
    assert.ok(
      layoutBoxes.dockTop >= layoutBoxes.mainBottom - 2,
      `machine > Files dock must sit below main (${JSON.stringify(layoutBoxes)})`,
    );
    assert.ok(
      layoutBoxes.dockBottom <= layoutBoxes.navTop + 2,
      `machine > Files dock must sit above bottom nav (${JSON.stringify(layoutBoxes)})`,
    );
    assert.ok(layoutBoxes.overflow <= 1, `Horizontal overflow on machine > Files: ${layoutBoxes.overflow}px`);
    assert.equal(await page.locator('.older-note').count(), 1);
    await assertNoPlainLeaks(page, 'machine > files');
    await maybeOldShot(page, '02-old-machine-files-dock');

    // 3. Open studio > Documents: kind icons only (no fs.thumb), no stars, and NO repeated older-note in subfolders.
    await page.locator('.list a.row', { hasText: 'Documents' }).click();
    await page.locator('header.top h1', { hasText: 'Documents' }).waitFor();
    await page.locator('.list a.row', { hasText: 'design-notes.md' }).waitFor();
    assert.equal(await page.locator('.older-note').count(), 0, 'Older-note must not repeat inside subfolders');
    assert.equal(await page.locator('.list img').count(), 0, 'Old machine must not render fetched thumbnails');
    assert.equal(await page.locator('.list .star').count(), 0, 'Old machine must not show stars');
    await assertNoPlainLeaks(page, 'old studio Documents');
    await maybeOldShot(page, '03-old-files-documents');

    // 4. Client-side sort (Largest first) & kind filter (Pictures) work with zero server invalid_args.
    await page.locator('.dock.tools button[aria-label="More"]').click();
    await page.locator('.sheet button.row', { hasText: 'Sort and filter' }).click();
    const sortSheet = page.locator('.sheet');
    await sortSheet.waitFor();
    await sortSheet.locator('button.row', { hasText: 'Largest first' }).click();
    await sortSheet.waitFor({ state: 'hidden' });

    const largestTitles = await page.locator('.list a.row .title').allTextContents();
    assert.equal(largestTitles[0], 'Clip.mp4', 'Largest file sorted first client-side');
    assert.equal(largestTitles[1], 'archive.zip', 'Second largest file sorted second client-side');
    assert.ok(
      largestTitles.indexOf('Poster.jpg') < largestTitles.indexOf('avatar.png'),
      `Expected Poster.jpg before avatar.png when sorted largest first, got ${JSON.stringify(largestTitles)}`,
    );

    // Filter by kind: Pictures.
    await page.locator('.dock.tools button[aria-label="More"]').click();
    await page.locator('.sheet button.row', { hasText: 'Sort and filter' }).click();
    const filterSheet = page.locator('.sheet');
    await filterSheet.waitFor();
    await filterSheet.locator('.chips button', { hasText: 'Pictures' }).click();
    await filterSheet.waitFor({ state: 'hidden' });

    await page.locator('.folder-filter-bar', { hasText: 'Showing Pictures' }).waitFor();
    const picTitles = await page.locator('.list a.row .title').allTextContents();
    assert.deepEqual(picTitles, ['Poster.jpg', 'avatar.png']);
    await assertNoPlainLeaks(page, 'old studio sorted & filtered');
    await maybeOldShot(page, '04-old-sorted-filtered');

    // Clear filter.
    await page.locator('.folder-filter-bar button', { hasText: 'Show all' }).click();
    await page.locator('.list a.row', { hasText: 'design-notes.md' }).waitFor();

    // 5. BigFolder (sibling of Documents under Home) hits old 500-item limit -> quiet truncation line at foot.
    await page.locator('nav.where a', { hasText: 'Home' }).click();
    await page.locator('.older-note').waitFor();
    assert.equal(await page.locator('.older-note').count(), 1, 'Older-note shows once at studio Home root');
    await page.locator('.list a.row', { hasText: 'BigFolder' }).click();
    await page.locator('header.top h1', { hasText: 'BigFolder' }).waitFor();
    assert.equal(await page.locator('.older-note').count(), 0, 'Older-note must not repeat inside BigFolder');
    const limitNote = page.locator('.folder-limit-note');
    await limitNote.waitFor();
    assert.equal(
      (await limitNote.innerText()).trim(),
      'Showing the first 500. Update Legion on studio to see everything.',
    );
    await assertNoPlainLeaks(page, 'old studio BigFolder 500 limit');
    await page.goBack();
    await page.locator('.list a.row', { hasText: 'Documents' }).click();
    await page.locator('header.top h1', { hasText: 'Documents' }).waitFor();

    // 6. Open small picture inline, text file inline, large picture fallback + download, and video fallback.
    await page.locator('.list a.row', { hasText: 'avatar.png' }).click();
    await page.locator('.viewer img.viewer-img').waitFor({ timeout: 5000 });
    assert.equal(await page.locator('.viewer-bar button', { hasText: 'Star' }).count(), 0);
    await page.locator('.viewer-top button[aria-label="Close"]').click();
    await page.locator('.viewer').waitFor({ state: 'hidden' });

    await page.locator('.list a.row', { hasText: 'design-notes.md' }).click();
    await page.locator('.viewer pre.viewer-text', { hasText: 'Design notes' }).waitFor();
    await page.locator('.viewer-top button[aria-label="Close"]').click();
    await page.locator('.viewer').waitFor({ state: 'hidden' });

    await page.locator('.list a.row', { hasText: 'Poster.jpg' }).click();
    await page.locator('.viewer').getByText('Legion on studio needs an update to show pictures here.').waitFor();
    await page.locator('.viewer').getByRole('button', { name: 'Download', exact: true }).click();
    await page.locator('.viewer-open-banner', { hasText: 'Downloading.' }).waitFor();
    await page.locator('.viewer-top button[aria-label="Close"]').click();
    await page.locator('.viewer').waitFor({ state: 'hidden' });
    const dismissBtn = page.locator('.toast-banner button[aria-label="Dismiss"]');
    if (await dismissBtn.count()) await dismissBtn.click();

    await page.locator('.list a.row', { hasText: 'Clip.mp4' }).click();
    await page.locator('.viewer').getByText("Legion on studio needs an update to play video here.").waitFor();
    await page.locator('.viewer').getByRole('button', { name: 'Download', exact: true }).waitFor();
    await page.locator('.viewer-top button[aria-label="Close"]').click();
    await page.locator('.viewer').waitFor({ state: 'hidden' });

    // 7. Search on studio: More filters hidden, name search uses glob + client filter, zero invalid_args.
    await page.locator('.dock.tools input[type="search"]').fill('design');
    await page.locator('header.top h1', { hasText: 'Search' }).waitFor();
    await page.locator('.list a.row', { hasText: 'design-notes.md' }).waitFor();
    assert.equal(
      await page.locator('.filters button', { hasText: 'More filters' }).count(),
      0,
      'More filters must be hidden when searching an older machine without size/date search filters',
    );
    await assertNoPlainLeaks(page, 'old studio search');
    await maybeOldShot(page, '05-old-search');

    // 8. Check Activity, the action index, and Settings with Technical details off for plain-mode cleanliness.
    await page.goto(`${server.url}/?mock=multi,mixed#/activity`, { waitUntil: 'domcontentloaded' });
    await page.locator('header.top h1', { hasText: 'Activity' }).waitFor();
    await assertNoPlainLeaks(page, 'activity plain');
    await page.goto(`${server.url}/?mock=multi,mixed#/actions`, { waitUntil: 'domcontentloaded' });
    await page.getByRole('combobox', { name: 'Jump to' }).waitFor();
    await assertNoPlainLeaks(page, 'actions plain');
    await page.goto(`${server.url}/?mock=multi,mixed#/settings`, { waitUntil: 'domcontentloaded' });
    await page.locator('header.top h1', { hasText: 'Settings' }).waitFor();
    await assertNoPlainLeaks(page, 'settings plain');

    // 9. Turn Technical details ON -> studio Overview note reveals version, build, and missing list.
    await page.locator('label.row.switch', { hasText: 'Technical details' }).click();
    await page.goto(`${server.url}/?mock=multi,mixed#/machines/studio`, { waitUntil: 'domcontentloaded' });
    const techLine = page.locator('.older-note-tech');
    await techLine.waitFor();
    const techText = await techLine.innerText();
    assert.ok(techText.includes('0.1.0'), `Expected version in technical note, got: ${techText}`);
    assert.ok(techText.includes('05ba1ef2e385'), `Expected build in technical note, got: ${techText}`);
    assert.ok(techText.includes('fs.thumb'), `Expected missing features in technical note, got: ${techText}`);

    await assertNoProtocolErrors(page, 'old machine full journey');
    await ctx.close();

    assert.deepEqual(pageErrors, [], `Uncaught page errors (old machine): ${pageErrors.join('\n')}`);
    assert.deepEqual(consoleErrors, [], `Console/CSP errors (old machine): ${consoleErrors.join('\n')}`);
  } finally {
    await browser.close();
    await server.stop();
  }
});

browserTest(
  'Mixed-version fleet side by side (?mock=multi,mixed): current tower + old studio, cross-machine search, and Send to both ways',
  { timeout: 90_000 },
  async (_t, tracker) => {
    const server = await startStaticUiServer();
    const browser = await launchBrowser();
    const consoleErrors = [];
    const pageErrors = [];

    try {
      const ctx = await browser.newContext({
        viewport: { width: 412, height: 915 },
        colorScheme: 'dark',
      });
      const page = tracker.attach(await ctx.newPage(), {
        label: 'mixed-fleet',
        collectConsole: consoleErrors,
        collectPage: pageErrors,
      });

    // 1. Current machine (tower) keeps full features (Pinned, thumbnails, stars, no older-note).
    await page.goto(`${server.url}/?mock=multi,mixed#/files`, { waitUntil: 'domcontentloaded' });
    await page.getByText('Pinned').waitFor();
    await page.locator('a.row[href="#/files/tower/~"]').click();
    await page.locator('.list a.row', { hasText: 'Videos' }).click();
    await page.locator('.list a.row', { hasText: 'Holiday' }).click();
    await page.locator('.grid a.cell img').first().waitFor({ timeout: 5000 });
    assert.equal(await page.locator('.older-note').count(), 0, 'Current machine tower must not show older-note');

    // 2. Old machine (studio) in the exact same session degrades cleanly with zero invalid_args.
    await page.goto(`${server.url}/?mock=multi,mixed#/files/studio/~`, {
      waitUntil: 'domcontentloaded',
    });
    await page.locator('.list a.row', { hasText: 'Documents' }).waitFor();
    assert.equal(await page.locator('.older-note').count(), 1, 'Older-note shows once at studio Home root');
    await page.locator('.list a.row', { hasText: 'Documents' }).click();
    await page.locator('.list a.row', { hasText: 'design-notes.md' }).waitFor();
    assert.equal(await page.locator('.older-note').count(), 0, 'Older-note stays hidden inside subfolders');
    assert.equal(await page.locator('.list img').count(), 0);
    assert.equal(await page.locator('.list .star').count(), 0);

    // 3. Cross-machine search finds matches on both current and old machines with zero invalid_args.
    await page.goto(`${server.url}/?mock=multi,mixed#/files`, { waitUntil: 'domcontentloaded' });
    await page.locator('.dock input[aria-label="Search all machines"]').fill('notes');
    await page.locator('header.top h1', { hasText: 'Search' }).waitFor();
    await page.locator('.list a.row', { hasText: 'notes.txt' }).first().waitFor();
    await page.locator('.list a.row', { hasText: 'design-notes.md' }).first().waitFor();
    await assertNoPlainLeaks(page, 'mixed fleet cross-machine search');

    // 4. Send to from current machine (tower) -> old machine (studio).
    await page.goto(`${server.url}/?mock=multi,mixed#/files/tower//home/me/Documents`, {
      waitUntil: 'domcontentloaded',
    });
    await page.locator('.list a.row', { hasText: 'README.md' }).waitFor();
    await dispatchSwipe(page, '.swipe-row:has-text("README.md")', {
      startX: 310,
      startY: 220,
      endX: 140,
      endY: 222,
    });
    await page.locator('.swipe-row:has-text("README.md") .swipe-action', { hasText: 'Send to' }).click();
    const toOldSheet = page.locator('.sheet');
    await toOldSheet.waitFor();
    await toOldSheet.locator('button[role="radio"]', { hasText: 'studio' }).click();
    await toOldSheet.getByRole('button', { name: 'Copy to studio' }).click();
    await toOldSheet.waitFor({ state: 'hidden' });
    await page.locator('.toast-banner', { hasText: /Copying README\.md to studio/ }).waitFor();

    // 5. Send to from old machine (studio) -> current machine (tower).
    await page.goto(`${server.url}/?mock=multi,mixed#/files/studio//home/me/Documents`, {
      waitUntil: 'domcontentloaded',
    });
    await page.locator('.list a.row', { hasText: 'design-notes.md' }).waitFor();
    await dispatchSwipe(page, '.swipe-row:has-text("design-notes.md")', {
      startX: 310,
      startY: 220,
      endX: 140,
      endY: 222,
    });
    await page.locator('.swipe-row:has-text("design-notes.md") .swipe-action', { hasText: 'Send to' }).click();
    const fromOldSheet = page.locator('.sheet');
    await fromOldSheet.waitFor();
    await fromOldSheet.locator('button[role="radio"]', { hasText: 'tower' }).click();
    await fromOldSheet.getByRole('button', { name: 'Copy to tower' }).click();
    await fromOldSheet.waitFor({ state: 'hidden' });
    await page.locator('.toast-banner', { hasText: /Copying design-notes\.md to tower/ }).waitFor();

    await assertNoProtocolErrors(page, 'mixed-version fleet side-by-side');
    await ctx.close();

    assert.deepEqual(pageErrors, [], `Uncaught page errors (mixed fleet): ${pageErrors.join('\n')}`);
    assert.deepEqual(consoleErrors, [], `Console/CSP errors (mixed fleet): ${consoleErrors.join('\n')}`);
  } finally {
    await browser.close();
    await server.stop();
  }
});

browserTest(
  'desktop split view opens picture and video on This computer and remote machine and revokes every URL on close',
  { timeout: 90_000 },
  async (_t, tracker) => {
    const pngBytes = Buffer.from(SAMPLE_PNG_BASE64, 'base64');
    const webmBytes = Buffer.from(SAMPLE_VIDEO_WEBM_BASE64, 'base64');
    const mediaServer = await startStaticUiServer({
      extraHandler: (req, res) => {
        const urlPath = (req.url || '/').split('?')[0];
        if (!urlPath.startsWith('/v1/content/')) return false;
        const isVideo = urlPath.endsWith('.webm');
        const body = isVideo ? webmBytes : pngBytes;
        res.writeHead(200, {
          'Content-Type': isVideo ? 'video/webm' : 'image/png',
          'Content-Length': String(body.length),
          'Accept-Ranges': 'bytes',
          'Cache-Control': 'no-store',
        });
        res.end(body);
        return true;
      },
    });
    const baseUrl = mediaServer.url;
    const browser = await launchBrowser();

    try {
      const ctx = await browser.newContext({ viewport: { width: 1280, height: 800 } });
      const pageErrors = [];
      const consoleErrors = [];
      const page = tracker.attach(await ctx.newPage(), {
        label: 'desktop-split',
        collectConsole: consoleErrors,
        collectPage: pageErrors,
      });

    await page.addInitScript((origin) => {
      const minted = [];
      const revoked = [];
      const externalOpens = [];
      const towerOpens = new Map();
      let ticketSeq = 0;
      const nowIso = new Date().toISOString();
      const toolsList = [
        { name: 'meta.whoami', effect: 'read', input_schema: { type: 'object', properties: {} } },
        { name: 'meta.version', effect: 'read', input_schema: { type: 'object', properties: {} } },
        { name: 'meta.tools', effect: 'read', input_schema: { type: 'object', properties: {} } },
        { name: 'fleet.list', effect: 'read', input_schema: { type: 'object', properties: {} } },
        {
          name: 'fs.list',
          effect: 'read',
          input_schema: {
            type: 'object',
            properties: {
              path: { type: 'string' },
              depth: { type: 'integer' },
              hidden: { type: 'boolean' },
              limit: { type: 'integer' },
              offset: { type: 'integer' },
              sort: { type: 'string' },
              order: { type: 'string' },
              categories: { type: 'array' },
            },
          },
        },
        { name: 'fs.stat', effect: 'read', input_schema: { type: 'object', properties: { path: { type: 'string' } } } },
        { name: 'fs.read', effect: 'read', input_schema: { type: 'object', properties: { path: { type: 'string' } } } },
        {
          name: 'fs.thumb',
          effect: 'read',
          input_schema: {
            type: 'object',
            properties: { paths: { type: 'array' }, size: { type: 'integer' }, fit: { type: 'string' } },
          },
        },
      ];
      const filesFor = (home) => [
        { name: 'photo.png', path: `${home}/photo.png`, kind: 'file', size: 1024, mtime: nowIso },
        { name: 'clip.webm', path: `${home}/clip.webm`, kind: 'file', size: 4096, mtime: nowIso },
        { name: 'notes.pdf', path: `${home}/notes.pdf`, kind: 'file', size: 2048, mtime: nowIso },
      ];

      window.__DESKTOP_TRACE__ = { minted, revoked, externalOpens };
      window.__TAURI__ = {
        event: {
          listen: () => Promise.resolve(() => {}),
        },
        core: {
          Channel: class FakeChannel {
            constructor() {
              this.onmessage = null;
            }
          },
          invoke(command, payload = {}) {
            if (command === 'ready') return Promise.resolve();
            if (command === 'media_check_spec') return Promise.resolve(null);
            if (command === 'update_state') return Promise.resolve({ phase: 'up_to_date', auto_update: true });
            if (command === 'update_watch') return Promise.resolve();
            if (command === 'transfers') return Promise.resolve([]);
            if (command === 'transfer_watch') return Promise.resolve(1);
            if (command === 'transfer_unwatch') return Promise.resolve();
            if (command === 'learn') {
              return Promise.resolve({
                report: { introducer: 'local', added: [], updated: [], identity_changed: [], skipped: [] },
              });
            }
            if (command === 'state') {
              return Promise.resolve({
                ready: true,
                nodes: [
                  { node: 'local', principal: 'local', role: 'owner', via: 'local' },
                  { node: 'studio', principal: 'device:desktop', role: 'owner', via: 'ssh' },
                  { node: 'tower', principal: 'device:desktop', role: 'owner', via: 'ssh' },
                ],
                routes: { local: { kind: 'direct' }, tower: { kind: 'direct' } },
              });
            }
            if (command === 'tools') return Promise.resolve(toolsList);
            if (command === 'content_url') {
              ticketSeq += 1;
              const name = String(payload.path || 'file').split('/').pop();
              const url = `${origin}/v1/content/tok-${payload.machine}-${ticketSeq}/${name}`;
              minted.push({ machine: payload.machine, path: payload.path, url });
              return Promise.resolve({ url, expires_in: 900 });
            }
            if (command === 'content_revoke') {
              revoked.push(payload.url);
              return Promise.resolve(true);
            }
            if (command === 'content_status') {
              return Promise.resolve({ request_count: 1, status: 200, stream_failed: false, ticket_live: true });
            }
            if (command === 'transfer_open_externally') {
              if (payload.machine === 'tower') {
                // First this device's own seal refusal, which the app flags as its own; then the
                // same words without the flag, as any machine could write them. Counted per file.
                const opens = (towerOpens.get(payload.path) || 0) + 1;
                towerOpens.set(payload.path, opens);
                return Promise.reject({
                  code: 'unsupported',
                  message: 'Refused to reach tower through an unsealed relay.',
                  hint: null,
                  machine: 'tower',
                  details: { reason: 'seal_required', cause: 'relay_too_old', target: 'tower', relay: 'studio' },
                  ...(opens === 1 ? { local: true } : {}),
                });
              }
              externalOpens.push({ machine: payload.machine, path: payload.path });
              return Promise.resolve({ id: 'tr-ext-1', ok: true, opened_immediately: true });
            }
            if (command === 'call') {
              const { tool, on } = payload;
              if (tool === 'meta.whoami') {
                return Promise.resolve({
                  node: on === 'tower' ? 'tower' : 'studio',
                  principal: on === 'tower' ? 'device:desktop' : 'local',
                  role: 'owner',
                  tools: toolsList.map((t) => t.name),
                });
              }
              if (tool === 'meta.version') {
                return Promise.resolve({ node: on === 'tower' ? 'tower' : 'studio', version: '0.2.0', protocol: 1 });
              }
              if (tool === 'meta.tools') {
                return Promise.resolve({ node: on === 'tower' ? 'tower' : 'studio', tools: toolsList });
              }
              if (tool === 'fleet.list') {
                return Promise.resolve({
                  node: 'studio',
                  answered_by: 'local',
                  machines: [
                    { name: 'studio', this_node: true, os: 'linux', arch: 'x86_64', systems: [], wake_via: [] },
                    { name: 'tower', this_node: false, os: 'linux', arch: 'x86_64', systems: [], wake_via: [] },
                  ],
                });
              }
              if (tool === 'fleet.ping') {
                const machines = Array.isArray(payload.args?.machines) ? payload.args.machines : ['tower'];
                return Promise.resolve({
                  results: machines.map((m) => ({
                    machine: m,
                    reachable: true,
                    os: 'linux',
                    arch: 'x86_64',
                    version: '0.2.0',
                  })),
                });
              }
              if (tool === 'sys.info') {
                return Promise.resolve({ node: on === 'tower' ? 'tower' : 'studio', os: 'linux', arch: 'x86_64' });
              }
              if (tool === 'fs.list') {
                const home = on === 'tower' ? '/home/me/tower' : '/home/me/studio';
                return Promise.resolve({ path: home, entries: filesFor(home) });
              }
              if (tool === 'fs.thumb') {
                return Promise.resolve({ results: [] });
              }
              return Promise.resolve({});
            }
            return Promise.resolve({});
          },
        },
      };
    }, baseUrl);

    await page.goto(`${baseUrl}/#/files/studio/~`, { waitUntil: 'domcontentloaded' });
    await page.locator('.split-left a.row', { hasText: 'studio' }).waitFor({ timeout: 10_000 });
    await page.locator('.split-left a.row', { hasText: 'tower' }).waitFor({ timeout: 10_000 });
    assert.equal(await page.locator('.split-left a.row', { hasText: /^local$/i }).count(), 0);

    const openAndClose = async (machineLabel, fileName, mediaSelector) => {
      await page.locator('.split-left a.row', { hasText: machineLabel }).click();
      await page
        .locator(`.split-right a.cell[aria-label="${fileName}"], .split-right a.row:has-text("${fileName}")`)
        .first()
        .click();
      await page.locator(`.viewer ${mediaSelector}`).waitFor({ timeout: 10_000 });
      await page.locator('.viewer-top button[aria-label="Close"]').click();
      await page.locator('.viewer').waitFor({ state: 'hidden', timeout: 5_000 });
    };

    // Open picture and video on "This computer" (studio -> local pipe) and on remote machine (tower).
    await openAndClose('studio', 'photo.png', 'img.viewer-img');
    await openAndClose('studio', 'clip.webm', 'video');
    await openAndClose('tower', 'photo.png', 'img.viewer-img');
    await openAndClose('tower', 'clip.webm', 'video');

    // Open a non-inline file on "This computer" in another app and verify it routes through local pipe.
    await page.locator('.split-left a.row', { hasText: 'studio' }).click();
    await page
      .locator('.split-right a.cell[aria-label="notes.pdf"], .split-right a.row:has-text("notes.pdf")')
      .first()
      .click();
    await page.locator('.viewer').getByRole('button', { name: 'Open in another app' }).click();
    await page.locator('.viewer-top button[aria-label="Close"]').click();
    await page.locator('.viewer').waitFor({ state: 'hidden', timeout: 5_000 });

    // On tower, the open meets a seal refusal. The viewer shows this device's own refusal as one,
    // and the same words without the app's flag as a plain failure, never as a missing app. A
    // picture shows it in the banner under the preview, a file without a preview in its card.
    await page.locator('.split-left a.row', { hasText: 'tower' }).click();
    await page
      .locator('.split-right a.cell[aria-label="photo.png"], .split-right a.row:has-text("photo.png")')
      .first()
      .click();
    await page.locator('.viewer img.viewer-img').waitFor({ timeout: 10_000 });
    await page.locator('.viewer-bar .bar4').getByRole('button', { name: 'Open in…' }).click();
    const sealBanner = page.locator('.viewer-open-banner.error');
    await sealBanner.getByText('studio needs a newer Legion to reach tower for you.').waitFor({ timeout: 5_000 });
    assert.doesNotMatch(await sealBanner.innerText(), /No app/);
    assert.equal(await sealBanner.locator('.btn.primary').count(), 0, 'a seal refusal never leads with a button');
    await sealBanner.getByRole('button', { name: 'Dismiss' }).click();
    await sealBanner.waitFor({ state: 'hidden', timeout: 5_000 });
    await page.locator('.viewer-top button[aria-label="Close"]').click();
    await page.locator('.viewer').waitFor({ state: 'hidden', timeout: 5_000 });

    await page
      .locator('.split-right a.cell[aria-label="notes.pdf"], .split-right a.row:has-text("notes.pdf")')
      .first()
      .click();
    await page.locator('.viewer').getByRole('button', { name: 'Open in another app' }).click();
    const sealCard = page.locator('.viewer .said');
    await sealCard.locator('strong', { hasText: 'notes.pdf' }).waitFor({ timeout: 5_000 });
    await sealCard.getByText('studio needs a newer Legion to reach tower for you.').waitFor();
    assert.doesNotMatch(await sealCard.innerText(), /No app/);
    await page.locator('.viewer').getByRole('button', { name: 'Try again' }).click();
    await sealCard.getByText('Refused to reach tower through an unsealed relay.').waitFor({ timeout: 5_000 });
    assert.doesNotMatch(await sealCard.innerText(), /No app/);
    await page.locator('.viewer-top button[aria-label="Close"]').click();
    await page.locator('.viewer').waitFor({ state: 'hidden', timeout: 5_000 });

    const trace = await page.evaluate(() => window.__DESKTOP_TRACE__);
    assert.deepEqual(
      trace.minted.map((m) => [m.machine, m.path]),
      [
        ['local', '/home/me/studio/photo.png'],
        ['local', '/home/me/studio/clip.webm'],
        ['tower', '/home/me/tower/photo.png'],
        ['tower', '/home/me/tower/clip.webm'],
        ['tower', '/home/me/tower/photo.png'],
      ],
    );
    assert.deepEqual(
      trace.revoked,
      trace.minted.map((m) => m.url),
      'closing the viewer must revoke every minted URL for both This computer and remote machines',
    );
    assert.deepEqual(trace.externalOpens, [{ machine: 'local', path: '/home/me/studio/notes.pdf' }]);

    await ctx.close();
    assert.deepEqual(pageErrors, [], `Uncaught page errors (desktop split): ${pageErrors.join('\n')}`);
    assert.deepEqual(consoleErrors, [], `Console/CSP errors (desktop split): ${consoleErrors.join('\n')}`);
  } finally {
    await browser.close();
    await mediaServer.stop();
  }
});

const findCalls = (page) =>
  page.evaluate(() => (window.__LEGION_MOCK_CALLS__ || []).filter((c) => c.tool === 'fs.find' && c.on === 'tower').map((c) => c.args));

/** Draws the list down as a finger does, until it loads again. */
async function pullDown(page) {
  const finger = await page.context().newCDPSession(page);
  const touch = (type, y) => finger.send('Input.dispatchTouchEvent', { type, touchPoints: y ? [{ x: 195, y }] : [] });
  await touch('touchStart', 240);
  for (let y = 252; y <= 396; y += 12) {
    await touch('touchMove', y);
    await page.waitForTimeout(16);
  }
  await touch('touchEnd');
  await page.locator('main[data-pull-state="refreshing"]').waitFor();
}

filesTabTest('a search finds folders beside pictures, and hidden files when they are shown', PHONE, async ({ server, page }) => {
  await page.goto(`${server.url}/?mock#/files/@search?q=holiday&kinds=folder,image`, { waitUntil: 'domcontentloaded' });
  await page.locator('a.row', { hasText: 'Holiday' }).first().waitFor();

  await page.goto(`${server.url}/?mock#/files/tower/~`, { waitUntil: 'domcontentloaded' });
  await page.locator('.dock button[aria-label="More"]').click();
  await page.locator('.sheet label', { hasText: 'hidden' }).click();
  await page.keyboard.press('Escape');
  await page.locator('a.row', { hasText: '.profile' }).waitFor();
  await page.locator('.dock input').fill('profile');
  await page.locator('a.row', { hasText: '.profile' }).waitFor();
  await page.getByText('Searching…').waitFor({ state: 'detached' });
  // What Git ignores and other drives come last, so that they do not crowd out the rest.
  const calls = (await findCalls(page)).slice(-2);
  assert.deepEqual(calls.map((c) => [c.hidden, c.ignore, c.cross_filesystems]), [[true, undefined, undefined], [true, false, true]]);
});

filesTabTest('a transfer that may have begun is not started a second time', { width: 1180, height: 760 }, async ({ server, page }) => {
  await page.addInitScript(() => {
    window.__LEGION_MOCK_CALL_GATE__ = ({ tool }) => {
      if (tool === 'fs.transfer') throw window.refusal;
    };
  });
  // The second is what a machine says that does not know `started` yet.
  for (const refusal of [
    { code: 'failed', details: { id: 'j-1', started: null } },
    { code: 'timeout', details: { id: 'j-1', state: 'running', survivors: [] } },
  ]) {
    await page.goto('about:blank');
    await page.goto(`${server.url}/?mock#/files/tower//home/me/Videos/Holiday`, { waitUntil: 'domcontentloaded' });
    await page.evaluate((error) => { window.refusal = { message: 'No answer.', machine: 'tower', ...error }; }, refusal);
    await page.locator('.list a.row', { hasText: 'notes.txt' }).click({ button: 'right' });
    await page.locator('button', { hasText: /^Send to/ }).click();
    await page.locator('.sheet button[role="radio"]', { hasText: 'pi' }).click();
    await page.locator('.sheet').getByRole('button', { name: 'Copy to pi' }).click();
    // The job is followed on the machine that may have begun it.
    await page.waitForFunction(() => window.__LEGION_MOCK_CALLS__.some((call) => call.tool === 'job.status' && call.args.id === 'j-1' && call.on === 'tower'));
    assert.equal(await page.evaluate(() => window.__LEGION_MOCK_CALLS__.filter((call) => call.tool === 'fs.transfer').length), 1);
    // It does not know that job, and is not asked for ever.
    await page.getByText('notes.txt may not have been copied to pi.').waitFor();
    const asked = () => page.evaluate(() => window.__LEGION_MOCK_CALLS__.filter((call) => call.tool === 'job.status').length);
    const before = await asked();
    await page.waitForTimeout(1800);
    assert.equal(await asked(), before);
  }
});

filesTabTest('a star for a folder on another machine says that it is a folder', PHONE, async ({ server, page }) => {
  await page.goto(`${server.url}/?mock#/files/pi/~`, { waitUntil: 'domcontentloaded' });
  await page.locator('.dock button[aria-label="More"]').click();
  await page.locator('.sheet button', { hasText: 'Star this folder' }).click();
  await page.getByText(/^Starred/).waitFor();
  const sent = await page.evaluate(() => window.__LEGION_MOCK_CALLS__.find((c) => c.tool === 'fav.add').args.kind);
  assert.equal(sent, 'dir');
});

filesTabTest('a machine that never answers holds up no sheet, no list and no later refresh', PHONE, async ({ server, page }) => {
  await page.clock.install();
  await page.goto(`${server.url}/?mock#/files/tower//home/me/Videos/Holiday`, { waitUntil: 'domcontentloaded' });
  const row = page.locator('.list a.row', { hasText: 'notes.txt' });
  const sheetButton = (name) => page.locator('.sheet').last().getByRole('button', { name, exact: true });

  // A deletion can be left after a moment. What came of it is said later, also that nobody knows.
  for (const [end, said] of [
    [() => page.evaluate(() => window.refuse()), 'Deleting notes.txt from tower did not work. The disk is full.'],
    [() => page.clock.fastForward(15 * 60_000), 'It is not known whether notes.txt was deleted from tower.'],
  ]) {
    await row.click({ button: 'right' });
    await sheetButton('Delete').click();
    await page.evaluate(() => {
      window.__LEGION_MOCK_CALL_GATE__ = ({ tool }) =>
        tool === 'fs.remove'
          ? new Promise((_, no) => {
              window.refuse = () => no({ code: 'failed', message: 'The disk is full.' });
            })
          : null;
    });
    await sheetButton('Delete').click();
    assert.ok(await sheetButton('Cancel').isDisabled());
    await page.clock.runFor(3100);
    await sheetButton('Close').click();
    await page.locator('.sheet').waitFor({ state: 'detached' });
    await end();
    await page.getByText(said).waitFor();
  }

  // What is being copied is said for as long as it takes.
  await holdAnswer(page, 'fs.copy');
  await row.click({ button: 'right' });
  await sheetButton('Send to').click();
  await page.locator('.sheet button[role="radio"]', { hasText: 'tower' }).click();
  await sheetButton('Copy here').click();
  await page.clock.runFor(5 * 60_000);
  await page.getByText('Copying notes.txt…').waitFor();
  // Another message in between does not end it.
  await row.click({ button: 'right' });
  await page.locator('.sheet').getByText('Star', { exact: true }).click();
  await page.getByText('Starred notes.txt.').waitFor();
  await page.clock.runFor(5000);
  await page.getByText('Copying notes.txt…').waitFor();
  await letAnswer(page);
  await page.getByText('Copying notes.txt…').waitFor({ state: 'detached' });

  // One lost refresh is said, and the next one brings what changed since.
  await holdAnswer(page, 'fs.list');
  await page.getByRole('button', { name: 'More' }).last().click();
  await sheetButton('New folder').click();
  await page.locator('.sheet input').fill('New ones');
  await sheetButton('Create').click();
  await page.waitForFunction(() => window.letAnswer);
  await page.evaluate(() => { window.__LEGION_MOCK_CALL_GATE__ = null; });
  await page.clock.runFor(31_000);
  await page.getByText('Not refreshed. This list may be old.').waitFor();
  await page.locator('.folder-retry button').click();
  await page.locator('[aria-label="New ones"]').first().waitFor();
});

filesTabTest('a name whose change got no answer is read again', PHONE, async ({ server, page }) => {
  await page.goto(`${server.url}/?mock#/files/tower//home/me/Videos/Holiday`, { waitUntil: 'domcontentloaded' });
  await page.locator('.list a.row', { hasText: 'notes.txt' }).click({ button: 'right' });
  await page.locator('.sheet button', { hasText: 'Rename' }).click();
  await page.locator('.sheet input').fill('other.txt');
  await page.evaluate(() => {
    window.__LEGION_MOCK_CALLS__.length = 0;
    window.__LEGION_MOCK_CALL_GATE__ = ({ tool }) => {
      if (tool === 'fs.move') throw { code: 'timeout', message: 'No answer.', machine: 'tower' };
    };
  });
  await page.locator('.sheet button[type="submit"]').click();
  await page.waitForFunction(() => window.__LEGION_MOCK_CALLS__.some((call) => call.tool === 'fs.list'));
});

browserTest('Files tab: a refresh waits for the new answers, and what failed is not "nothing found"', async (_t, tracker) => {
  const server = await startStaticUiServer();
  const browser = await launchBrowser();
  try {
    const ctx = await browser.newContext({ viewport: PHONE, hasTouch: true, isMobile: true });
    const page = tracker.attach(await ctx.newPage());
    await page.goto(`${server.url}/?mock#/files/@search?q=zzznothing`, { waitUntil: 'domcontentloaded' });
    await page.getByText('Nothing found.').waitFor();

    await page.evaluate(() => {
      const held = new Promise((done) => {
        window.letAnswer = done;
      });
      window.__LEGION_MOCK_CALL_GATE__ = ({ tool }) => (tool === 'fs.find' ? held : null);
    });
    await pullDown(page);
    await page.waitForTimeout(600);
    assert.equal(await page.locator('main[data-pull-state="refreshing"]').count(), 1, 'the refresh ended before the answers');
    await letAnswer(page);
    await page.locator('main[data-pull-state="idle"]').waitFor();
    await page.evaluate(() => {
      window.__LEGION_MOCK_FAIL_TOOLS__ = ['fs.find'];
    });
    await pullDown(page);
    await page.getByText(/^Could not search/).waitFor();
    assert.equal(await page.getByText('Nothing found').count(), 0);

    // An answer from before the switch does not set it back.
    await page.goto(`${server.url}/?mock#/files/@sync/sync-documents`, { waitUntil: 'domcontentloaded' });
    await page.reload();
    const pause = page.locator('.sync-folder input[type="checkbox"]');
    await pause.waitFor();
    await page.evaluate(() => {
      window.__LEGION_MOCK_CALL_GATE__ = ({ tool, args }) =>
        tool === 'sync.status' && !window.heldStatus
          ? new Promise((done) => {
              window.heldStatus = { args, done };
            })
          : null;
    });
    await pullDown(page);
    await page.locator('.sync-folder .switch').click();
    await page.getByText('Paused').first().waitFor();
    await page.evaluate(() => {
      // Another folder that is not paused stands for what was true before.
      window.heldStatus.args.id = 'sync-camera';
      window.heldStatus.done();
    });
    await page.locator('main[data-pull-state="idle"]').waitFor();
    assert.ok(await pause.isChecked());

    // Nobody sees the switch any more when its machine refuses.
    await page.evaluate(() => {
      window.__LEGION_MOCK_CALL_GATE__ = ({ tool }) =>
        tool === 'sync.resume'
          ? new Promise((_, refuse) => {
              window.refuse = () => refuse({ code: 'failed', message: 'The disk is full.' });
            })
          : null;
    });
    await page.locator('.sync-folder .switch').click();
    await page.evaluate(() => {
      window.location.hash = '#/files';
    });
    await pause.waitFor({ state: 'detached' });
    await page.evaluate(() => window.refuse());
    await page.getByText('Resuming Documents did not work. The disk is full.').waitFor();
  } finally {
    await browser.close();
    await server.stop();
  }
});

filesTabTest('a file deleted or renamed in a search is not listed there any more', PHONE, async ({ server, page }) => {
  await page.goto(`${server.url}/?mock#/files/@search?q=tickets`, { waitUntil: 'domcontentloaded' });
  const rows = page.locator('main a.file-row', { hasText: 'Tickets.pdf' });
  const count = async (n) => page.waitForFunction((want) => document.querySelectorAll('main a.file-row').length === want, n);
  const choose = async (action) => {
    await page.locator('main button[aria-label*="Tickets.pdf"]').first().click();
    await page.locator('.sheet button', { hasText: action }).click();
  };
  await rows.nth(2).waitFor();
  // No new answer comes, so what is on the screen is known here.
  await page.evaluate(() => {
    window.__LEGION_MOCK_CALL_GATE__ = ({ tool }) => (tool === 'fs.find' ? new Promise(() => {}) : null);
  });
  await choose('Delete');
  await page.locator('[role="dialog"] button, [role="alertdialog"] button').filter({ hasText: /^Delete$/ }).last().click();
  await count(2);
  await choose('Rename');
  await page.locator('.sheet input').first().fill('Journey.pdf');
  await page.locator('.sheet button').filter({ hasText: /^Rename$/ }).last().click();
  await page.locator('main a.file-row', { hasText: 'Journey.pdf' }).waitFor();
  assert.equal(await rows.count(), 1);
});

filesTabTest('one path on two machines is two files, a picture and a song', PHONE, async ({ server, page }) => {
  await page.goto(`${server.url}/?mock=multi#/files`, { waitUntil: 'domcontentloaded' });
  await page.waitForFunction(() => window.__LEGION_MOCK__);
  const go = async (to) => {
    await page.evaluate((hash) => (window.location.hash = hash), to);
    await page.waitForTimeout(700);
  };
  await page.evaluate(() => {
    const { addExternalFile } = window.__LEGION_MOCK__;
    addExternalFile('studio', '/home/me/Pictures', 'IMG_2042.jpg', { size: 900000, sampleMedia: 'image' });
    addExternalFile('studio', '/home/me', 'Music', { kind: 'dir' });
    addExternalFile('studio', '/home/me/Music', 'Album', { kind: 'dir' });
    addExternalFile('studio', '/home/me/Music/Album', '02 - Rain on Glass.mp3', { sampleMedia: 'audio' });
  });
  // Opened on studio, and again from Recent after the folder of tower with that path was seen.
  for (const [folder, name] of [['Pictures', 'IMG_2042.jpg'], ['Music/Album', '02 - Rain on Glass.mp3']]) {
    await go(`#/files/studio//home/me/${folder}`);
    await page.getByText(name).first().click();
    await page.waitForTimeout(700);
    await go(`#/files/tower//home/me/${folder}`);
    await go('#/files/@recent');
    await page.getByText(name).first().click();
    await page.getByRole('button', { name: 'More options' }).waitFor();
    // What stands beside it on tower is not what follows it here.
    assert.equal(await page.getByText(/^\d+ of \d+$/).count(), 0, name);
  }
});

filesTabTest('a file that is gone already does not keep the others from being deleted', { width: 1180, height: 760 }, async ({ server, page }) => {
  await page.goto(`${server.url}/?mock=multi#/files/tower//home/me/Documents`, { waitUntil: 'domcontentloaded' });
  const names = ['broken-preview.jpg', 'long-log.txt', 'README.md'];
  await page.getByRole('button', { name: 'Select', exact: true }).first().click();
  for (const name of names) await page.locator('main .file-row', { hasText: name }).click();
  await page.evaluate(() => {
    window.__LEGION_MOCK_CALL_GATE__ = ({ tool, args }) => {
      if (tool !== 'fs.remove' || !args.path.endsWith('broken-preview.jpg')) return null;
      window.__LEGION_MOCK__.vanishPath('tower', args.path);
      throw { code: 'not_found', message: 'No such file.', hint: null, machine: 'tower' };
    };
  });
  await page.getByRole('button', { name: /^Delete/ }).first().click();
  await page.locator('.sheet').getByRole('button', { name: /^Delete/ }).click();
  await page.locator('.sheet').waitFor({ state: 'detached' });
  for (const name of names) await page.locator('main .file-row', { hasText: name }).waitFor({ state: 'detached' });
});

filesTabTest('a favourite is called gone once its machine is on again', PHONE, async ({ server, page }) => {
  const setOn = (on) => page.evaluate((to) => window.__LEGION_MOCK__.setMachineReachable('pi', to), on);
  await page.goto(`${server.url}/?mock#/files/@favourites`, { waitUntil: 'domcontentloaded' });
  await page.locator('main .row', { hasText: 'Passport.pdf' }).waitFor();
  await setOn(false);
  await pullDown(page);
  await page.locator('main[data-pull-state="idle"]').waitFor();
  await page.evaluate(() => window.__LEGION_MOCK__.vanishPath('pi', '/home/me/Documents/Passport.pdf'));
  await setOn(true);
  await pullDown(page);
  await page.locator('main .row', { hasText: 'Passport.pdf' }).filter({ hasText: 'Moved or deleted' }).waitFor();
});

filesTabTest('a recent file tells its size and date as they are, not as they were', PHONE, async ({ server, page }) => {
  await page.goto(`${server.url}/?mock=multi#/files`, { waitUntil: 'domcontentloaded' });
  await page.evaluate(() => {
    const seen = { machine: 'tower', path: '/home/me/notes.txt', name: 'notes.txt', kind: 'file', category: 'text', size: 7, mtime: '2024-01-02T03:04:05Z' };
    localStorage.setItem('legion.files.recent.v1', JSON.stringify([{ ...seen, openedAt: Date.now() - 86_400_000 }]));
  });
  await page.goto(`${server.url}/?mock=multi&again#/files/@recent`, { waitUntil: 'domcontentloaded' });
  const asked = (times) => page.waitForFunction((n) => window.__LEGION_MOCK_CALLS__?.filter((call) => call.tool === 'fs.stat').length >= n, times);
  await asked(1);
  await page.waitForTimeout(300);
  await page.locator('.file-row', { hasText: 'notes.txt' }).click();
  // Once opened it is asked again, as it may have changed since.
  await asked(2);
  await page.locator('.viewer').getByRole('button', { name: 'More' }).click();
  const facts = await page.locator('.viewer-menu .sheet-sub').innerText();
  assert.match(facts, /^Text, 124 B, changed 1 h ago, on tower$/);
});
