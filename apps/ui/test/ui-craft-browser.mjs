// Browser tests for Legion UI craft rules:
// 1. Every rendered icon across views resolves to an existing symbol in icons.js.
// 2. Every button kind responds to pointerdown within one animation frame with both scale(0.97)
//    and a visible surface/highlight step in dark and light themes; reduced motion keeps the colour
//    step and drops the scale; disabled controls share opacity 0.45 and ignore press.
// 3. Focus rings on .tabs and .filters fit completely inside their scroll containers without
//    clipping, and shape-matched focus rings hold on icon, dismiss, resume, and swipe controls.
// 4. A low window, such as a phone on its side with its keyboard up, still shows the output above the
//    command line, and each message with its button.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import {
  browserTest,
  launchBrowser,
  startStaticUiServer,
  UI_ROOT,
  waitForLayoutSettled,
} from './browser-helpers.mjs';

// The styles the app itself loads, in its order.
const STYLESHEETS = fs
  .readFileSync(path.join(UI_ROOT, 'index.html'), 'utf8')
  .match(/<link rel="stylesheet"[^>]*>/g)
  .join('\n  ');

function buildButtonFixtureHtml() {
  const icon = (name) => `<svg aria-hidden="true"><use href="#i-${name}"></use></svg>`;
  return `<!doctype html>
<html lang="en" data-theme="dark">
<head>
  <meta charset="utf-8" />
  <title>UI Craft Button Fixture</title>
  <link rel="icon" href="data:," />
  ${STYLESHEETS}
</head>
<body style="padding:24px;display:grid;gap:14px;align-content:start;">
  <svg class="sprite" aria-hidden="true">
    <symbol id="i-more" viewBox="0 0 24 24"><circle cx="5" cy="12" r="2" fill="currentColor" stroke="none"/><circle cx="12" cy="12" r="2" fill="currentColor" stroke="none"/><circle cx="19" cy="12" r="2" fill="currentColor" stroke="none"/></symbol>
    <symbol id="i-back" viewBox="0 0 24 24"><path d="M15.7 4 7.7 12l8 8"/></symbol>
    <symbol id="i-play" viewBox="0 0 24 24"><path d="M7.5 4.2 21 12 7.5 19.8z" fill="currentColor" stroke="none"/></symbol>
    <symbol id="i-next" viewBox="0 0 24 24"><path d="M5.2 5 16.5 12 5.2 19z" fill="currentColor" stroke="none"/><rect x="17.7" y="5" width="2.5" height="14" rx="1" fill="currentColor" stroke="none"/></symbol>
    <symbol id="i-skip-back-10" viewBox="0 0 24 24"><path d="M12 4.6a7.4 7.4 0 1 1-6.409 3.7"/></symbol>
    <symbol id="i-download" viewBox="0 0 24 24"><path d="M12 3.2v9.8M7.2 8.2 12 13l4.8-4.8M6.5 17.6h11"/></symbol>
  </svg>
  <div style="display:flex;flex-wrap:wrap;gap:12px;align-items:center;">
    <button type="button" class="btn" data-kind="btn">Continue</button>
    <button type="button" class="btn primary" data-kind="btn-primary">Save</button>
    <button type="button" class="btn danger" data-kind="btn-danger">Delete</button>
    <button type="button" class="btn quiet" data-kind="btn-quiet">Cancel</button>
    <button type="button" class="btn small" data-kind="btn-small">Retry</button>
    <button type="button" class="btn icon" data-kind="btn-icon" data-uses-before="1" aria-label="More">${icon('more')}</button>
    <header class="top" style="padding:0;"><button type="button" class="btn icon back" data-kind="btn-icon-back" data-uses-before="1" aria-label="Back">${icon('back')}</button></header>
    <button type="button" class="chip-btn" aria-pressed="false" data-kind="chip-btn">1×</button>
    <button type="button" class="chip-btn" aria-pressed="true" data-kind="chip-btn-pressed">1.5×</button>
    <button type="button" class="update-note-dismiss" data-kind="update-note-dismiss" data-uses-before="1" aria-label="Dismiss">×</button>
  </div>
  <div class="seg" style="width:180px;">
    <button type="button" role="radio" aria-checked="false" data-kind="seg-btn">List</button>
    <button type="button" role="radio" aria-checked="true" data-kind="seg-btn-pressed">Grid</button>
  </div>
  <div class="tabs" id="fixture-tabs" style="width:260px;">
    <button type="button" aria-selected="false" data-kind="tabs-btn">Overview</button>
    <button type="button" aria-selected="true" data-kind="tabs-btn-selected">Files</button>
  </div>
  <div class="filters" id="fixture-filters" style="width:260px;">
    <button type="button" aria-pressed="false" data-kind="filters-btn">Video</button>
    <button type="button" aria-pressed="true" data-kind="filters-btn-pressed">Audio</button>
  </div>
  <div class="bar4" style="width:180px;">
    <button type="button" data-kind="bar4-btn">${icon('download')}Download</button>
    <button type="button" disabled data-disabled-kind="bar4-disabled">${icon('download')}Disabled</button>
  </div>
  <div class="swipe-row" style="width:260px;height:46px;--swipe:-100%;">
    <div class="swipe-actions">
      <button type="button" class="swipe-action" data-kind="swipe-danger">Delete</button>
      <button type="button" class="swipe-action neutral" data-kind="swipe-neutral">Rename</button>
      <button type="button" class="swipe-action accent" data-kind="swipe-accent">Star</button>
    </div>
  </div>
  <div class="viewer" style="position:static;display:flex;flex-wrap:wrap;gap:12px;align-items:center;padding:16px;border-radius:12px;">
    <button type="button" class="btn icon player-center-btn" data-kind="player-center-btn" aria-label="Back 10s">${icon('skip-back-10')}</button>
    <button type="button" class="btn icon player-center-btn primary-transport" data-kind="player-center-main" aria-label="Play">${icon('play')}</button>
    <button type="button" class="btn icon player-btn player-settings-btn" data-kind="player-settings-btn" data-uses-before="1" aria-label="Playback settings">${icon('gear')}</button>
    <button type="button" class="btn icon music-ctl-btn" data-kind="music-ctl-btn" data-uses-before="1" aria-label="Next">${icon('next')}</button>
    <button type="button" class="btn icon music-play-btn" data-kind="music-play-btn" aria-label="Play">${icon('play')}</button>
    <div class="player-resume-chip inline">
      <span>Resumed at 12:40</span>
      <button type="button" class="player-resume-btn" data-kind="player-resume-btn">Start over</button>
    </div>
    <div style="width:320px;">
      <button type="button" class="ov-strip shown" data-kind="ov-strip"><span class="ov-strip-text">Storage almost full on Photos</span></button>
      <button type="button" class="ov-unreported" data-kind="ov-unreported"><span>Not reported by studio: fan speed</span></button>
      <a class="ov-pending" href="#" data-kind="ov-pending"><span>Restarting in 2 min</span></a>
    </div>
    <div class="viewer-bar" style="position:static;padding:0;background:none;">
      <div class="bar4" style="width:180px;">
        <button type="button" data-kind="viewer-bar4-btn">${icon('download')}Download</button>
        <button type="button" disabled data-disabled-kind="viewer-bar4-disabled">${icon('download')}Open in…</button>
      </div>
    </div>
  </div>
  <div style="display:flex;gap:12px;align-items:center;">
    <button type="button" class="btn" disabled data-disabled-kind="btn-disabled">Continue</button>
    <button type="button" class="btn primary" disabled data-disabled-kind="btn-primary-disabled">Save</button>
    <button type="button" class="btn icon" disabled data-disabled-kind="btn-icon-disabled" data-uses-before="1" aria-label="More">${icon('more')}</button>
  </div>
</body>
</html>`;
}

