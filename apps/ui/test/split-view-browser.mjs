// Structural split-view alignment tests across viewports (1100x720, 1440x900, 1920x1080),
// all five split tabs, breakpoint edges (819px phone vs 820px split), long names, empty right pane,
// and dual-pane scrolling. Optionally writes 1440x900 dark/light reference screenshots when
// LEGION_SPLIT_SHOTS_DIR is set.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { routeHref } from '../lib/route.js';
import {
  browserTest,
  launchBrowser,
  setTheme,
  startStaticUiServer,
  waitForLayoutSettled,
} from './browser-helpers.mjs';

const SHOTS_DIR = process.env.LEGION_SPLIT_SHOTS_DIR || '';

const VIEWPORTS = [
  { width: 1100, height: 720 },
  { width: 1440, height: 900 },
  { width: 1920, height: 1080 },
];

const LONG_MACHINE_NAME = 'studio-rendering-workstation-north-01';
const LONG_FOLDER_NAME =
  '2026-annual-architecture-deliverables-and-reference-assets-quarterly-verified-archive-release';

async function maybeShot(page, name) {
  if (!SHOTS_DIR) return;
  fs.mkdirSync(SHOTS_DIR, { recursive: true });
  await page.screenshot({ path: path.join(SHOTS_DIR, `${name}.png`) });
}

