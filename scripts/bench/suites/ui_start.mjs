// Suite 6: UI start — from navigating to `legion serve` to a usable Machines screen in headless
// Chromium, on loopback and as a phone away from home sees it.
//   first visit:  empty browser cache, as after an update or on a new device
//   later visit:  a new tab in a browser that has opened the interface before

import fs from 'node:fs';
import path from 'node:path';
import { runLegionSync, startLegionServe, writeThrowawayNode } from '../lib/proc.mjs';
import { summarizeSamples } from '../lib/stats.mjs';
import { findBrowser, loadPlaywright } from './ui_browser.mjs';

const NODE = 'tower';
const SIZES = [
  { id: 'desktop', name: 'Desktop 1100×720', viewport: { width: 1100, height: 720 } },
  { id: 'phone', name: 'Phone 390×844', viewport: { width: 390, height: 844 } },
];
const CONDITIONS = [
  { id: 'loopback', name: 'loopback', latency: 0, mbits: 0, cpu: 1 },
  { id: 'slow', name: '40 ms latency, 4x slower processor', latency: 40, mbits: 0, cpu: 4 },
  { id: 'away', name: '40 ms latency, 20 Mbit/s, 4x slower processor', latency: 40, mbits: 20, cpu: 4 },
];

/** Notes when the name of the machine is first on the screen. */
function watchStart(name) {
  window.__shown = null;
  const look = () => {
    if (document.querySelector('main')?.textContent.includes(name)) window.__shown = performance.now();
    else requestAnimationFrame(look);
  };
  requestAnimationFrame(look);
}

async function measureVisit(context, url, { latency, mbits, cpu }) {
  const page = await context.newPage();
  try {
    const cdp = await context.newCDPSession(page);
    await cdp.send('Network.enable');
    await cdp.send('Emulation.setCPUThrottlingRate', { rate: cpu });
    await cdp.send('Network.emulateNetworkConditions', {
      offline: false,
      latency,
      downloadThroughput: mbits ? (mbits * 1e6) / 8 : -1,
      uploadThroughput: -1,
    });
    let bytes = 0;
    cdp.on('Network.loadingFinished', (e) => (bytes += e.encodedDataLength));
    await page.addInitScript(watchStart, NODE);
    await page.goto(url, { waitUntil: 'commit' });
    await page.waitForFunction(
      () =>
        window.__shown != null &&
        performance.getEntriesByType('resource').some((e) => e.name.endsWith('/v1/call')),
      null,
      { timeout: 60_000 },
    );
    const sample = await page.evaluate(() => {
      const shown = window.__shown;
      const entries = performance.getEntriesByType('resource');
      const before = entries.filter((e) => e.startTime < shown && !e.name.includes('/v1/'));
      return {
        machines_ms: shown,
        answer_ms: Math.min(...entries.filter((e) => e.name.endsWith('/v1/call')).map((e) => e.responseEnd)),
        first_paint_ms: performance.getEntriesByName('first-contentful-paint')[0]?.startTime ?? null,
        // What came out of the cache without a request has no transfer size.
        requests: 1 + before.filter((e) => e.transferSize > 0).length,
        files: 1 + before.length,
      };
    });
    return { ...sample, kib: bytes / 1024 };
  } finally {
    await page.close();
  }
}

export async function runUiStartSuite({ repoRoot, scratchRoot, variants, runsOverride }) {
  const { chromium } = await loadPlaywright(repoRoot);
  const runs = runsOverride || 9;
  const nodes = new Map();
  const rows = [];
  try {
    for (const v of variants) {
      const root = path.join(scratchRoot, 'nodes-ui-start', v.id);
      fs.rmSync(root, { recursive: true, force: true });
      const legionHome = path.join(root, 'legion');
      const userHome = path.join(root, 'user');
      writeThrowawayNode({ legionHome, userHome, name: NODE });
      const { token } = JSON.parse(
        runLegionSync(v.bin, ['token.add', 'name=ui', 'principal=operator', '--json'], legionHome, userHome),
      );
      nodes.set(v.id, { root, token, server: await startLegionServe(v.bin, legionHome, userHome) });
    }

    for (const size of SIZES) {
      // Every variant has one browser profile of its own, so its cache holds only its files.
      const contexts = new Map();
      try {
        for (const v of variants) {
          const node = nodes.get(v.id);
          const context = await chromium.launchPersistentContext(path.join(node.root, `profile-${size.id}`), {
            executablePath: findBrowser(),
            headless: true,
            viewport: size.viewport,
            colorScheme: 'dark',
          });
          contexts.set(v.id, context);
          // Store the token, a first list of machines, and what the browser compiles ahead.
          for (let i = 0; i < 3; i += 1) {
            const page = await context.newPage();
            await page.goto(i ? node.server.url : `${node.server.url}/#token=${encodeURIComponent(node.token)}`);
            await page.locator('main', { hasText: NODE }).first().waitFor({ timeout: 30_000 });
            await page.waitForTimeout(1500);
            await page.close();
          }
        }

        for (const condition of CONDITIONS) {
          for (const first of [true, false]) {
            console.error(
              `[bench:ui-start] ${size.name}, ${condition.name}, ${first ? 'first' : 'later'} visit (${runs} runs x ${variants.length} variant(s))...`,
            );
            const samples = new Map(variants.map((v) => [v.id, []]));
            for (let iter = 0; iter < runs; iter += 1) {
              for (const v of iter % 2 === 0 ? variants : [...variants].reverse()) {
                const context = contexts.get(v.id);
                if (first) {
                  const page = await context.newPage();
                  const cdp = await context.newCDPSession(page);
                  await cdp.send('Network.clearBrowserCache');
                  await page.close();
                }
                samples.get(v.id).push(await measureVisit(context, nodes.get(v.id).server.url, condition));
              }
            }
            const row = {
              id: `ui-start-${size.id}-${condition.id}-${first ? 'first' : 'later'}`,
              name: `${size.name} — ${condition.name}, ${first ? 'first' : 'later'} visit`,
              highlight: true,
            };
            for (const v of variants) row[v.slot] = summarizeSamples(samples.get(v.id));
            rows.push(row);
          }
        }
      } finally {
        for (const context of contexts.values()) await context.close();
      }
    }
  } finally {
    for (const { server } of nodes.values()) await server.stop();
  }

  return {
    id: 'ui-start',
    title: 'Web UI start (`legion serve` + headless Chromium)',
    description: 'From navigation until the Machines screen shows a machine by name.',
    columns: [
      { key: 'machines_ms', label: 'Machines shown', unit: 'ms', decimals: 0, primary: true, higherIsBetter: false },
      { key: 'first_paint_ms', label: 'First paint', unit: 'ms', decimals: 0 },
      { key: 'answer_ms', label: 'First answer', unit: 'ms', decimals: 0 },
      { key: 'requests', label: 'Requests before it', unit: '', decimals: 0 },
      { key: 'files', label: 'Files before it', unit: '', decimals: 0 },
      { key: 'kib', label: 'Received', unit: 'KiB', decimals: 0 },
    ],
    rows,
    notes: [],
  };
}