function startCraftServer() {
  const fixtureHtml = buildButtonFixtureHtml();
  return startStaticUiServer({
    extraHandler(req, res) {
      const urlPath = (req.url || '/').split('?')[0];
      if (urlPath !== '/__craft-fixture') return false;
      res.writeHead(200, {
        'Content-Type': 'text/html; charset=utf-8',
        'Cache-Control': 'no-store',
      });
      res.end(fixtureHtml);
      return true;
    },
  });
}

function parseScaleFromMatrix(transform) {
  if (!transform || transform === 'none') return 1;
  const m = transform.match(/^matrix\(([^)]+)\)$/);
  if (!m) return NaN;
  const parts = m[1].split(',').map((s) => Number(s.trim()));
  return parts[0];
}

async function readButtonStyleNextFrame(locator, timeoutMs = 2_000) {
  return locator.evaluate(
    (el, timeout) =>
      new Promise((resolve) => {
        let done = false;
        const finish = () => {
          if (done) return;
          done = true;
          clearTimeout(timer);
          const cs = getComputedStyle(el);
          const bf = getComputedStyle(el, '::before');
          resolve({
            transform: cs.transform,
            bg: cs.backgroundColor,
            transitionDuration: cs.transitionDuration,
            touchAction: cs.touchAction,
            beforeOpacity: bf.opacity,
            beforeBg: bf.backgroundColor,
            beforeWidth: bf.width,
            beforeHeight: bf.height,
          });
        };
        const timer = setTimeout(finish, timeout);
        requestAnimationFrame(finish);
      }),
    timeoutMs,
  );
}