async function measureSplitGeometry(page) {
  return page.evaluate(() => {
    const canvas = document.createElement('canvas');
    const ctx = canvas.getContext('2d');

    function textBaseline(root) {
      if (!root) return null;
      const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
      let node;
      while ((node = walker.nextNode())) {
        const text = node.nodeValue || '';
        const idx = text.search(/\S/);
        if (idx < 0) continue;
        const parentEl = node.parentElement;
        if (!parentEl) continue;
        const style = getComputedStyle(parentEl);
        if (style.visibility === 'hidden' || style.display === 'none') continue;
        const range = document.createRange();
        range.setStart(node, idx);
        range.setEnd(node, Math.min(text.length, idx + 8));
        const rect = range.getBoundingClientRect();
        if (rect.width === 0 || rect.height === 0) continue;
        ctx.font = `${style.fontStyle} ${style.fontWeight} ${style.fontSize} ${style.fontFamily}`;
        const m = ctx.measureText('Ag');
        const ascent = m.fontBoundingBoxAscent;
        const descent = m.fontBoundingBoxDescent;
        const ratio =
          Number.isFinite(ascent) && Number.isFinite(descent) && ascent + descent > 0
            ? ascent / (ascent + descent)
            : 0.78;
        return {
          text: text.trim(),
          top: rect.top,
          bottom: rect.bottom,
          baseline: rect.top + rect.height * ratio,
          fontSize: style.fontSize,
          fontWeight: style.fontWeight,
          lineHeight: style.lineHeight,
          fontFamily: style.fontFamily,
        };
      }
      return null;
    }

    function box(el) {
      if (!el) return null;
      const r = el.getBoundingClientRect();
      return {
        top: r.top,
        bottom: r.bottom,
        left: r.left,
        right: r.right,
        width: r.width,
        height: r.height,
        clientWidth: el.clientWidth,
        clientHeight: el.clientHeight,
        scrollWidth: el.scrollWidth,
        scrollHeight: el.scrollHeight,
      };
    }

    function firstVisualChildTop(body) {
      if (!body) return null;
      const candidates = body.querySelectorAll('.list, .tiles, .meters, .ov-rows, .notice, .empty, .split-empty, .card, .field, .out, .actions');
      for (const el of candidates) {
        const r = el.getBoundingClientRect();
        if (r.width > 0 && r.height > 0) return r.top;
      }
      return null;
    }

    function gutterViolations(row, name) {
      if (!row) return [];
      const rowRect = row.getBoundingClientRect();
      const cs = getComputedStyle(row);
      const borderLeft = parseFloat(cs.borderLeftWidth) || 0;
      const contentRightEdge = rowRect.left + borderLeft + row.clientWidth;
      const bad = [];
      const els = row.querySelectorAll(
        'h1, h2, a, button, input, select, textarea, .list, .tiles, .machine, .row, .tile, .split-fact, .split-label-text, .split-label-fact, .where, .machine-state, .tabs, .meters, .ov-rows, .ov-line, .ov-strip, .notice',
      );
      for (const el of els) {
        const r = el.getBoundingClientRect();
        if (r.width === 0 || r.height === 0) continue;
        // Skip items scrolled out of view horizontally inside a clipped strip or vertically outside viewport.
        if (r.bottom <= rowRect.top || r.top >= rowRect.bottom) continue;
        if (r.right > contentRightEdge + 0.75) {
          bad.push({
            row: name,
            tag: el.tagName.toLowerCase(),
            cls: el.className || '',
            right: Number(r.right.toFixed(2)),
            contentRightEdge: Number(contentRightEdge.toFixed(2)),
            overflowPx: Number((r.right - contentRightEdge).toFixed(2)),
          });
        }
      }
      return bad;
    }

    const main = document.querySelector('main.main');
    const split = document.querySelector('.split');
    const leftPane = split?.querySelector('.split-left');
    const rightPane = split?.querySelector('.split-right');
    const leftTitleRow = leftPane?.querySelector('.split-title');
    const rightTitleRow = rightPane?.querySelector('.split-title');
    const leftToolsRow = leftPane?.querySelector('.split-tools');
    const rightToolsRow = rightPane?.querySelector('.split-tools');
    const leftLabelRow = leftPane?.querySelector('.split-label');
    const rightLabelRow = rightPane?.querySelector('.split-label');
    const leftBody = leftPane?.querySelector('.split-body');
    const rightBody = rightPane?.querySelector('.split-body');

    const leftH = leftTitleRow?.querySelector('.pane-title');
    const rightH = rightTitleRow?.querySelector('.pane-title');
    const leftFactEl = leftTitleRow?.querySelector('.split-fact');
    const rightFactEl = rightTitleRow?.querySelector('.split-fact');
    // The headings of Files scroll with their rows; the first one starts where a pane's label would.
    const scrolling = leftBody?.querySelector('.files-home .label') || null;
    const leftLabelTextEl = scrolling || leftLabelRow?.querySelector('.split-label-text') || leftLabelRow;
    const leftLabelFactEl = (scrolling || leftLabelRow)?.querySelector('.label-fact, .split-label-fact');
    const leftBodyBox = box(leftBody);
    if (scrolling) leftBodyBox.top = box(scrolling.nextElementSibling).top;
    const rightLabelPrimaryEl =
      rightLabelRow?.querySelector('.where, .split-label-text') || rightLabelRow;
    const rightLabelFactEl = rightLabelRow?.querySelector('.split-label-fact, .machine-state');
    const leftInput = leftToolsRow?.querySelector('input');
    const rightInput = rightToolsRow?.querySelector('input');
    const rightListEl = rightBody?.querySelector('.list, .grid, .meters, .ov-rows');

    // Check that the three figures of a machine never collide with its state or with each other.
    const statOverlaps = [];
    for (const line of document.querySelectorAll('.split-left .machine-line')) {
      const figures = Array.from(line.querySelector('.machine-figures')?.children || []);
      let left = line.querySelector('.machine-word')?.getBoundingClientRect().right ?? 0;
      for (const figure of figures) {
        const range = document.createRange();
        range.selectNode(figure.lastChild);
        const text = range.getBoundingClientRect();
        const cell = figure.getBoundingClientRect();
        if (text.width > 0 && (text.left < left + 1 || text.width > cell.width + 1)) {
          statOverlaps.push({
            text: figure.textContent?.trim() || '',
            left: Number(text.left.toFixed(1)),
            after: Number(left.toFixed(1)),
            cellWidth: Number(cell.width.toFixed(1)),
          });
        }
        left = Math.max(left, text.right);
      }
    }

    return {
      viewportWidth: window.innerWidth,
      viewportHeight: window.innerHeight,
      hasTopHeader: Boolean(document.querySelector('header.top')),
      hasSplit: Boolean(split),
      main: box(main),
      leftPane: box(leftPane),
      rightPane: box(rightPane),
      dividerWidth: leftPane ? parseFloat(getComputedStyle(leftPane).borderRightWidth) || 0 : 0,
      leftTitleRow: box(leftTitleRow),
      rightTitleRow: box(rightTitleRow),
      leftToolsRow: box(leftToolsRow),
      rightToolsRow: box(rightToolsRow),
      leftLabelRow: box(leftLabelRow),
      rightLabelRow: box(rightLabelRow),
      leftBody: leftBodyBox,
      rightBody: box(rightBody),
      leftBodyGutter: leftBody ? getComputedStyle(leftBody).scrollbarGutter : '',
      rightBodyGutter: rightBody ? getComputedStyle(rightBody).scrollbarGutter : '',
      leftTitleBase: textBaseline(leftH),
      leftFactBase: textBaseline(leftFactEl),
      rightTitleBase: textBaseline(rightH),
      rightFactBase: textBaseline(rightFactEl),
      rightFactBox: box(rightFactEl),
      leftLabelBase: textBaseline(leftLabelTextEl),
      leftLabelFactBase: textBaseline(leftLabelFactEl),
      rightLabelBase: textBaseline(rightLabelPrimaryEl),
      rightLabelFactBase: textBaseline(rightLabelFactEl),
      leftInputBox: box(leftInput),
      rightInputBox: box(rightInput),
      leftFirstChildTop: firstVisualChildTop(leftBody),
      rightFirstChildTop: firstVisualChildTop(rightBody),
      rightListBox: box(rightListEl),
      rightEmptyBox: box(rightBody?.querySelector('.split-empty')),
      statOverlaps,
      gutterViolations: [
        ...gutterViolations(leftTitleRow, 'left-title'),
        ...gutterViolations(rightTitleRow, 'right-title'),
        ...gutterViolations(leftToolsRow, 'left-tools'),
        ...gutterViolations(rightToolsRow, 'right-tools'),
        ...gutterViolations(leftLabelRow, 'left-label'),
        ...gutterViolations(rightLabelRow, 'right-label'),
        ...gutterViolations(leftBody, 'left-body'),
        ...gutterViolations(rightBody, 'right-body'),
      ],
    };
  });
}

function assertNear(actual, expected, tolerance, label) {
  assert.ok(
    actual != null && expected != null && Math.abs(actual - expected) <= tolerance,
    `${label}: expected ${actual} to be within ${tolerance}px of ${expected} (diff=${
      actual != null && expected != null ? (actual - expected).toFixed(2) : 'null'
    })`,
  );
}

