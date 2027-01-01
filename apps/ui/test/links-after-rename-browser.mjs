// Headless Chromium tests for Files polish 2: links that survive renames/moves and honest missing states.

import assert from 'node:assert/strict';
import {
  browserTest,
  launchBrowser,
  startStaticUiServer,
  waitForLayoutSettled,
} from './browser-helpers.mjs';

async function pullToRefresh(page, cdp) {
  const startX = 195;
  const startY = 220;
  const endY = 460;
  const steps = 12;
  await cdp.send('Input.dispatchTouchEvent', {
    type: 'touchStart',
    touchPoints: [{ x: startX, y: startY, id: 1 }],
  });
  await page.waitForTimeout(16);
  for (let i = 1; i <= steps; i += 1) {
    const y = Math.round(startY + ((endY - startY) * i) / steps);
    await cdp.send('Input.dispatchTouchEvent', {
      type: 'touchMove',
      touchPoints: [{ x: startX, y, id: 1 }],
    });
    await page.waitForTimeout(16);
  }
  await cdp.send('Input.dispatchTouchEvent', {
    type: 'touchEnd',
    touchPoints: [],
  });
  await page.waitForTimeout(250);
}

browserTest(
  'Links after rename: UI rename updates Favourites, Recent, resume position, and playing track; deletes drop stars; missing states and cards',
  { timeout: 120_000 },
  async (_t, tracker) => {
    const server = await startStaticUiServer();
    const browser = await launchBrowser({ autoplay: true });
    const consoleErrors = [];
    const pageErrors = [];

    try {
      const ctx = await browser.newContext({
        viewport: { width: 390, height: 844 },
        colorScheme: 'dark',
        hasTouch: true,
        isMobile: true,
      });
      const page = tracker.attach(await ctx.newPage(), {
        label: 'phone',
        collectConsole: consoleErrors,
        collectPage: pageErrors,
      });
      const cdp = await ctx.newCDPSession(page);

      // 1. Open Files on tower -> Documents, open & star & pin a text file, seed a resume entry for a video, then rename.
      await page.goto(`${server.url}/?mock#/files/tower/%2Fhome%2Fme%2FDocuments`, {
        waitUntil: 'domcontentloaded',
      });
      await page.locator('.list a.row', { hasText: 'README.md' }).waitFor();

      // Open README.md so it enters Recent, then close viewer.
      await page.locator('.list a.row', { hasText: 'README.md' }).click();
      await page.locator('pre.viewer-text').waitFor();
      await page.locator('.viewer-top button[aria-label="Close"]').click();
      await page.locator('.list a.row', { hasText: 'README.md' }).waitFor();

      // Star and pin README.md via the item sheet.
      await page.locator('.list a.row', { hasText: 'README.md' }).dispatchEvent('contextmenu');
      await page.locator('.sheet .row', { hasText: 'Star' }).click();
      await page.locator('.list a.row', { hasText: 'README.md' }).dispatchEvent('contextmenu');
      await page.locator('.sheet .row', { hasText: 'Pin to Files' }).click();

      // Seed a video resume position for Arrival.mp4 and verify renaming Arrival.mp4 preserves it.
      await page.evaluate(() => {
        const key = ['tower', '/home/me/Videos/Holiday/Arrival.mp4', '14281932', '2026-01-01T00:00:00Z'].join('\0');
        localStorage.setItem(
          'legion.player.resume.v1',
          JSON.stringify({ [key]: { position: 245.5, updatedAt: Date.now() } }),
        );
      });

      // Rename README.md -> Guide.md in the UI.
      await page.locator('.list a.row', { hasText: 'README.md' }).dispatchEvent('contextmenu');
      await page.locator('.sheet .row', { hasText: 'Rename' }).click();
      const renameInput = page.locator('.sheet input[type="text"]');
      await renameInput.waitFor();
      await renameInput.fill('Guide.md');
      await page.locator('.sheet button[type="submit"]').click();
      await page.locator('.list a.row', { hasText: 'Guide.md' }).waitFor();

      // Navigate to Favourites without reload: Guide.md appears, still pinned; README.md is gone.
      await page.goto(`${server.url}/?mock#/files/@favourites`, { waitUntil: 'domcontentloaded' });
      const guideFavRow = page.locator('.list a.row', { hasText: 'Guide.md' });
      await guideFavRow.waitFor();
      assert.match(await guideFavRow.innerText(), /Pinned/);
      assert.equal(await page.locator('.list a.row', { hasText: 'README.md' }).count(), 0);

      // Navigate to Recent without reload: Guide.md appears; README.md is gone.
      await page.goto(`${server.url}/?mock#/files/@recent`, { waitUntil: 'domcontentloaded' });
      await page.locator('.list a.row', { hasText: 'Guide.md' }).waitFor();
      assert.equal(await page.locator('.list a.row', { hasText: 'README.md' }).count(), 0);

      // Rename Arrival.mp4 -> Arrival-cut.mp4 in the UI and confirm resume store re-keyed it.
      await page.goto(`${server.url}/?mock#/files/tower/%2Fhome%2Fme%2FVideos%2FHoliday`, {
        waitUntil: 'domcontentloaded',
      });
      await page.locator('.grid a.cell[aria-label="Arrival.mp4"]').waitFor();
      await page.locator('.grid a.cell[aria-label="Arrival.mp4"]').dispatchEvent('contextmenu');
      await page.locator('.sheet .row', { hasText: 'Rename' }).click();
      await page.locator('.sheet input[type="text"]').fill('Arrival-cut.mp4');
      await page.locator('.sheet button[type="submit"]').click();
      await page.locator('.grid a.cell[aria-label="Arrival-cut.mp4"]').waitFor();

      const resumeMap = await page.evaluate(() =>
        JSON.parse(localStorage.getItem('legion.player.resume.v1') || '{}'),
      );
      const movedResumeKey = ['tower', '/home/me/Videos/Holiday/Arrival-cut.mp4', '14281932', '2026-01-01T00:00:00Z'].join('\0');
      assert.equal(resumeMap[movedResumeKey]?.position, 245.5);

      // 2. Rename the currently playing audio track -> stays playing under its new name.
      await page.goto(`${server.url}/?mock#/files/tower/%2Fhome%2Fme%2FMusic%2FAlbum`, {
        waitUntil: 'domcontentloaded',
      });
      const origTrackName = 'field_recording_untagged.wav';
      const firstTrackRow = page.locator(`.list a.row[aria-label="${origTrackName}"]`);
      await firstTrackRow.waitFor();
      await firstTrackRow.click();
      await page.locator('.viewer-top button[aria-label="Close"]').waitFor();
      // Back to folder so mini-player stays active while we rename the playing track.
      await page.locator('.viewer-top button[aria-label="Close"]').click();
      await page.locator('.mini-player').waitFor();

      const renamedTrackName = 'RenamedTrack.wav';
      await page.locator(`.list a.row[aria-label="${origTrackName}"]`).dispatchEvent('contextmenu');
      await page.locator('.sheet .row', { hasText: 'Rename' }).click();
      await page.locator('.sheet input[type="text"]').fill(renamedTrackName);
      await page.locator('.sheet button[type="submit"]').click();
      await page.locator(`.list a.row[aria-label="${renamedTrackName}"]`).waitFor();
      await waitForLayoutSettled(page, 2);
      // Mini player stayed open and shows the renamed track!
      await page.locator('.mini-player').waitFor();
      assert.match(await page.locator('.mini-player').innerText(), /RenamedTrack/);

      // 3. Delete a starred file (Guide.md) -> star disappears from Favourites.
      await page.goto(`${server.url}/?mock#/files/tower/%2Fhome%2Fme%2FDocuments`, {
        waitUntil: 'domcontentloaded',
      });
      await page.locator('.list a.row', { hasText: 'Guide.md' }).dispatchEvent('contextmenu');
      await page.locator('.sheet').getByRole('button', { name: 'Delete', exact: true }).click();
      await page.locator('.sheet button.danger, .sheet button:has-text("Delete")').last().click();
      await page.waitForFunction(
        () => ![...document.querySelectorAll('.list a.row')].some((el) => el.textContent.includes('Guide.md')),
      );
      await page.goto(`${server.url}/?mock#/files/@favourites`, { waitUntil: 'domcontentloaded' });
      assert.equal(await page.locator('.list a.row', { hasText: 'Guide.md' }).count(), 0);

      // 4. Vanish a starred/pinned file AND its parent folder on pi outside Legion -> dimmed tile &
      //    row ("Moved or deleted"), "Find it" walks up to the nearest existing parent (/home/me,
      //    killing UN3), and "Remove" removes.
      // Passport.pdf is pinned at /home/me/Documents/Passport.pdf on pi in the mock fixture.
      const vanished = await page.evaluate(() =>
        window.__LEGION_MOCK__.vanishPath('pi', '/home/me/Documents', { gone: 'missing' }),
      );
      assert.equal(vanished, true);

      // Remount FilesTab by switching away and back so fav.list re-runs fresh for local + peers.
      await page.goto(`${server.url}/?mock#/home`, { waitUntil: 'domcontentloaded' });
      await page.goto(`${server.url}/?mock#/files`, { waitUntil: 'domcontentloaded' });
      await page.locator('.tile.missing', { hasText: 'Passport.pdf' }).waitFor();
      assert.match(await page.locator('.tile.missing', { hasText: 'Passport.pdf' }).innerText(), /Moved or deleted/);

      await page.goto(`${server.url}/?mock#/files/@favourites`, { waitUntil: 'domcontentloaded' });
      const missingRow = page.locator('.list a.row.missing', { hasText: 'Passport.pdf' });
      await missingRow.waitFor();
      assert.match(await missingRow.innerText(), /Moved or deleted/);

      // Tap missing row -> sheet offers Find it and Remove from favourites with matching row heights
      // and no inline styles; Find it opens search with nearest existing parent and name filled in.
      await missingRow.click();
      await page.locator('.sheet .row', { hasText: 'Find it' }).waitFor();
      await page.locator('.sheet .row', { hasText: 'Remove from favourites' }).waitFor();
      const sheetAudit = await page.evaluate(() => {
        const sub = document.querySelector('.sheet .sheet-sub');
        const rows = [...document.querySelectorAll('.sheet .list .row')];
        return {
          hasInlineStyle: Boolean(sub && sub.hasAttribute('style')),
          heights: rows.map((r) => Math.round(r.getBoundingClientRect().height)),
        };
      });
      assert.equal(sheetAudit.hasInlineStyle, false, 'MissingItemSheet subtitle must not use inline styles');
      assert.equal(sheetAudit.heights.length, 2);
      assert.ok(
        Math.abs(sheetAudit.heights[0] - sheetAudit.heights[1]) <= 1,
        `MissingItemSheet rows must have matching heights, got ${JSON.stringify(sheetAudit.heights)}`,
      );
      await page.locator('.sheet .row', { hasText: 'Find it' }).click();
      await page.waitForFunction(() => window.location.hash.includes('/@search'));
      const searchHash = await page.evaluate(() => window.location.hash);
      assert.match(searchHash, /q=Passport\.pdf/);
      assert.match(
        searchHash,
        /[?&]p=%2Fhome%2Fme(?:&|$)/,
        `Find it must walk up past deleted /home/me/Documents to nearest existing parent /home/me, got ${searchHash}`,
      );

      // Go back to Favourites and remove it via the missing sheet.
      await page.goto(`${server.url}/?mock#/files/@favourites`, { waitUntil: 'domcontentloaded' });
      await page.locator('.list a.row.missing', { hasText: 'Passport.pdf' }).click();
      await page.locator('.sheet .row', { hasText: 'Remove from favourites' }).click();
      await page.waitForFunction(
        () => ![...document.querySelectorAll('.list a.row')].some((el) => el.textContent.includes('Passport.pdf')),
      );

      // 5. Bin state -> "In the bin on tower", sheet offers ONLY Remove (no Find it).
      // Photos (label for /home/me/Pictures) is pinned on tower in the mock fixture.
      const vanishedBin = await page.evaluate(() =>
        window.__LEGION_MOCK__.vanishPath('tower', '/home/me/Pictures', { gone: 'bin' }),
      );
      assert.equal(vanishedBin, true);
      await page.goto(`${server.url}/?mock#/home`, { waitUntil: 'domcontentloaded' });
      await page.goto(`${server.url}/?mock#/files/@favourites`, { waitUntil: 'domcontentloaded' });
      const binRow = page.locator('.list a.row.missing', { hasText: 'Photos' });
      await binRow.waitFor();
      assert.match(await binRow.innerText(), /In the bin on tower/);
      await binRow.click();
      await page.locator('.sheet .row', { hasText: 'Remove from favourites' }).waitFor();
      assert.equal(await page.locator('.sheet .row', { hasText: 'Find it' }).count(), 0);
      await page.waitForFunction(() => document.activeElement?.classList.contains('sheet'));
      await page.keyboard.press('Escape');
      await page.locator('.sheet').waitFor({ state: 'detached' });

      // 5b. RecentView missing state: open long-log.txt so it enters Recent, vanish it, then visit Recent.
      await page.goto(`${server.url}/?mock#/files/tower/%2Fhome%2Fme%2FDocuments`, {
        waitUntil: 'domcontentloaded',
      });
      await page.locator('.list a.row', { hasText: 'long-log.txt' }).click();
      await page.locator('pre.viewer-text').waitFor();
      await page.locator('.viewer-top button[aria-label="Close"]').click();
      const vanishedRecent = await page.evaluate(() =>
        window.__LEGION_MOCK__.vanishPath('tower', '/home/me/Documents/long-log.txt', { gone: 'missing' }),
      );
      assert.equal(vanishedRecent, true);
      await page.goto(`${server.url}/?mock#/files/@recent`, { waitUntil: 'domcontentloaded' });
      const missingRecentRow = page.locator('.list a.row.missing', { hasText: 'long-log.txt' });
      await missingRecentRow.waitFor();
      assert.match(await missingRecentRow.innerText(), /Moved or deleted/);
      await missingRecentRow.click();
      await page.locator('.sheet .row', { hasText: 'Find it' }).waitFor();
      await page.locator('.sheet .row', { hasText: 'Remove from Recent' }).click();
      await page.waitForFunction(
        () => ![...document.querySelectorAll('.list a.row')].some((el) => el.textContent.includes('long-log.txt')),
      );

      // 5c. SendToSheet automatically drops missing recent destinations on a reachable machine
      //     AND hides missing pinned folders (killing UN6).
      await page.evaluate(() => {
        const key = 'legion.files.recentDirs.v1';
        window.localStorage.setItem(
          key,
          JSON.stringify({ pi: ['/home/me/VanishedDest', '/home/me/Films'] }),
        );
      });
      await page.goto(`${server.url}/?mock#/files/tower/%2Fhome%2Fme%2FDocuments`, {
        waitUntil: 'domcontentloaded',
      });
      await page.locator('.list a.row', { hasText: 'Empty' }).dispatchEvent('contextmenu');
      await page.locator('.sheet .row', { hasText: 'Send to' }).click();
      await page.waitForFunction(() => {
        const raw = window.localStorage.getItem('legion.files.recentDirs.v1');
        if (!raw) return false;
        const parsed = JSON.parse(raw);
        return Array.isArray(parsed.pi) && !parsed.pi.includes('/home/me/VanishedDest');
      });
      // Switch Send-to destination to tower and open its folder picker: Photos (/home/me/Pictures,
      // vanished in step 5) is a pinned folder on tower and must NOT be offered (kills UN6).
      await page.locator('.sheet [role="radio"]', { hasText: 'tower' }).click();
      await page.locator('.sheet .label', { hasText: 'Folder on tower' }).waitFor();
      await page.locator('.sheet .label:has-text("Folder on tower") + .list button.row').click();
      await page.locator('.sheet .label', { hasText: 'Choose folder on tower' }).waitFor();
      assert.equal(
        await page.locator('.sheet button', { hasText: 'Photos' }).count(),
        0,
        'SendToSheet must hide missing pinned folder Photos',
      );
      await page.locator('.sheet button', { hasText: 'Back' }).click();
      await page.locator('.sheet .label', { hasText: 'Folder on tower' }).waitFor();
      await page.keyboard.press('Escape');
      await page.locator('.sheet').waitFor({ state: 'detached' });

      // 6. Viewer not_found card (the file's name, where it was, Find it and Open folder, and nothing
      //    that needs the file) vs unreachable card ("Can't reach pi right now.").
      await page.goto(
        `${server.url}/?mock#/files/tower/%2Fhome%2Fme%2FDocuments?view=%2Fhome%2Fme%2FDocuments%2Fmissing-doc.md`,
        { waitUntil: 'domcontentloaded' },
      );
      await page.locator('.said strong', { hasText: 'missing-doc.md' }).waitFor();
      await page.locator('.said', { hasText: /No longer in .*Documents on tower\./ }).waitFor();
      await page.locator('.said .btn.primary', { hasText: 'Find it' }).waitFor();
      await page.locator('.said .btn', { hasText: 'Open folder' }).waitFor();
      assert.equal(await page.locator('.said', { hasText: "Can't reach" }).count(), 0);
      assert.equal(await page.locator('.viewer-bar').count(), 0, 'a file that is gone has no action bar');
      await page.locator('.viewer-top button[aria-label="More options"]').click();
      await page.locator('.viewer-menu button', { hasText: 'Copy name' }).waitFor();
      assert.equal(
        await page
          .locator('.viewer-menu button', { hasText: /^(Open in|Download|Send to|Star|Pin to|Rename|Delete)/ })
          .count(),
        0,
        'the menu must not offer what needs the missing file',
      );
      await page.keyboard.press('Escape');
      await page.locator('.viewer-menu').waitFor({ state: 'detached' });

      // Missing folder route card after browsing another folder (/home/me/Documents -> /home/me/Music/GoneAlbum):
      // must name GoneAlbum (never stale Documents), offer Go to Music, and stack heading above body (kills M20).
      await page.goto(`${server.url}/?mock#/files/tower/%2Fhome%2Fme%2FDocuments`, {
        waitUntil: 'domcontentloaded',
      });
      await page.locator('.list a.row').first().waitFor();
      await page.goto(`${server.url}/?mock#/files/tower/%2Fhome%2Fme%2FMusic%2FGoneAlbum`, {
        waitUntil: 'domcontentloaded',
      });
      await page.locator('.folder-not-found strong', { hasText: 'GoneAlbum is not in Home › Music on tower any more' }).waitFor();
      const folderCardText = await page.locator('.folder-not-found').innerText();
      assert.match(folderCardText, /GoneAlbum is not in .*Music on tower/);
      assert.ok(!folderCardText.includes('Documents'), `Card must not leak stale previous folder: ${folderCardText}`);
      await page.locator('.folder-not-found .btn.primary', { hasText: /Go to .*Music/ }).waitFor();
      await page.locator('.folder-not-found .btn', { hasText: 'Find it' }).waitFor();
      const folderLayout = await page.evaluate(() => {
        const heading = document.querySelector('.folder-not-found strong').getBoundingClientRect();
        const body = document.querySelector('.folder-not-found .path-wrap').getBoundingClientRect();
        return { headingBottom: heading.bottom, bodyTop: body.top };
      });
      assert.ok(
        folderLayout.bodyTop >= folderLayout.headingBottom - 1,
        `Missing-folder heading and body must stack vertically, got ${JSON.stringify(folderLayout)}`,
      );

      // 7. Machine off -> no missing state on favourites for that machine even when cached favourites
      //    still carry `exists: false` (kills M16), and viewer shows "Can't reach pi right now.".
      const vanishedPi = await page.evaluate(() =>
        window.__LEGION_MOCK__.vanishPath('pi', '/home/me/Films', { gone: 'missing' }),
      );
      assert.equal(vanishedPi, true);
      await page.goto(`${server.url}/?mock#/home`, { waitUntil: 'domcontentloaded' });
      await page.goto(`${server.url}/?mock#/files/@favourites`, { waitUntil: 'domcontentloaded' });
      await page.locator('.list a.row.missing', { hasText: 'Films' }).waitFor();

      // Mark pi unreachable and trigger a background fleet refresh via visibility resume WITHOUT
      // clearing FilesTab's cached `exists: false` favourite state.
      await page.evaluate(() => {
        window.__LEGION_MOCK__.setMachineReachable('pi', false);
        let vis = 'hidden';
        Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => vis });
        document.dispatchEvent(new Event('visibilitychange'));
        vis = 'visible';
        document.dispatchEvent(new Event('visibilitychange'));
      });
      await page.locator('.list a.row.missing', { hasText: 'Films' }).waitFor({ state: 'detached' });
      await page.locator('.list a.row', { hasText: 'Films' }).waitFor();
      assert.equal(await page.locator('.list a.row.missing', { hasText: 'Films' }).count(), 0);

      // Opening a media file on an unreachable machine (`pi`, which we just took offline) shows "Can't reach pi right now.".
      await page.goto(
        `${server.url}/?mock#/files/pi/%2Fhome%2Fme%2FFilms?view=%2Fhome%2Fme%2FFilms%2Fpic.jpg`,
        { waitUntil: 'domcontentloaded' },
      );
      await page.locator('.said', { hasText: "Can't reach pi right now." }).waitFor();

      assert.deepEqual(pageErrors, [], `Unexpected page errors: ${pageErrors.join('\n')}`);
      assert.deepEqual(consoleErrors, [], `Unexpected console errors: ${consoleErrors.join('\n')}`);
    } finally {
      await browser.close();
      await server.stop();
    }
  },
);