browserTest('UI craft: every rendered icon across views resolves to a symbol in icons.js', async (_t, tracker) => {
  const server = await startCraftServer();
  const browser = await launchBrowser();
  const consoleErrors = [];
  const pageErrors = [];
  try {
    const ctx = await browser.newContext({ viewport: { width: 390, height: 844 }, colorScheme: 'dark' });
    const page = tracker.attach(await ctx.newPage(), {
      label: 'icons',
      collectConsole: consoleErrors,
      collectPage: pageErrors,
    });

    const routes = [
      { url: '/?mock#/machines', hashPrefix: '#/machines' },
      { url: '/?mock#/files', hashPrefix: '#/files' },
      { url: '/?mock#/files/tower/home', hashPrefix: '#/files/tower' },
      { url: '/?mock#/activity', hashPrefix: '#/activity' },
      { url: '/?mock#/settings', hashPrefix: '#/settings' },
      { url: '/?mock=tech#/actions', hashPrefix: '#/actions' },
    ];

    const seenIcons = new Set();
    for (const { url: route, hashPrefix } of routes) {
      tracker.setStep(`navigate to ${route}`);
      await page.goto(`${server.url}${route}`, { waitUntil: 'domcontentloaded' });
      await tracker.waitForLocator(page.locator('svg.sprite symbol').first(), `icon sprite on ${route}`, {
        state: 'attached',
      });
      await tracker.waitForFn(
        page,
        (prefix) => location.hash.startsWith(prefix) && document.querySelectorAll('svg use').length > 0,
        hashPrefix,
        `rendered view icons on ${route}`,
      );
      await waitForLayoutSettled(page, 2);

      const check = await page.evaluate(() => {
        const symbols = new Set(
          Array.from(document.querySelectorAll('svg.sprite symbol')).map((s) => s.id),
        );
        const badViewBox = Array.from(document.querySelectorAll('svg.sprite symbol'))
          .filter((s) => s.getAttribute('viewBox') !== '0 0 24 24')
          .map((s) => s.id);
        const missing = [];
        const used = [];
        for (const use of document.querySelectorAll('svg use')) {
          const href = use.getAttribute('href') || use.getAttribute('xlink:href') || '';
          if (!href.startsWith('#i-')) continue;
          const id = href.slice(1);
          used.push(id);
          if (!symbols.has(id)) missing.push(id);
        }
        return { missing, used, badViewBox, symbolCount: symbols.size };
      });

      assert.ok(check.symbolCount >= 30, `Expected full icon sprite on ${route}`);
      assert.deepEqual(check.badViewBox, [], `All symbols must use 24x24 viewBox (${route})`);
      assert.deepEqual(check.missing, [], `Missing icon symbol(s) on ${route}: ${check.missing.join(', ')}`);
      for (const id of check.used) seenIcons.add(id);
    }

    assert.ok(seenIcons.size >= 8, `Expected to inspect multiple live icons across views, saw ${seenIcons.size}`);
    assert.deepEqual(consoleErrors, [], `Unexpected console errors: ${consoleErrors.join('; ')}`);
    assert.deepEqual(pageErrors, [], `Unexpected page errors: ${pageErrors.join('; ')}`);
    await ctx.close();
  } finally {
    await browser.close();
    await server.stop();
  }
});

/** One pass over the fixture's buttons, on its own page so that the passes run side by side. */
function buttonFixtureTest(name, run) {
  browserTest(`UI craft: ${name}`, async (_t, tracker) => {
    const server = await startCraftServer();
    const browser = await launchBrowser();
    try {
      const ctx = await browser.newContext({ viewport: { width: 1024, height: 900 }, colorScheme: 'dark' });
      const page = tracker.attach(await ctx.newPage(), { label: 'buttons' });
      await page.goto(`${server.url}/__craft-fixture`, { waitUntil: 'load' });
      await waitForLayoutSettled(page, 2);
      await run({ page, tracker });
      assert.deepEqual(tracker.consoleErrors, [], `Unexpected console errors: ${tracker.consoleErrors.join('; ')}`);
      assert.deepEqual(tracker.pageErrors, [], `Unexpected page errors: ${tracker.pageErrors.join('; ')}`);
      await ctx.close();
    } finally {
      await browser.close();
      await server.stop();
    }
  });
}