function assertSplitAligned(m, label, { expectRightContent = true, expectMatchingFirstTop = true, expectRightFactAlignedWithList = false, expectRightLabel = true, expectLabels = true, detailFromTop = false } = {}) {
  assert.equal(m.hasTopHeader, false, `${label}: header.top must be absent in wide split mode`);
  assert.equal(m.hasSplit, true, `${label}: .split must be mounted`);
  assert.equal(m.dividerWidth, 1, `${label}: 1px divider expected between panes`);

  // No page-level scroll.
  assert.ok(
    m.main.scrollHeight <= m.main.clientHeight + 1,
    `${label}: main should not scroll (scrollHeight=${m.main.scrollHeight}, clientHeight=${m.main.clientHeight})`,
  );

  // Left pane width matches clamp(300px, 28vw, 380px).
  const expectedLeftWidth = Math.max(300, Math.min(380, m.viewportWidth * 0.28));
  assertNear(m.leftPane.width, expectedLeftWidth, 1.5, `${label} left pane width`);

  // Header rows must not gain vertical scrollbars.
  for (const [rowName, rowBox] of [
    ['leftTitleRow', m.leftTitleRow],
    ['rightTitleRow', m.rightTitleRow],
    ['leftToolsRow', m.leftToolsRow],
    ['rightToolsRow', m.rightToolsRow],
    ['leftLabelRow', m.leftLabelRow],
    ...(expectRightLabel && expectLabels ? [['rightLabelRow', m.rightLabelRow]] : []),
  ]) {
    assert.ok(
      rowBox.scrollHeight <= rowBox.clientHeight + 1,
      `${label}: ${rowName} unexpectedly scrolls vertically (${rowBox.scrollHeight} > ${rowBox.clientHeight})`,
    );
  }

  // Shared row tracks: exact same top & height across left and right panes.
  assertNear(m.leftTitleRow.top, m.rightTitleRow.top, 1, `${label} title row top`);
  assertNear(m.leftTitleRow.height, m.rightTitleRow.height, 1, `${label} title row height`);
  assertNear(m.leftToolsRow.top, m.rightToolsRow.top, 1, `${label} tools row top`);
  assertNear(m.leftToolsRow.height, m.rightToolsRow.height, 1, `${label} tools row height`);
  if (!expectLabels) {
    assertNear(m.leftBody.top, m.rightBody.top, 1, `${label} body row top`);
  } else if (expectRightLabel) {
    assertNear(m.leftLabelRow.top, m.rightLabelRow.top, 1, `${label} label row top`);
    assertNear(m.leftLabelRow.height, m.rightLabelRow.height, 1, `${label} label row height`);
    assertNear(m.leftBody.top, m.rightBody.top, 1, `${label} body row top`);
  } else {
    // A detail with nothing to say above its content leaves no gap there.
    assertNear((detailFromTop ? m.leftToolsRow : m.leftLabelRow).top, m.rightBody.top, 1, `${label} detail starts right below its own rows`);
  }

  // Scrollbar gutters reserved on both bodies.
  assert.ok(m.leftBodyGutter.includes('stable'), `${label}: left body scrollbar-gutter should be stable (got "${m.leftBodyGutter}")`);
  assert.ok(m.rightBodyGutter.includes('stable'), `${label}: right body scrollbar-gutter should be stable (got "${m.rightBodyGutter}")`);

  // No element's right edge enters any scrollbar gutter.
  assert.deepEqual(
    m.gutterViolations,
    [],
    `${label}: elements entered scrollbar gutter: ${JSON.stringify(m.gutterViolations)}`,
  );

  // Machine card metric labels never overflow into adjacent columns.
  assert.deepEqual(
    m.statOverlaps,
    [],
    `${label}: machine stat labels overflowed their column: ${JSON.stringify(m.statOverlaps)}`,
  );

  // When both panes have search inputs, they share top and height.
  if (m.leftInputBox && m.rightInputBox) {
    assertNear(m.leftInputBox.top, m.rightInputBox.top, 1, `${label} search input top`);
    assertNear(m.leftInputBox.height, m.rightInputBox.height, 1, `${label} search input height`);
  }

  // Left label fact sits on same baseline as left label text.
  if (m.leftLabelBase && m.leftLabelFactBase) {
    assertNear(m.leftLabelBase.baseline, m.leftLabelFactBase.baseline, 1, `${label} left label vs fact baseline`);
  }

  // Left title fact sits on same baseline as left title text.
  if (m.leftTitleBase && m.leftFactBase) {
    assertNear(m.leftTitleBase.baseline, m.leftFactBase.baseline, 1, `${label} left title vs fact baseline`);
  }

  if (expectRightContent) {
    // Both pane titles share the exact same type style and sit on one baseline within 1 px.
    assert.ok(m.leftTitleBase && m.rightTitleBase, `${label}: both pane titles must render text`);
    assert.equal(m.leftTitleBase.fontSize, m.rightTitleBase.fontSize, `${label}: title font-size mismatch`);
    assert.equal(m.leftTitleBase.fontWeight, m.rightTitleBase.fontWeight, `${label}: title font-weight mismatch`);
    assert.equal(m.leftTitleBase.lineHeight, m.rightTitleBase.lineHeight, `${label}: title line-height mismatch`);
    assertNear(m.leftTitleBase.baseline, m.rightTitleBase.baseline, 1, `${label} title baseline`);

    if (m.rightFactBase) {
      assertNear(m.rightTitleBase.baseline, m.rightFactBase.baseline, 1, `${label} right title vs fact baseline`);
    }

    // Both label rows sit on one baseline within 1 px, or neither takes any room.
    if (!expectLabels) {
      assert.equal(m.leftLabelRow.height, 0, `${label}: a label row without a label takes no room`);
    } else if (expectRightLabel) {
      assert.ok(m.leftLabelBase && m.rightLabelBase, `${label}: both label rows must render text`);
      assertNear(m.leftLabelBase.baseline, m.rightLabelBase.baseline, 1, `${label} label baseline`);
    }

    if (m.rightLabelFactBase) {
      assertNear(m.rightLabelBase.baseline, m.rightLabelFactBase.baseline, 1, `${label} right label vs fact baseline`);
    }

    if (expectMatchingFirstTop && m.leftFirstChildTop != null && m.rightFirstChildTop != null) {
      assertNear(m.leftFirstChildTop, m.rightFirstChildTop, 1, `${label} first body card/row top`);
    }

    if (expectRightFactAlignedWithList && m.rightFactBox && m.rightListBox) {
      assertNear(m.rightFactBox.right, m.rightListBox.right, 1, `${label} right fact vs list right edge`);
    }
  }
}