for (const theme of ['dark', 'light']) {
  buttonFixtureTest(`every button kind shows immediate press feedback within one frame and unifies disabled state (${theme})`, async ({ page, tracker }) => {
    const kinds = await page.evaluate(() =>
      Array.from(document.querySelectorAll('[data-kind]')).map((el) => ({
        kind: el.dataset.kind,
        usesBefore: el.dataset.usesBefore === '1',
      })),
    );
    assert.ok(kinds.length >= 20, `Expected every button kind in fixture, got ${kinds.length}`);

    tracker.setStep(`button press feedback (${theme})`);
    await page.evaluate((t) => {
      document.documentElement.dataset.theme = t;
    }, theme);
    await waitForLayoutSettled(page, 2);

    for (const { kind, usesBefore } of kinds) {
      const loc = page.locator(`[data-kind="${kind}"]`);
      await loc.scrollIntoViewIfNeeded();
      const box = await loc.boundingBox();
      assert.ok(box && box.width > 0 && box.height > 0, `Missing box for ${kind} (${theme})`);

      const before = await loc.evaluate((el) => {
        const cs = getComputedStyle(el);
        const bf = getComputedStyle(el, '::before');
        return {
          transform: cs.transform,
          bg: cs.backgroundColor,
          beforeOpacity: bf.opacity,
          beforeBg: bf.backgroundColor,
        };
      });

      await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
      await page.mouse.down();
      let pressed;
      try {
        // Wait one animation frame (with safety timeout) to confirm press response arrives without lag.
        pressed = await readButtonStyleNextFrame(loc);
      } finally {
        await page.mouse.up();
      }

      const scale = parseScaleFromMatrix(pressed.transform);
      assert.ok(
        Math.abs(scale - 0.97) < 0.01,
        `${kind} (${theme}): expected scale(0.97) within 1 frame on pointerdown, got transform="${pressed.transform}"`,
      );
      assert.equal(
        pressed.touchAction,
        'manipulation',
        `${kind} (${theme}): expected touch-action: manipulation`,
      );

      if (usesBefore) {
        assert.equal(
          pressed.beforeOpacity,
          '1',
          `${kind} (${theme}): expected 40 px ::before highlight opacity 1 on pointerdown (was ${before.beforeOpacity})`,
        );
        assert.equal(pressed.beforeWidth, '40px', `${kind} (${theme}): expected 40px highlight width`);
        assert.equal(pressed.beforeHeight, '40px', `${kind} (${theme}): expected 40px highlight height`);
        assert.notEqual(
          pressed.beforeBg,
          'rgba(0, 0, 0, 0)',
          `${kind} (${theme}): expected visible highlight background color`,
        );
      } else {
        assert.notEqual(
          pressed.bg,
          before.bg,
          `${kind} (${theme}): expected background-color step within 1 frame on pointerdown (stayed ${pressed.bg})`,
        );
      }
    }

    // Disabled controls share opacity 0.45, cursor default, and zero press response.
    const disabledKinds = await page.evaluate(() =>
      Array.from(document.querySelectorAll('[data-disabled-kind]')).map((el) => ({
        kind: el.dataset.disabledKind,
        usesBefore: el.dataset.usesBefore === '1',
      })),
    );
    for (const { kind, usesBefore } of disabledKinds) {
      const loc = page.locator(`[data-disabled-kind="${kind}"]`);
      await loc.scrollIntoViewIfNeeded();
      const box = await loc.boundingBox();
      const before = await loc.evaluate((el) => {
        const cs = getComputedStyle(el);
        const bf = getComputedStyle(el, '::before');
        return {
          opacity: cs.opacity,
          cursor: cs.cursor,
          transform: cs.transform,
          bg: cs.backgroundColor,
          beforeOpacity: bf.opacity,
        };
      });
      assert.equal(before.opacity, '0.45', `${kind} (${theme}): expected disabled opacity 0.45`);
      assert.equal(before.cursor, 'default', `${kind} (${theme}): expected disabled cursor default`);

      await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
      await page.mouse.down();
      let pressed;
      try {
        pressed = await readButtonStyleNextFrame(loc);
      } finally {
        await page.mouse.up();
      }
      assert.equal(pressed.transform, 'none', `${kind} (${theme}): disabled control must not scale on press`);
      assert.equal(pressed.bg, before.bg, `${kind} (${theme}): disabled control must not change fill on press`);
      if (usesBefore) {
        assert.equal(
          pressed.beforeOpacity,
          '0',
          `${kind} (${theme}): disabled icon button must not show round highlight on press`,
        );
      }
    }
  });
}

// Colour step stays, scale does not.
buttonFixtureTest('press feedback obeys reduced motion', async ({ page, tracker }) => {
  tracker.setStep('reduced-motion press feedback');
  await page.emulateMedia({ reducedMotion: 'reduce' });
  await page.evaluate(() => {
    document.documentElement.dataset.theme = 'dark';
  });
  await waitForLayoutSettled(page, 2);
  for (const kind of [
    'btn',
    'btn-primary',
    'btn-icon',
    'chip-btn',
    'tabs-btn',
    'swipe-danger',
    'update-note-dismiss',
    'ov-strip',
    'ov-unreported',
    'ov-pending',
  ]) {
    const loc = page.locator(`[data-kind="${kind}"]`);
    const usesBefore = (await loc.getAttribute('data-uses-before')) === '1';
    await loc.scrollIntoViewIfNeeded();
    const box = await loc.boundingBox();
    const before = await loc.evaluate((el) => ({
      bg: getComputedStyle(el).backgroundColor,
      beforeOpacity: getComputedStyle(el, '::before').opacity,
    }));
    await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
    await page.mouse.down();
    let pressed;
    try {
      pressed = await readButtonStyleNextFrame(loc);
    } finally {
      await page.mouse.up();
    }
    assert.equal(
      pressed.transform,
      'none',
      `${kind} (reduced-motion): scale must be dropped under prefers-reduced-motion: reduce`,
    );
    if (usesBefore) {
      assert.equal(
        pressed.beforeOpacity,
        '1',
        `${kind} (reduced-motion): colour highlight must stay under prefers-reduced-motion: reduce`,
      );
    } else {
      assert.notEqual(
        pressed.bg,
        before.bg,
        `${kind} (reduced-motion): colour step must stay under prefers-reduced-motion: reduce`,
      );
    }
  }
});

browserTest(
  'UI craft: focus rings on .tabs and .filters fit fully inside their scroll containers and follow element shapes',
  async (_t, tracker) => {
  const server = await startCraftServer();
  const browser = await launchBrowser();
  try {
    // 1. Live wide split view: .split-tools .tabs
    const wideCtx = await browser.newContext({ viewport: { width: 1280, height: 800 }, colorScheme: 'dark' });
    const widePage = tracker.attach(await wideCtx.newPage(), { label: 'wide-focus' });
    await widePage.goto(`${server.url}/?mock#/machines`, { waitUntil: 'domcontentloaded' });
    await tracker.waitForLocator(widePage.locator('.split-tools .tabs button').first(), 'split .tabs button');
    await waitForLayoutSettled(widePage, 2);

    const wideTabsCheck = await widePage.evaluate(() => {
      const container = document.querySelector('.split-tools .tabs');
      const btn = container.querySelector('button');
      btn.focus({ focusVisible: true });
      const cr = container.getBoundingClientRect();
      const br = btn.getBoundingClientRect();
      const cs = getComputedStyle(btn);
      const outlineW = parseFloat(cs.outlineWidth) || 0;
      const outlineOff = parseFloat(cs.outlineOffset) || 0;
      const extent = outlineW + Math.max(0, outlineOff);
      return {
        containerTop: cr.top,
        containerBottom: cr.bottom,
        containerLeft: cr.left,
        containerRight: cr.right,
        ringTop: br.top - extent,
        ringBottom: br.bottom + extent,
        ringLeft: br.left - extent,
        ringRight: br.right + extent,
        outlineW,
        outlineStyle: cs.outlineStyle,
        borderRadius: parseFloat(cs.borderRadius) || 0,
      };
    });
    assert.ok(wideTabsCheck.outlineW >= 2, `Expected >= 2px outline on split .tabs button, got ${wideTabsCheck.outlineW}`);
    assert.ok(
      wideTabsCheck.ringTop >= wideTabsCheck.containerTop - 0.25,
      `Split .tabs focus ring clipped at top: ringTop=${wideTabsCheck.ringTop} < containerTop=${wideTabsCheck.containerTop}`,
    );
    assert.ok(
      wideTabsCheck.ringBottom <= wideTabsCheck.containerBottom + 0.25,
      `Split .tabs focus ring clipped at bottom: ringBottom=${wideTabsCheck.ringBottom} > containerBottom=${wideTabsCheck.containerBottom}`,
    );
    assert.ok(
      wideTabsCheck.ringLeft >= wideTabsCheck.containerLeft - 0.25,
      `Split .tabs focus ring clipped at left: ringLeft=${wideTabsCheck.ringLeft} < containerLeft=${wideTabsCheck.containerLeft}`,
    );
    await wideCtx.close();

    // 2. Live phone view: .filters in Files search
    const phoneCtx = await browser.newContext({ viewport: { width: 390, height: 844 }, colorScheme: 'dark' });
    const phonePage = tracker.attach(await phoneCtx.newPage(), { label: 'phone-focus' });
    await phonePage.goto(`${server.url}/?mock#/files/tower/home`, { waitUntil: 'domcontentloaded' });
    await tracker.waitForLocator(phonePage.locator('input[type="search"]').first(), 'Files search input');
    await phonePage.locator('input[type="search"]').first().fill('a');
    await tracker.waitForLocator(phonePage.locator('.filters button').first(), 'Files search filter button');
    await waitForLayoutSettled(phonePage, 2);

    const filtersCheck = await phonePage.evaluate(() => {
      const container = document.querySelector('.filters');
      const btn = container.querySelector('button');
      btn.focus({ focusVisible: true });
      const cr = container.getBoundingClientRect();
      const br = btn.getBoundingClientRect();
      const cs = getComputedStyle(btn);
      const outlineW = parseFloat(cs.outlineWidth) || 0;
      const outlineOff = parseFloat(cs.outlineOffset) || 0;
      const extent = outlineW + Math.max(0, outlineOff);
      return {
        containerTop: cr.top,
        containerBottom: cr.bottom,
        containerLeft: cr.left,
        ringTop: br.top - extent,
        ringBottom: br.bottom + extent,
        ringLeft: br.left - extent,
        outlineW,
      };
    });
    assert.ok(filtersCheck.outlineW >= 2, `Expected >= 2px outline on .filters button, got ${filtersCheck.outlineW}`);
    assert.ok(
      filtersCheck.ringTop >= filtersCheck.containerTop - 0.25,
      `.filters focus ring clipped at top: ringTop=${filtersCheck.ringTop} < containerTop=${filtersCheck.containerTop}`,
    );
    assert.ok(
      filtersCheck.ringBottom <= filtersCheck.containerBottom + 0.25,
      `.filters focus ring clipped at bottom: ringBottom=${filtersCheck.ringBottom} > containerBottom=${filtersCheck.containerBottom}`,
    );
    assert.ok(
      filtersCheck.ringLeft >= filtersCheck.containerLeft - 0.25,
      `.filters focus ring clipped at left: ringLeft=${filtersCheck.ringLeft} < containerLeft=${filtersCheck.containerLeft}`,
    );

    // 3. Shape-matched focus rings on fixture: .tabs, .filters, .player-resume-btn, .update-note-dismiss, .btn.icon, .swipe-action
    await phonePage.goto(`${server.url}/__craft-fixture`, { waitUntil: 'load' });
    await waitForLayoutSettled(phonePage, 2);
    const shapeCheck = await phonePage.evaluate(() => {
      const inspect = (sel) => {
        const el = document.querySelector(sel);
        el.focus({ focusVisible: true });
        const cs = getComputedStyle(el);
        const br = el.getBoundingClientRect();
        return {
          outlineWidth: parseFloat(cs.outlineWidth) || 0,
          outlineOffset: parseFloat(cs.outlineOffset) || 0,
          borderRadius: cs.borderRadius,
          width: br.width,
          height: br.height,
          boxShadow: cs.boxShadow,
        };
      };
      const containerRing = (containerSel) => {
        const c = document.querySelector(containerSel);
        const btn = c.querySelector('button');
        btn.focus({ focusVisible: true });
        const cr = c.getBoundingClientRect();
        const br = btn.getBoundingClientRect();
        const cs = getComputedStyle(btn);
        const extent = (parseFloat(cs.outlineWidth) || 0) + Math.max(0, parseFloat(cs.outlineOffset) || 0);
        return {
          topOk: br.top - extent >= cr.top - 0.25,
          bottomOk: br.bottom + extent <= cr.bottom + 0.25,
          leftOk: br.left - extent >= cr.left - 0.25,
        };
      };
      return {
        tabs: containerRing('#fixture-tabs'),
        filters: containerRing('#fixture-filters'),
        resume: inspect('[data-kind="player-resume-btn"]'),
        dismiss: inspect('[data-kind="update-note-dismiss"]'),
        icon: inspect('[data-kind="btn-icon"]'),
        swipeDanger: inspect('[data-kind="swipe-danger"]'),
        swipeAccent: inspect('[data-kind="swipe-accent"]'),
      };
    });

    assert.equal(shapeCheck.tabs.topOk && shapeCheck.tabs.bottomOk && shapeCheck.tabs.leftOk, true, 'Fixture .tabs focus ring must fit inside container');
    assert.equal(shapeCheck.filters.topOk && shapeCheck.filters.bottomOk && shapeCheck.filters.leftOk, true, 'Fixture .filters focus ring must fit inside container');
    assert.equal(shapeCheck.resume.borderRadius, '999px', '.player-resume-btn focus ring must follow pill radius');
    assert.equal(shapeCheck.dismiss.borderRadius, '50%', '.update-note-dismiss focus ring must follow circular radius');
    assert.equal(shapeCheck.icon.borderRadius, '50%', '.btn.icon focus ring must follow circular radius');
    assert.ok(shapeCheck.swipeDanger.outlineWidth >= 2 && shapeCheck.swipeDanger.outlineOffset < 0, '.swipe-action focus ring must be a full inset >= 2px ring');
    assert.ok(shapeCheck.swipeAccent.outlineWidth >= 2 && shapeCheck.swipeAccent.outlineOffset < 0 && shapeCheck.swipeAccent.boxShadow !== 'none', '.swipe-action.accent focus ring must keep inset contrast band');

    assert.deepEqual(tracker.consoleErrors, [], `Unexpected console errors: ${tracker.consoleErrors.join('; ')}`);
    assert.deepEqual(tracker.pageErrors, [], `Unexpected page errors: ${tracker.pageErrors.join('; ')}`);
    await phoneCtx.close();
  } finally {
    await browser.close();
    await server.stop();
  }
  },
);