/** One group of split-view checks: its own server and browser, and no console or page error at the end. */
function splitViewTest(name, run) {
  browserTest(`split view: ${name}`, { timeout: 120_000 }, async (_t, tracker) => {
    const server = await startStaticUiServer();
    const browser = await launchBrowser();

    const consoleErrors = [];
    const pageErrors = [];

    try {
      await run({ server, browser, tracker, consoleErrors, pageErrors });
      assert.deepEqual(consoleErrors, [], `Unexpected console errors: ${consoleErrors.join('\n')}`);
      assert.deepEqual(pageErrors, [], `Unexpected page errors: ${pageErrors.join('\n')}`);
    } finally {
      await browser.close();
      await server.stop();
    }
  });
}

/** The same for one page at 1440x900. */
function edgeCaseTest(name, run) {
  splitViewTest(`${name} at 1440x900`, async ({ server, browser, tracker, consoleErrors, pageErrors }) => {
    const edgeCtx = await browser.newContext({ viewport: { width: 1440, height: 900 }, colorScheme: 'dark' });
    const edgePage = tracker.attach(await edgeCtx.newPage(), {
      label: 'edge',
      collectConsole: consoleErrors,
      collectPage: pageErrors,
    });
    await run({ server, tracker, edgePage });
    await edgeCtx.close();
  });
}

// ── 1. All five tabs across 1100x720, 1440x900, and 1920x1080 ──────────────────────────────────
const TABS = [
  {
    name: 'machines',
    // Long enough for the filter, so that every row of the grid is filled.
    url: '/?mock=longlist#/machines',
    ready: async (page) => {
      await page.locator('.split-left a.machine', { hasText: 'tower' }).waitFor();
      await page.locator('.split-right h2.pane-title', { hasText: 'tower' }).waitFor();
      await page.locator('.split-right .ov-line').first().waitFor();
      // Each section label counts its machines; the legend names the figures once for every row.
      assert.equal(await page.locator('.split-left .split-label-text').innerText(), '15 on');
      assert.equal(await page.locator('.split-left .split-label-fact').innerText(), 'Processor, memory, storage');
      assert.equal(await page.locator('.split-left h2.label').innerText(), '2 off');
      assert.equal(await page.locator('.split-left .machine-figures').count(), 15, 'every machine that is on has its figures');
    },
    expectRightFactAlignedWithList: false,
    // The machine's state is in its title, so its Overview starts at the label row.
    expectMatchingFirstTop: false,
    expectRightLabel: false,
  },
  {
    name: 'files',
    url: '/?mock#/files',
    ready: async (page) => {
      await page.locator('.split-left .pane-title', { hasText: 'Files' }).waitFor();
      await page.locator('.split-right .pane-title', { hasText: 'Home' }).waitFor();
      await page.locator('.split-right .split-fact', { hasText: /items/ }).waitFor();
      await page.locator('.split-right .split-body .list .row').first().waitFor();
      assert.equal(await page.locator('.split-left .label').first().innerText(), 'Pinned');
    },
    expectRightFactAlignedWithList: true,
  },
  {
    name: 'activity',
    url: '/?mock#/activity/tower/j-backup-1',
    ready: async (page) => {
      await page.locator('.split-left .pane-title', { hasText: 'Activity' }).waitFor();
      await page.locator('.split-right .pane-title', { hasText: 'Photo backup' }).waitFor();
      await page.locator('.split-right .split-body .list').first().waitFor();
      assert.equal(await page.locator('.split-left .split-label-text').innerText(), 'Running now');
      assert.equal(await page.locator('.split-left .split-label-fact').innerText(), '2');
    },
    expectRightFactAlignedWithList: false,
    // The machine stands beside the title, so nothing is above the content.
    expectMatchingFirstTop: false,
    expectRightLabel: false,
    detailFromTop: true,
  },
  {
    name: 'settings',
    url: '/?mock#/settings/device',
    ready: async (page) => {
      await page.locator('.split-left .pane-title', { hasText: 'Settings' }).waitFor();
      await page.locator('.split-right .pane-title', { hasText: 'Connections' }).waitFor();
      await page.locator('.split-right .split-body .list').first().waitFor();
      assert.equal(await page.locator('.split-left .split-label-text').count(), 0);
      assert.equal(await page.locator('.split-left .split-label-fact').count(), 0);
    },
    expectRightFactAlignedWithList: false,
    expectLabels: false,
    // The pane opens with a section heading, the index with its first row.
    expectMatchingFirstTop: false,
  },
  {
    name: 'tools',
    url: '/?mock=tech#/actions/all',
    ready: async (page) => {
      await page.locator('.split-left .pane-title', { hasText: 'All tools' }).waitFor();
      await page.locator('.split-right .pane-title .pane-title-text').waitFor();
      await page.locator('.split-right .split-body .list, .split-right .split-body .field').first().waitFor();
      // Total tool count sits on the All tools title, not on the first family label ("AUDIT").
      await page.locator('.split-left .split-title .split-fact', { hasText: /^\d+$/ }).waitFor();
      assert.equal(await page.locator('.split-left .split-label-fact').count(), 0);
    },
    expectRightFactAlignedWithList: false,
    // Tools detail starts with a description paragraph before the first form card.
    expectMatchingFirstTop: false,
    expectRightLabel: false,
    detailFromTop: true,
  },
];