browserTest('a low window shows what a screen is about', { timeout: 60_000 }, async (t, tracker) => {
  const server = await startStaticUiServer();
  const browser = await launchBrowser();
  try {
    const context = await browser.newContext({
      viewport: { width: 568, height: 320 },
      hasTouch: true,
      isMobile: true,
      reducedMotion: 'reduce',
    });
    const page = await context.newPage();
    tracker.attach(page);
    await page.addInitScript(() => 
      localStorage.setItem('legion.settings.v1', JSON.stringify({ textSize: 'large' })),
    );
    const open = async (route) => {
      await page.goto(`${server.url}/?mock=multi${route}`);
      await page.locator('.main').waitFor();
    };
    const whole = async (locator, what) => {
      await locator.waitFor();
      await waitForLayoutSettled(page);
      const [box, main] = [await locator.boundingBox(), await page.locator('.main').boundingBox()];
      assert.ok(
        box.y >= main.y - 0.5 && box.y + box.height <= main.y + main.height + 0.5,
        `${what} at ${box.y} to ${box.y + box.height} is outside ${main.y} to ${main.y + main.height}`,
      );
    };

    await open('#/machines/laptop/command');
    assert.equal(await page.evaluate(() => document.documentElement.dataset.text), 'large');
    await whole(page.locator('.main').getByText('laptop is off.'), 'the message');
    await whole(page.getByRole('button', { name: 'Wake laptop' }), 'its button');

    await open('#/files/@search?q=zzzzqq');
    await whole(page.getByText('Nothing found.'), 'the message of a search');
    await whole(page.getByRole('link', { name: 'Search inside files' }), 'the button of a search');

    await open('#/machines/tower/command');
    const input = page.locator('.composer input[type="text"]');
    await input.fill('echo hello');
    await input.press('Enter');
    const output = page.locator('.main pre').last();
    await output.waitFor();
    assert.equal(await page.locator('.nav').isVisible(), false);
    await whole(output, 'the output');

    await page.evaluate(() => {
      const root = document.documentElement;
      root.setAttribute('data-keyboard', '');
      root.style.setProperty('--ime-inset-bottom', '150px');
    });
    await whole(output, 'the output above the keyboard');
    const dock = await page.locator('.dock').boundingBox();
    assert.ok(dock.y + dock.height <= 170.5, 'The command line stays above the keyboard');
    await context.close();

    // A name as long as a name can be takes two lines of the head and no more.
    const narrow = await browser.newPage({ viewport: { width: 320, height: 568 } });
    await narrow.goto(`${server.url}/?mock=multi#/machines/tower/command`);
    const name = narrow.locator('.top h1 > span');
    await name.waitFor();
    const before = (await narrow.locator('.main').boundingBox()).height;
    await name.evaluate((el) => {
      el.textContent = 'workstation-'.repeat(17);
    });
    await waitForLayoutSettled(narrow);
    const after = (await narrow.locator('.main').boundingBox()).height;
    assert.ok(before - after <= 30, `A long name took ${before - after} px from the output`);
  } finally {
    await browser.close();
    await server.stop();
  }
});