for (const vp of VIEWPORTS) {
  splitViewTest(
    `all five tabs align at ${vp.width}x${vp.height}`,
    async ({ server, browser, tracker, consoleErrors, pageErrors }) => {
      const ctx = await browser.newContext({ viewport: vp, colorScheme: 'dark' });
      const page = tracker.attach(await ctx.newPage(), {
        label: `${vp.width}x${vp.height}`,
        collectConsole: consoleErrors,
        collectPage: pageErrors,
      });

      for (const tab of TABS) {
        tracker.setStep(`split view ${tab.name} @ ${vp.width}x${vp.height}`);
        await page.goto(`${server.url}${tab.url}`, { waitUntil: 'domcontentloaded' });
        await tab.ready(page);
        await waitForLayoutSettled(page, 2);

        const metrics = await measureSplitGeometry(page);
        assertSplitAligned(metrics, `${tab.name} @ ${vp.width}x${vp.height}`, {
          expectRightContent: true,
          expectMatchingFirstTop: tab.expectMatchingFirstTop !== false,
          expectRightFactAlignedWithList: tab.expectRightFactAlignedWithList,
          expectRightLabel: tab.expectRightLabel !== false,
          expectLabels: tab.expectLabels !== false,
          detailFromTop: tab.detailFromTop,
        });

        if (tab.name === 'files' && vp.width === 1100) {
          // A shorter font ascent must not let the Up icon set the breadcrumb baseline.
          const split = page.locator('.split');
          await split.evaluate((el) => el.style.setProperty('--sans', 'Arial, sans-serif'));
          const { leftLabelBase, rightLabelBase } = await measureSplitGeometry(page);
          assertNear(leftLabelBase.baseline, rightLabelBase.baseline, 1, 'files fallback font label baseline');
          await split.evaluate((el) => el.style.removeProperty('--sans'));
        }

        if (vp.width === 1440 && vp.height === 900 && SHOTS_DIR) {
          await setTheme(page, 'dark', tracker);
          await maybeShot(page, `${tab.name}-dark`);
          await setTheme(page, 'light', tracker);
          await maybeShot(page, `${tab.name}-light`);
          await setTheme(page, 'dark', tracker);
        }
      }

      await ctx.close();
    },
  );
}

// ── 2. Breakpoint edges: 819px (phone) vs 820px (split) ────────────────────────────────────────
splitViewTest(
  'the breakpoint lies between 819px and 820px',
  async ({ server, browser, tracker }) => {
    for (const routeHash of ['#/files', '#/machines']) {
      tracker.setStep(`breakpoint 819px ${routeHash}`);
      const phoneCtx = await browser.newContext({ viewport: { width: 819, height: 720 }, colorScheme: 'dark' });
      const phonePage = tracker.attach(await phoneCtx.newPage(), { label: `819px ${routeHash}` });
      await phonePage.goto(`${server.url}/?mock${routeHash}`, { waitUntil: 'domcontentloaded' });
      await tracker.waitForLocator(phonePage.locator('header.top h1'), `819px ${routeHash} header`);
      assert.equal(await phonePage.locator('.split').count(), 0, `819px ${routeHash}: must stay in phone layout`);
      const navBoxPhone = await phonePage.locator('nav.nav').boundingBox();
      assert.ok(navBoxPhone && navBoxPhone.y > 600 && navBoxPhone.width > 700, `819px ${routeHash}: bottom nav expected`);
      await phoneCtx.close();

      tracker.setStep(`breakpoint 820px ${routeHash}`);
      const splitCtx = await browser.newContext({ viewport: { width: 820, height: 720 }, colorScheme: 'dark' });
      const splitPage = tracker.attach(await splitCtx.newPage(), { label: `820px ${routeHash}` });
      await splitPage.goto(`${server.url}/?mock${routeHash}`, { waitUntil: 'domcontentloaded' });
      await tracker.waitForLocator(splitPage.locator('.split'), `820px ${routeHash} split container`);
      assert.equal(await splitPage.locator('header.top').count(), 0, `820px ${routeHash}: header.top must disappear in split layout`);
      const navBoxSplit = await splitPage.locator('nav.nav').boundingBox();
      assert.ok(navBoxSplit && navBoxSplit.width <= 90 && navBoxSplit.height >= 700, `820px ${routeHash}: left rail expected`);
      await splitCtx.close();
    }
  },
);