browserTest('the head of a machine keeps the end of a long name on the smallest phone', async () => {
  const server = await startStaticUiServer();
  const browser = await launchBrowser();
  try {
    const page = await browser.newPage({ viewport: { width: 320, height: 640 } });
    await page.addInitScript(() => localStorage.setItem('legion.settings.v1', JSON.stringify({ textSize: 'large' })));
    const name = 'studio-rendering-workstation-north-01';
    await page.goto(`${server.url}/?mock=longnames#/machines/${name}`);
    const head = page.locator('.top h1');
    await head.locator('[data-fn-ready="1"]').waitFor();
    const lines = await head.locator('.fn-line').allInnerTexts();
    assert.equal(lines.length, 2);
    assert.match(lines[0], /^studio-.*…/);
    assert.match(lines[1], /north-01$/);
    assert.ok(await head.locator('.fn-line').evaluateAll((els) => els.every((el) => el.scrollWidth <= el.clientWidth)));
    assert.equal(await head.locator('.fn-slot').getAttribute('title'), name);
  } finally {
    await browser.close();
    await server.stop();
  }
});

browserTest('a name of 200 characters widens no screen and leaves room for the rest', { timeout: 90_000 }, async (_t, tracker) => {
  const server = await startStaticUiServer();
  const browser = await launchBrowser();
  const name = `${'a_very_long_machine_name_'.repeat(8)}tower`.slice(-200);
  try {
    for (const [viewport, screens] of [
      [{ width: 320, height: 568 }, ['settings/checkup', 'settings/sync', 'settings/agents', `settings/connections/node/${name}`, `machines/${name}`]],
      [{ width: 834, height: 1112 }, ['activity', 'settings/checkup']],
    ]) {
      const page = await browser.newPage({ viewport });
      tracker.attach(page);
      await page.addInitScript(() => localStorage.setItem('legion.settings.v1', JSON.stringify({ textSize: 'large' })));
      await page.route('**/link/mock*.js', async (route) => {
        const body = await (await route.fetch()).text();
        await route.fulfill({ contentType: 'text/javascript', body: body.replace(/(?<![\w./-])tower(?![\w.-])/g, name) });
      });
      for (const screen of screens) {
        tracker.setStep(`${screen.split('/').slice(0, 3).join('/').slice(0, 40)} at ${viewport.width}`);
        await page.goto(`${server.url}/?mock=fleet&at=${screens.indexOf(screen)}#/${screen}`);
        await page.locator('.row, .facts').first().waitFor();
        await page.waitForFunction(() => !document.querySelector('.manage-wait, .loading') && /tower/.test(document.body.innerText));
        await waitForLayoutSettled(page, 2);
        const wide = await page.evaluate(() =>
          [document.documentElement, ...document.querySelectorAll('.scroll-container, .settings-pane, .split-body')]
            .filter((el) => el.scrollWidth > el.clientWidth + 1)
            .map((el) => `${el.className || el.tagName} ${el.scrollWidth} > ${el.clientWidth}`),
        );
        assert.deepEqual(wide, []);
        // No row or heading is the whole name.
        const tall = await page.evaluate(() =>
          [...document.querySelectorAll('h1, h2, .row .title, .row .sub:not(.wrap)')]
            .filter((el) => el.getClientRects().length && el.getBoundingClientRect().height > 5.5 * parseFloat(getComputedStyle(el).lineHeight))
            .map((el) => el.textContent.slice(0, 60)),
        );
        assert.deepEqual(tall, []);
      }
      await page.close();
    }
  } finally {
    await browser.close();
    await server.stop();
  }
});

browserTest('with text twice as large a fact stands below its name, in whole words', async () => {
  const server = await startStaticUiServer();
  const browser = await launchBrowser();
  try {
    const page = await browser.newPage({ viewport: { width: 320, height: 568 } });
    await page.goto(`${server.url}/?mock=fleet#/settings/connections/node/pi`);
    await page.locator('.facts').first().waitFor();
    const below = () =>
      page.locator('.facts > div').evaluateAll((rows) =>
        rows.map((row) => row.querySelector('dd').getBoundingClientRect().top >= row.querySelector('dt').getBoundingClientRect().bottom));
    assert.ok((await below()).every((is) => !is));
    await page.evaluate(() => {
      const root = document.documentElement;
      for (const size of ['--text-base', '--text-sub']) root.style.setProperty(size, `${2 * parseFloat(getComputedStyle(root).getPropertyValue(size))}px`);
    });
    assert.ok((await below()).every(Boolean));
  } finally {
    await browser.close();
    await server.stop();
  }
});