// ── 3. Edge cases at 1440x900: long names, empty right pane, dual scrolling ────────────────────
// 3a. Files with a long folder name and a long machine name.
edgeCaseTest(
  'long names truncate and stay aligned',
  async ({ server, tracker, edgePage }) => {
    tracker.setStep('files long names @ 1440x900');
    const longHref = routeHref({
      section: 'files',
      view: 'folder',
      machine: LONG_MACHINE_NAME,
      path: `/home/me/${LONG_FOLDER_NAME}`,
    });
    await edgePage.goto(`${server.url}/?mock=longnames${longHref}`, {
      waitUntil: 'domcontentloaded',
    });
    await tracker.waitForLocator(edgePage.locator('.split-right .pane-title', { hasText: LONG_FOLDER_NAME }), 'long folder title');
    await tracker.waitForLocator(edgePage.locator('.split-right .split-fact', { hasText: '6 items' }), 'long folder item count');
    await tracker.waitForLocator(edgePage.locator('.split-right .split-body .list .row').first(), 'long folder first row');
    await waitForLayoutSettled(edgePage, 2);
    const longMetrics = await measureSplitGeometry(edgePage);
    assertSplitAligned(longMetrics, 'files long names @ 1440x900', {
      expectRightContent: true,
      expectMatchingFirstTop: true,
      expectRightFactAlignedWithList: true,
    });
    // The name just fits at this width, so narrow the window until it cannot.
    await edgePage.setViewportSize({ width: 1100, height: 900 });
    await waitForLayoutSettled(edgePage, 2);
    const longTitleTruncated = await edgePage.evaluate(() => {
      const el = document.querySelector('.split-right .pane-title-text');
      const fact = document.querySelector('.split-right .split-fact');
      const lines = [...el.querySelectorAll('.fn-line')];
      return {
        drawn: lines.map((line) => line.textContent),
        over: Math.max(...lines.map((line) => line.scrollWidth - line.clientWidth)),
        titleRight: el.getBoundingClientRect().right,
        factLeft: fact.getBoundingClientRect().left,
      };
    });
    assert.ok(
      longTitleTruncated.drawn.length === 1 && /^2026.*….*release$/.test(longTitleTruncated.drawn[0]) && longTitleTruncated.over <= 0,
      `A long folder title keeps to one line and keeps its end: ${JSON.stringify(longTitleTruncated)}`,
    );
    assert.ok(
      longTitleTruncated.titleRight <= longTitleTruncated.factLeft + 0.5,
      `Long folder title must not collide with item count: ${JSON.stringify(longTitleTruncated)}`,
    );
    await maybeShot(edgePage, 'files-long-names');
  },
);

// 3b. Files with an empty right pane.
edgeCaseTest(
  'an empty right pane stays aligned',
  async ({ server, tracker, edgePage }) => {
    tracker.setStep('files empty right @ 1440x900');
    await edgePage.goto(`${server.url}/?mock=emptyright#/files`, { waitUntil: 'domcontentloaded' });
    await tracker.waitForLocator(
      edgePage.locator('.split-right .split-empty', { hasText: 'Choose a place on the left.' }),
      'files empty right message',
    );
    await waitForLayoutSettled(edgePage, 2);
    const emptyMetrics = await measureSplitGeometry(edgePage);
    assertSplitAligned(emptyMetrics, 'files empty right @ 1440x900', {
      expectRightContent: false,
    });
    assert.ok(emptyMetrics.rightEmptyBox, 'empty right pane sentence must be visible');
    const bodyMidX = emptyMetrics.rightBody.left + emptyMetrics.rightBody.clientWidth / 2;
    const emptyMidX = emptyMetrics.rightEmptyBox.left + emptyMetrics.rightEmptyBox.width / 2;
    assertNear(emptyMidX, bodyMidX, 24, 'empty right pane sentence horizontally centred');
    await maybeShot(edgePage, 'files-empty-right');

    // Nothing has run, so there is nothing to choose either: the list says it alone.
    tracker.setStep('activity empty right @ 1440x900');
    await edgePage.goto(`${server.url}/?mock=empty#/activity`, { waitUntil: 'domcontentloaded' });
    await tracker.waitForLocator(
      edgePage.locator('.split-left .empty', { hasText: 'Nothing has run yet' }),
      'activity empty list message',
    );
    assert.equal(await edgePage.locator('.split-right').innerText(), '');
    assert.equal(await edgePage.getByLabel('Filter activity').count(), 0);
    await waitForLayoutSettled(edgePage, 2);
    const actEmptyMetrics = await measureSplitGeometry(edgePage);
    assertSplitAligned(actEmptyMetrics, 'activity empty right @ 1440x900', {
      expectRightContent: false,
      expectRightLabel: false,
      detailFromTop: true,
    });
  },
);