browserTest('a keyboard covers no field that is typed in, upright or on the side', { timeout: 60_000 }, async () => {
  const server = await startStaticUiServer();
  const browser = await launchBrowser();
  const sheet = (page) => page.getByRole('dialog').getByRole('textbox').first();
  const fromMore = (item) => async (page) => {
    await page.getByRole('button', { name: 'More', exact: true }).first().click();
    await page.getByRole('dialog').getByText(item, { exact: true }).click();
    return sheet(page);
  };
  const pressed = (name) => async (page) => {
    await page.getByRole('button', { name, exact: true }).first().click();
    return sheet(page);
  };
  const machine = (tab) => `machines/tower/${tab}`;
  const fields = [
    ['command', machine('command'), async (page) => page.getByRole('textbox', { name: 'Command' }).first()],
    ['search', machine('files'), async (page) => page.getByPlaceholder('Search', { exact: true }).last()],
    ['new folder', machine('files'), fromMore('New folder')],
    ['go to folder', machine('files'), fromMore('Go to folder')],
    ['rename', machine('files'), async (page) => {
      await page.locator('main .list .row', { hasText: 'Documents' }).dispatchEvent('contextmenu');
      await page.getByRole('dialog').getByText('Rename', { exact: true }).click();
      return page.getByLabel('New name');
    }],
    ['add a machine', 'settings/add-machine', pressed('Add by address')],
    ['make a token', 'settings/tokens', pressed('Make a token')],
    ['new tool', 'settings/custom-tools', pressed('New tool')],
  ];
  // As measured on Android: the page stays as high as it was, and the keyboard lies over it.
  const phones = [
    { width: 412, height: 915, keys: 336, top: 52, left: 0 },
    { width: 732, height: 412, keys: 261, top: 28, left: 0 },
    { width: 915, height: 412, keys: 261, top: 28, left: 50 },
  ];
  try {
    await Promise.all(phones.map(async ({ width, height, keys, top, left }) => {
      const context = await browser.newContext({ viewport: { width, height }, hasTouch: true, isMobile: true });
      for (const [name, section, find] of fields) {
        const page = await context.newPage();
        await page.goto(`${server.url}/?mock=multi#/${section}`);
        const insets = (ime) =>
          page.evaluate(
            ([t, l, k]) => {
              const root = document.documentElement;
              root.style.setProperty('--safe-area-inset-top', `${t}px`);
              root.style.setProperty('--safe-area-inset-left', `${l}px`);
              root.style.setProperty('--safe-area-inset-bottom', '24px');
              root.style.setProperty('--ime-inset-bottom', `${k}px`);
              root.toggleAttribute('data-keyboard', k > 0);
              window.dispatchEvent(new Event('legion-insets'));
            },
            [top, left, ime],
          );
        await insets(0);
        const field = await find(page);
        await field.focus();
        await insets(keys);
        // A sheet slides in.
        await page.waitForFunction(() => !document.querySelector('.sheet')?.getAnimations().length);
        await waitForLayoutSettled(page);
        const what = `${name} at ${width}x${height}`;
        const at = await field.boundingBox();
        assert.ok(at.y >= top && at.y + at.height <= height - keys, `${what}: ${JSON.stringify(at)}`);
        assert.ok(await field.evaluate((el) => {
          const box = el.getBoundingClientRect();
          return document.elementFromPoint(box.left + box.width / 2, box.top + box.height / 2) === el;
        }), `${what}: something lies over it`);
        if (height > 500 && name === 'new folder') {
          const create = await page.getByRole('button', { name: 'Create' }).boundingBox();
          assert.ok(create.y + create.height <= height - keys, `${what}: its button is under the keyboard`);
        }
        await insets(0);
        await waitForLayoutSettled(page);
        assert.ok(await field.isVisible(), `${what}: gone with the keyboard`);
        await page.close();
      }
      await context.close();
    }));
  } finally {
    await browser.close();
    await server.stop();
  }
});

browserTest('a phone on its side keeps titles, menus and sheets clear of its bar and its cutout', async () => {
  const server = await startStaticUiServer();
  const browser = await launchBrowser();
  const inset = { top: 28, right: 48, bottom: 16, left: 40 };
  try {
    for (const viewport of [{ width: 915, height: 412 }, { width: 732, height: 360 }]) {
      const page = await browser.newPage({ viewport, hasTouch: true, isMobile: true });
      const clear = async (selector) => {
        await page.locator(selector).first().waitFor();
        await waitForLayoutSettled(page);
        const box = await page.locator(selector).first().boundingBox();
        const where = `${selector} at ${viewport.width}: ${JSON.stringify(box)}`;
        assert.ok(box.y >= inset.top, where);
        assert.ok(box.x >= inset.left, where);
        assert.ok(box.x + box.width <= viewport.width - inset.right, where);
      };
      await page.goto(`${server.url}/?mock=multi#/machines/tower`);
      await page.evaluate((sides) => {
        for (const [side, px] of Object.entries(sides)) {
          document.documentElement.style.setProperty(`--safe-area-inset-${side}`, `${px}px`);
        }
      }, inset);
      await clear('[aria-label="Power, tower"]');
      await page.locator('[aria-label="Power, tower"]').first().click();
      await clear('.menu-box');
      await page.goBack();
      await page.evaluate(() => { location.hash = '#/files/tower/~'; });
      await page.locator('button[aria-label*="notes.txt"]').last().click();
      await clear('.sheet');
      await page.close();
    }
  } finally {
    await browser.close();
    await server.stop();
  }
});