// 3b-ii. Files when nothing is pinned or synced (?mock=old): MACHINES is first.
edgeCaseTest(
  'MACHINES comes first when nothing is pinned',
  async ({ server, tracker, edgePage }) => {
    tracker.setStep('files machines-first @ 1440x900');
    await edgePage.goto(`${server.url}/?mock=old#/files`, { waitUntil: 'domcontentloaded' });
    await tracker.waitForLocator(edgePage.locator('.split-left .files-home .label', { hasText: /^\s*Machines/i }).first(), 'MACHINES label');
    await tracker.waitForLocator(edgePage.locator('.split-right .pane-title', { hasText: 'Home' }), 'Home pane title');
    await waitForLayoutSettled(edgePage, 2);
    const oldFilesMetrics = await measureSplitGeometry(edgePage);
    assertSplitAligned(oldFilesMetrics, 'files machines-first @ 1440x900', {
      expectRightContent: true,
      expectMatchingFirstTop: false,
      expectRightFactAlignedWithList: false,
    });
  },
);

// 3c. Files with a list long enough to scroll in BOTH panes.
edgeCaseTest(
  'both panes scroll under pinned rows',
  async ({ server, tracker, edgePage }) => {
    tracker.setStep('files dual scrolling @ 1440x900');
    await edgePage.goto(`${server.url}/?mock=longlist#/files`, { waitUntil: 'domcontentloaded' });
    await tracker.waitForLocator(edgePage.locator('.split-right .split-fact', { hasText: /items/ }), 'longlist item count');
    await tracker.waitForLocator(edgePage.locator('.split-left .row', { hasText: 'node-12' }), 'node-12 left row');
    await tracker.waitForLocator(edgePage.locator('.split-right .split-body .list .row').nth(20), '21st right row');
    await waitForLayoutSettled(edgePage, 2);

    const scrollBefore = await measureSplitGeometry(edgePage);
    assert.ok(
      scrollBefore.leftBody.scrollHeight > scrollBefore.leftBody.clientHeight + 80,
      `Expected scrollable left pane (${scrollBefore.leftBody.scrollHeight} <= ${scrollBefore.leftBody.clientHeight})`,
    );
    assert.ok(
      scrollBefore.rightBody.scrollHeight > scrollBefore.rightBody.clientHeight + 80,
      `Expected scrollable right pane (${scrollBefore.rightBody.scrollHeight} <= ${scrollBefore.rightBody.clientHeight})`,
    );
    assertSplitAligned(scrollBefore, 'files both scroll (top) @ 1440x900', {
      expectRightContent: true,
      expectMatchingFirstTop: true,
      expectRightFactAlignedWithList: true,
    });
    await maybeShot(edgePage, 'files-both-scroll');

    // Scroll both bodies and verify titles, tools, and labels stay pinned and aligned.
    await edgePage.evaluate(() => {
      document.querySelector('.split-left .split-body').scrollTop = 220;
      document.querySelector('.split-right .split-body').scrollTop = 340;
    });
    await tracker.waitForFn(
      edgePage,
      () =>
        document.querySelector('.split-left .split-body')?.scrollTop >= 200 &&
        document.querySelector('.split-right .split-body')?.scrollTop >= 300,
      null,
      'dual panes scrollTop update',
    );
    await waitForLayoutSettled(edgePage, 2);
    const scrollAfter = await measureSplitGeometry(edgePage);
    assertNear(scrollAfter.leftTitleRow.top, scrollBefore.leftTitleRow.top, 0.5, 'left title pinned while scrolling');
    assertNear(scrollAfter.rightTitleRow.top, scrollBefore.rightTitleRow.top, 0.5, 'right title pinned while scrolling');
    assertNear(scrollAfter.leftToolsRow.top, scrollBefore.leftToolsRow.top, 0.5, 'left tools pinned while scrolling');
    assertNear(scrollAfter.rightToolsRow.top, scrollBefore.rightToolsRow.top, 0.5, 'right tools pinned while scrolling');
    assertNear(scrollAfter.leftLabelRow.top, scrollBefore.leftLabelRow.top, 0.5, 'left label pinned while scrolling');
    assertNear(scrollAfter.rightLabelRow.top, scrollBefore.rightLabelRow.top, 0.5, 'right label pinned while scrolling');
    assert.deepEqual(
      scrollAfter.gutterViolations,
      [],
      `Gutter violations after scrolling: ${JSON.stringify(scrollAfter.gutterViolations)}`,
    );
  },
);

// 3d. The narrowest split views with large text show every tab and the whole line over the list.
edgeCaseTest(
  'nothing is cut with large text',
  async ({ server, tracker, edgePage }) => {
    for (const width of [820, 940]) {
      tracker.setStep(`machines with large text @ ${width}`);
      await edgePage.setViewportSize({ width, height: 800 });
      await edgePage.goto(`${server.url}/?mock=multi#/machines/tower`, { waitUntil: 'domcontentloaded' });
      await tracker.waitForLocator(edgePage.locator('.tabs button', { hasText: 'Activity' }), 'tabs');
      await edgePage.evaluate(() => { document.documentElement.dataset.text = 'large'; });
      await waitForLayoutSettled(edgePage, 2);
      const cut = await edgePage.evaluate(() => {
        const sticksOut = (el, box) => el.right > box.right + 1 || el.left < box.left - 1;
        const tools = document.querySelector('.split-right .split-tools').getBoundingClientRect();
        const label = document.querySelector('.split-left .split-label');
        return {
          tabs: [...document.querySelectorAll('.tabs button')]
            .filter((tab) => sticksOut(tab.getBoundingClientRect(), tools))
            .map((tab) => tab.textContent.trim()),
          label: [label, ...label.querySelectorAll('*')]
            .filter((el) => el.scrollWidth > el.clientWidth + 1 && getComputedStyle(el).display !== 'inline')
            .map((el) => el.textContent.trim()),
        };
      });
      assert.deepEqual(cut, { tabs: [], label: [] }, `cut @ ${width}`);
    }

    tracker.setStep('long machine name @ 820');
    await edgePage.setViewportSize({ width: 820, height: 800 });
    await edgePage.goto(`${server.url}/?mock=longnames#/machines/${LONG_MACHINE_NAME}`, { waitUntil: 'domcontentloaded' });
    await edgePage.locator('.pane-title .machine-state').waitFor();
    const beside = await edgePage.evaluate(() => {
      const box = (sel) => document.querySelector(`.split-right .pane-title ${sel}`).getBoundingClientRect();
      return box('.dot').right < box('.pane-title-text').left && box('.dot').top < box('.pane-title-text').bottom;
    });
    assert.ok(beside, 'the dot stands beside the name, also when the state goes below it');

    tracker.setStep('title beside the back button @ 390');
    await edgePage.setViewportSize({ width: 390, height: 800 });
    await edgePage.goto(`${server.url}/?mock=multi#/settings`, { waitUntil: 'domcontentloaded' });
    await edgePage.locator('.top.sub h1').waitFor();
    const gap = await edgePage.evaluate(() =>
      document.querySelector('.top h1').getBoundingClientRect().left - document.querySelector('.top .back').getBoundingClientRect().right);
    assert.ok(gap >= 0, `the title starts ${-gap}px inside the back button`);
  },
);

splitViewTest('heads stand over their columns with a mouse and a finger, and the title row keeps its height', async ({ server, browser, tracker, consoleErrors, pageErrors }) => {
  for (const hasTouch of [false, true]) {
    const ctx = await browser.newContext({ viewport: { width: 1180, height: 760 }, hasTouch });
    await ctx.addInitScript(() => localStorage.setItem('legion.settings.v1', JSON.stringify({ textSize: 'large' })));
    const page = tracker.attach(await ctx.newPage(), {
      label: hasTouch ? 'finger' : 'mouse',
      collectConsole: consoleErrors,
      collectPage: pageErrors,
    });
    const edge = (selector, side) => page.locator(selector).first().evaluate((el, s) => {
      const words = document.createRange();
      words.selectNodeContents(el);
      // The words that only a screen reader gets are not where a figure ends.
      return Math.round((el.matches('.machine-figures') ? el : words).getBoundingClientRect()[s]);
    }, side);
    const titleHeight = () => page.locator('.split-right .split-title').evaluate((el) => el.getBoundingClientRect().height);

    await page.goto(`${server.url}/?mock=multi#/files/tower/~/Documents`, { waitUntil: 'domcontentloaded' });
    await page.locator('a[data-entry-path] .col-modified').first().waitFor();
    assert.equal(
      await edge('.file-heads .col-modified span', 'left'),
      await edge('a[data-entry-path] .col-modified', 'left'),
      'Modified stands over the dates',
    );
    const height = await titleHeight();

    await page.goto(`${server.url}/?mock=multi#/machines/tower/services`, { waitUntil: 'domcontentloaded' });
    await page.locator('.split-actions .btn').waitFor();
    await page.locator('.machine-figures').first().waitFor();
    assert.equal(await edge('.fleet-legend', 'right'), await edge('.machine-figures', 'right'), 'the legend ends with the figures');
    assert.equal(await titleHeight(), height, 'the power button makes its row no taller');
    await ctx.close();
  }
});

splitViewTest('a long name of a machine is whole in the lists, and moves them no more than a short one', async ({ server, browser, tracker, consoleErrors, pageErrors }) => {
  const ctx = await browser.newContext({ viewport: { width: 834, height: 1112 }, hasTouch: true });
  await ctx.addInitScript(() => localStorage.setItem('legion.settings.v1', JSON.stringify({ textSize: 'large' })));
  const page = tracker.attach(await ctx.newPage(), {
    label: 'long machine name',
    collectConsole: consoleErrors,
    collectPage: pageErrors,
  });
  const cut = (selector) =>
    page.locator(selector, { hasText: LONG_MACHINE_NAME }).first().evaluate((el) =>
      [el, ...el.querySelectorAll('*')].some((part) => part.scrollWidth > part.clientWidth + 1 && getComputedStyle(part).overflowX !== 'visible'));

  await page.goto(`${server.url}/?mock=longnames#/machines/tower`, { waitUntil: 'domcontentloaded' });
  const first = page.locator('.split-left a.machine').first();
  const heading = (name) => page.locator('.split-right h2.pane-title', { hasText: name }).locator('.fn-slot[data-fn-ready="1"]').waitFor();
  await heading('tower');
  const before = (await first.boundingBox()).y;
  assert.equal(await cut('.split-left .machine-name'), false, 'the list of machines shows the whole name');
  await page.locator('.split-left a.machine', { hasText: LONG_MACHINE_NAME }).click();
  await heading(LONG_MACHINE_NAME.slice(0, 8));
  assert.equal((await first.boundingBox()).y, before, 'the list stays where it was');

  await page.goto(`${server.url}/?mock=longnames#/files`, { waitUntil: 'domcontentloaded' });
  await page.locator('.split-left .files-home .row', { hasText: LONG_MACHINE_NAME }).first().waitFor();
  assert.equal(await cut('.split-left .files-home .row'), false, 'so does the side list of Files');
  await ctx.close();
});
