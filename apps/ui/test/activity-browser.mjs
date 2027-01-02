// Browser tests for the activity list, the page of one job, and the shared controls they are built
// from: what runs first, buttons that ask before they stop something, rows that follow a finger,
// and output that keeps its place.

import assert from 'node:assert/strict';
import { browserTest, launchBrowser, startStaticUiServer } from './browser-helpers.mjs';

const PHONE = { viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true };
const DESK = { viewport: { width: 1180, height: 760 } };

const PAGE = `<!doctype html>
<html lang="en" data-theme="dark">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>Activity fixture</title>
  <link rel="icon" href="data:," />
  <link rel="stylesheet" href="/styles.css" />
  <link rel="stylesheet" href="/css/machines.css" />
  <link rel="stylesheet" href="/css/command.css" />
</head>
<body><div id="app"></div><script type="module" src="/__activity.js"></script></body>
</html>`;

// Mounts one real view on a small link the test can change: `fx.jobs`, `fx.logs`, `fx.fail`.
const SCRIPT = `
import { html, render, useState } from '/vendor/preact-htm.js';
import { IconSprite } from '/icons.js';
import { ActivityView } from '/views/activity.js';
import { Sheet, SwipeRow } from '/views/common.js';

const ago = (s) => new Date(Date.now() - s * 1000).toISOString();
const fx = (window.fx = {
  calls: [],
  fail: {},
  truncated: false,
  jobs: {
    tower: [
      { id: 'run', name: 'Nightly build', state: 'running', created: ago(65) },
      { id: 'bad', name: 'Unit tests', state: 'failed', created: ago(400), finished: ago(300), exit_code: 2 },
      { id: 'ok', name: 'Tidy up', state: 'succeeded', created: ago(900), finished: ago(890), exit_code: 0 },
    ],
    studio: [
      { id: 'copy', kind: 'transfer', title: 'Copying 6 files to tower', state: 'running', created: ago(20),
        progress: { bytes_done: 300e6, bytes_total: 900e6, files_done: 2, files_total: 6, rate: 10e6, current: '/home/me/Film.mkv' } },
    ],
  },
  logs: {},
});
const link = {
  async call(tool, args, { on }) {
    fx.calls.push({ tool, args, on });
    if (fx.hold) await fx.hold;
    if (fx.fail[on]) throw { code: 'unreachable', message: 'no route', machine: on };
    const list = fx.jobs[on] || [];
    const job = list.find((j) => j.id === args.id);
    if (tool === 'job.list') return { jobs: list.slice(0, args.limit).map((j) => ({ ...j })), truncated: list.length > args.limit };
    if (!job) throw { code: 'not_found', message: 'No job.', machine: on };
    if (fx.holdsOn && tool === 'job.cancel') return { id: job.id, state: 'running' };
    if (tool === 'job.cancel') { job.state = 'cancelled'; job.finished = new Date().toISOString(); return { id: job.id }; }
    if (tool === 'job.status') return { ...job, cmd: 'make all' };
    const text = fx.logs[job.id] || '';
    if (args.tail) {
      const lines = text.split('\\n');
      const content = lines.slice(-args.tail - 1).join('\\n');
      return { content, offset: text.length - content.length, next_offset: text.length, eof: true, truncated: content.length < text.length };
    }
    const content = text.slice(args.offset, args.offset + (args.limit || 65536));
    const next = args.offset + content.length;
    return { content, offset: args.offset, next_offset: next, eof: next >= text.length, truncated: next < text.length };
  },
};
const none = [];
function App() {
  const [machines, setMachines] = useState(fx.machines || [{ name: 'tower', reachable: true }, { name: 'studio', reachable: true }]);
  fx.setMachines = setMachines;
  const snapshot = { machines };
  const params = new URLSearchParams(location.search);
  const [sheet, setSheet] = useState(false);
  const [done, setDone] = useState('');
  fx.openSheet = () => setSheet(true);
  if (params.has('controls')) {
    return html\`<div class="shell"><\${IconSprite} /><main class="main">
      <\${SwipeRow} actions=\${[{ label: 'Rename', tone: 'neutral', onAction: () => setDone('renamed') }, { label: 'Delete', onAction: () => setDone('deleted') }]}>
        <button type="button" class="row" onClick=\${() => setDone('opened')}><span class="body"><span class="title">Holiday photos</span></span></button>
      <//>
      <p id="done">\${done}</p>
      \${sheet ? html\`<\${Sheet} title="Move to" onClose=\${() => setSheet(false)}><p>Choose a folder.</p><//>\` : null}
    </main></div>\`;
  }
  const route = { section: 'activity', machine: params.get('machine'), jobId: params.get('job') };
  const jobless = { section: 'activity' };
  return html\`<div class="shell"><\${IconSprite} /><main class="main">
    <\${ActivityView} route=\${route.jobId ? route : jobless} snapshot=\${snapshot} link=\${link} allowedOnMachine=\${() => null} nodeInfo=\${{ node: 'tower' }}
      deviceTransfers=\${fx.transfers || none} wide=\${innerWidth >= 820} settings=\${{ technical: params.has('tech') }} /></main></div>\`;
}
if (window.setup) window.setup(fx);
render(html\`<\${App} />\`, document.getElementById('app'));
`;

async function openFixture(t, device, query = '', setup = null) {
  const server = await startStaticUiServer({
    extraHandler(req, res) {
      const path = (req.url || '/').split('?')[0];
      const body = path === '/__activity' ? PAGE : path === '/__activity.js' ? SCRIPT : null;
      if (body === null) return false;
      res.writeHead(200, { 'Content-Type': path.endsWith('.js') ? 'text/javascript' : 'text/html; charset=utf-8' });
      res.end(body);
      return true;
    },
  });
  t.after(() => server.stop());
  const browser = await launchBrowser();
  t.after(() => browser.close());
  const context = await browser.newContext(device);
  const page = await context.newPage();
  const errors = [];
  page.on('pageerror', (e) => errors.push(e.message));
  t.after(() => assert.deepEqual(errors, []));
  if (setup) await page.addInitScript(setup);
  await page.goto(`${server.url}/__activity?${query}`);
  return page;
}

const callsOf = (page, tool) => page.evaluate((name) => window.fx.calls.filter((c) => c.tool === name), tool);

browserTest('activity shows what runs first, with its time or progress, and a word only where it matters', async (t) => {
  const page = await openFixture(t, PHONE);
  await page.getByText('Nightly build').waitFor();
  await page.getByText('Copying 6 files to tower').waitFor();
  const labels = await page.locator('.activity .label').allTextContents();
  assert.equal(labels[0], 'Running now');

  const build = page.locator('.act', { hasText: 'Nightly build' });
  const first = await build.locator('.state').textContent();
  assert.match(first.trim(), /^1:\d\d$/);
  await page.waitForFunction(
    (was) => [...document.querySelectorAll('.act')].find((r) => r.textContent.includes('Nightly build')).querySelector('.state').textContent.trim() !== was,
    first.trim(),
  );

  const copy = page.locator('.act', { hasText: 'Copying 6 files' });
  assert.equal(await copy.getByRole('progressbar').getAttribute('aria-valuenow'), '33');
  await copy.getByText('2 of 6 files').waitFor();
  await copy.getByText('1 min left').waitFor();
  // The bar runs under the whole row, below the name and the button.
  const bar = await copy.locator('.progress').boundingBox();
  const row = await copy.boundingBox();
  const button = await copy.getByRole('button', { name: 'Stop' }).boundingBox();
  assert.ok(bar.width > row.width - 40, `bar ${bar.width} of ${row.width}`);
  assert.ok(button.y + button.height <= bar.y + 2, 'the button sits above the bar');
  assert.ok(button.width >= 44 && button.height >= 44);

  assert.equal(await page.locator('.act', { hasText: 'Unit tests' }).locator('.state').textContent(), 'Failed');
  assert.equal(await page.locator('.act', { hasText: 'Tidy up' }).locator('.state').count(), 0);
});

browserTest('Stop on a row asks once, and only the second press stops it', async (t) => {
  const page = await openFixture(t, DESK);
  const build = page.locator('.act', { hasText: 'Nightly build' });
  await build.getByRole('button', { name: 'Stop' }).click();
  const sure = build.getByRole('button', { name: 'Stop Nightly build, press again' });
  await sure.waitFor();
  assert.deepEqual(await callsOf(page, 'job.cancel'), []);

  // Escape, and a press anywhere else, take it back.
  await page.keyboard.press('Escape');
  await sure.waitFor({ state: 'detached' });
  await build.getByRole('button', { name: 'Stop' }).click();
  await sure.waitFor();
  await page.getByRole('heading', { name: 'Activity' }).click();
  await sure.waitFor({ state: 'detached' });

  // A double tap is not a decision.
  await build.getByRole('button', { name: 'Stop' }).dblclick();
  assert.deepEqual(await callsOf(page, 'job.cancel'), []);
  await sure.waitFor();
  await page.waitForTimeout(320);
  await sure.click();
  await build.locator('.state', { hasText: 'Stopped' }).waitFor();
  const cancels = await callsOf(page, 'job.cancel');
  assert.deepEqual(cancels.map((c) => [c.on, c.args.id]), [['tower', 'run']]);
});

browserTest('two long commands that differ in the middle are told apart with Technical details, also when one cannot be stopped', async (t) => {
  const page = await openFixture(t, PHONE, 'tech', () => {
    window.setup = (fx) => {
      fx.holdsOn = true;
      fx.jobs.studio = [];
      fx.jobs.tower = ['2024', '2025'].map((year) => ({
        id: year,
        name: 'rsync',
        command: `rsync -a --exclude node_modules /home/me/photos/${year}/holiday /mnt/backup-a/photos`,
        state: 'running',
        created: new Date().toISOString(),
      }));
    };
  });
  for (const year of ['2024', '2025']) await page.locator('.act .title', { hasText: year }).waitFor();
  await page.getByRole('button', { name: /^Stop rsync .*2025/ }).click();
  await page.waitForTimeout(320);
  await page.getByRole('button', { name: /2025.*press again/ }).click();
  const notice = page.locator('.notice');
  await notice.getByText('It is still running.').waitFor();
  assert.match(await notice.textContent(), /Stopping rsync .*2025.* on tower did not work\./);
});

browserTest('a name stays whole lines when Stop takes more room, and two of one name are heard apart', async (t) => {
  for (const device of [PHONE, { ...PHONE, viewport: { width: 320, height: 568 } }]) {
    const page = await openFixture(t, device, '', () => {
      window.setup = (fx) => {
        fx.jobs.tower = [...Array(8).keys()].map((i) => ({ id: `n${i}`, name: `${i} holidays copied from the camera to our backups`.slice(0, 41 + i), state: 'running', created: '2026-01-02T03:04:05Z' }));
        const make = (s) => ({ id: `m${s}`, name: 'make', command: `make ${s}`, state: 'running', created: `2026-01-02T03:04:0${s}Z` });
        fx.jobs.tower.push(make(5), make(7));
        // Started on both machines at once.
        fx.jobs.studio = [make(5)];
      };
    });
    await page.locator('.act .fn-slot[data-fn-ready="1"]').nth(5).waitFor();
    for (let i = 0; i < 8; i += 1) {
      const row = page.locator(`.act:has(a[aria-label^="${i} "])`);
      await row.getByRole('button', { name: /^Stop/ }).click();
      await row.locator('.btn.confirm').waitFor();
      await page.waitForTimeout(100);
      const over = await row.locator('.fn-line').evaluateAll((lines) => lines.map((el) => el.scrollWidth - el.clientWidth));
      assert.ok(over.every((px) => px <= 0), `cut by ${over} px`);
      await page.keyboard.press('Escape');
    }
    const heard = await page.locator('.act', { hasText: 'make' }).evaluateAll((rows) =>
      rows.flatMap((el) => [...el.querySelectorAll('[aria-label]')].map((e) => e.getAttribute('aria-label'))));
    assert.equal(heard.length, 6);
    assert.equal(new Set(heard).size, 6, heard.join(' | '));
    for (const words of heard) assert.match(words, /make, started .*04:0[57]/);
    assert.ok(!(await page.locator('.act a[aria-label^="1 "]').getAttribute('aria-label')).includes('started'));
  }
});

browserTest('a very long name over a task keeps its end, and is heard whole', async (t) => {
  const page = await openFixture(t, { viewport: { width: 844, height: 390 } }, '', () => {
    window.setup = (fx) => {
      fx.jobs = { tower: [{ id: 'long', name: `Copy ${'every holiday photo and '.repeat(8)}report at home`, state: 'running', created: new Date().toISOString() }] };
    };
  });
  const title = page.locator('.split-right .pane-title-text');
  await title.locator('.fn-line').nth(1).waitFor();
  assert.match((await title.locator('.fn-line').allTextContents()).join(''), /^Copy every.*….*report at home$/);
  await page.getByRole('heading', { name: /^Copy (every holiday photo and ){8}report at home/ }).waitFor();
  const box = await title.boundingBox();
  const where = await page.locator('.split-right .machine-state').boundingBox();
  assert.ok(box.height < 70 && where.y >= box.y + box.height - 1, 'two lines, with the machine below');
});

browserTest('what this device does is there before a machine answers, and a long wait says for which', async (t) => {
  const page = await openFixture(t, PHONE, '', () => {
    window.setup = (fx) => {
      fx.hold = new Promise((done) => (fx.letGo = done));
      fx.transfers = [{ id: 'd1', direction: 'download', machine: 'tower', name: 'Film.mkv', state: 'running', bytes_done: 1e6, bytes_total: 4e6 }];
    };
  });
  await page.getByText('Downloading Film.mkv').waitFor();
  await page.getByText('Waiting for studio and tower…').waitFor({ timeout: 9000 });
  await page.evaluate(() => window.fx.letGo());
  await page.getByText('Nightly build').waitFor();
  assert.equal(await page.getByText(/^Waiting for/).count(), 0);
  await page.getByText('Downloading Film.mkv').waitFor();
});

browserTest('that nothing ran is not said while a machine is still looked for', async (t) => {
  const page = await openFixture(t, PHONE, '', () => {
    window.setup = (fx) => {
      fx.jobs = { tower: [], studio: [] };
      fx.machines = [{ name: 'tower', reachable: true }, { name: 'studio', reachable: false, asking: true }];
    };
  });
  await page.getByText('Loading activity').waitFor();
  await page.waitForTimeout(400);
  assert.equal(await page.getByText('Nothing has run yet').count(), 0);
  await page.evaluate(() => window.fx.setMachines([{ name: 'tower', reachable: true }, { name: 'studio', reachable: false }]));
  await page.getByText('Nothing has run yet').waitFor();
});

browserTest('a machine that does not answer is named, and the rest of the list stays', async (t) => {
  const page = await openFixture(t, PHONE, '', () => {
    window.setup = (fx) => {
      fx.fail.studio = true;
    };
  });
  await page.getByText('Nightly build').waitFor();
  await page.getByText('Could not read studio, so this may be out of date.').waitFor();
  assert.equal(await page.locator('.notice').count(), 0);

  const all = await openFixture(t, PHONE, '', () => {
    window.setup = (fx) => {
      fx.fail.studio = true;
      fx.fail.tower = true;
    };
  });
  await all.getByText(/Can't reach (tower|studio) right now\./).waitFor();
  await all.evaluate(() => {
    window.fx.fail = {};
  });
  await all.getByRole('button', { name: 'Try again' }).click();
  await all.getByText('Nightly build').waitFor();
  assert.equal(await all.locator('.notice').count(), 0);
});

browserTest('what a machine said stays when it goes off, and it is not asked then', async (t) => {
  const page = await openFixture(t, PHONE);
  await page.getByText('Nightly build').waitFor();
  await page.locator('.act', { hasText: 'Copying 6 files' }).waitFor();
  await page.evaluate(() => {
    window.fx.calls = [];
    window.fx.setMachines([{ name: 'tower', reachable: true }, { name: 'studio', reachable: false }]);
  });
  await page.getByText('studio is off, so this may be out of date.').waitFor();
  const row = page.locator('.act', { hasText: 'Copying 6 files' });
  await row.getByText('Was running, started').waitFor();
  assert.equal(await row.getByRole('button').count(), 0);
  await page.waitForTimeout(1500);
  assert.ok((await callsOf(page, 'job.list')).every((c) => c.on !== 'studio'));
});

browserTest('older activity comes on request, and a long list can be filtered', async (t) => {
  const page = await openFixture(t, PHONE, '', () => {
    window.setup = (fx) => {
      fx.jobs.tower = Array.from({ length: 120 }, (_, i) => {
        const at = new Date(Date.now() - i * 3_600_000).toISOString();
        return { id: `j${i}`, name: `Step ${i}`, state: 'succeeded', created: at, finished: at };
      });
    };
  });
  await page.getByText('Step 49', { exact: true }).waitFor();
  assert.equal(await page.getByText('Step 50', { exact: true }).count(), 0);
  await page.getByRole('button', { name: 'Show older' }).click();
  await page.getByText('Step 119', { exact: true }).waitFor();
  assert.equal(await page.getByRole('button', { name: 'Show older' }).count(), 0);

  await page.getByLabel('Filter activity').fill('step 11');
  await page.waitForFunction(() => document.querySelectorAll('.act').length === 11);
  await page.getByLabel('Filter activity').fill('no such thing');
  await page.getByText('Nothing found.').waitFor();
});

browserTest('a job shows its newest output first, earlier output on request, and follows what comes', async (t) => {
  const page = await openFixture(t, PHONE, 'machine=tower&job=run', () => {
    window.setup = (fx) => {
      fx.logs.run = Array.from({ length: 3000 }, (_, i) => `line ${i + 1} ${'x'.repeat(30)}`).join('\n') + '\n';
    };
  });
  const out = page.locator('pre.out');
  await page.waitForFunction(() => document.querySelector('pre.out')?.textContent.includes('line 3000'));
  assert.ok(!(await out.textContent()).includes('line 1 '));
  const atEnd = () => out.evaluate((el) => el.scrollHeight - el.scrollTop - el.clientHeight < 2);
  assert.ok(await atEnd(), 'it opens at the newest line');

  await page.evaluate(() => {
    window.fx.logs.run += 'and one more\n10%\r100%\n\u001b[32mdone\u001b[0m\n';
  });
  await page.waitForFunction(() => document.querySelector('pre.out').textContent.endsWith('and one more\n100%\ndone'));
  assert.ok(await atEnd(), 'it follows new lines');

  // The line being read stays where it is when earlier ones come in above it.
  await out.evaluate((el) => {
    el.scrollTop = 0;
  });
  await page.waitForTimeout(50);
  const height = await out.evaluate((el) => el.scrollHeight);
  await page.getByRole('button', { name: 'Show earlier' }).click();
  await page.waitForFunction(() => document.querySelector('pre.out').textContent.includes('line 1200 '));
  const text = await out.textContent();
  const numbers = [...text.matchAll(/^line (\d+) /gm)].map((m) => Number(m[1]));
  assert.deepEqual(numbers, Array.from({ length: numbers.length }, (_, i) => 3000 - numbers.length + 1 + i), 'no line twice or missing');

  assert.ok(await out.evaluate((el, was) => Math.abs(el.scrollTop - (el.scrollHeight - was)) < 2, height));

  // Reading further up is not disturbed by what arrives.
  await out.evaluate((el) => {
    el.scrollTop = 100;
  });
  await page.waitForTimeout(100);
  await page.evaluate(() => {
    window.fx.logs.run += 'late line\n';
  });
  await page.waitForFunction(() => document.querySelector('pre.out').textContent.endsWith('late line'));
  assert.equal(await out.evaluate((el) => el.scrollTop), 100);

  await page.getByRole('button', { name: /^Stop/ }).click();
  await page.locator('.job-head .state', { hasText: 'Stopped' }).waitFor();
});

browserTest('output can be copied where the browser gives no clipboard', async (t) => {
  const page = await openFixture(t, DESK, 'machine=tower&job=bad', () => {
    Object.defineProperty(navigator, 'clipboard', { value: undefined });
    document.addEventListener('copy', () => {
      window.copied = document.activeElement.value;
    });
    window.setup = (fx) => {
      fx.logs.bad = 'one\ntwo\n';
    };
  });
  const copy = page.getByRole('button', { name: 'Copy output' });
  await copy.click();
  await page.getByRole('button', { name: 'Copied' }).waitFor();
  assert.equal(await page.evaluate(() => window.copied), 'one\ntwo');
  assert.equal(await page.locator('textarea').count(), 0);
  await copy.waitFor();
});

browserTest('a job that failed says why, and one that is gone says so', async (t) => {
  const page = await openFixture(t, PHONE, 'machine=tower&job=bad', () => {
    window.setup = (fx) => {
      fx.jobs.tower[1].detail = 'The disk was full.';
    };
  });
  await page.locator('.job-head .state', { hasText: 'Failed' }).waitFor();
  await page.locator('.notice', { hasText: 'The disk was full.' }).waitFor();
  await page.getByText('It printed nothing.').waitFor();

  const gone = await openFixture(t, PHONE, 'machine=tower&job=nope');
  await gone.getByText('This is no longer in the history').waitFor();
});

browserTest('a swiped row follows the finger and rests open or closed', async (t) => {
  const page = await openFixture(t, DESK, 'controls');
  const row = page.locator('.swipe-row');
  const box = await row.boundingBox();
  const shift = () => page.locator('.swipe-row > .row').evaluate((el) => el.getBoundingClientRect().left);
  const rest = await shift();
  const y = box.y + box.height / 2;
  const from = box.x + box.width - 200;

  await page.mouse.move(from, y);
  await page.mouse.down();
  await page.mouse.move(from - 30, y);
  await page.mouse.move(from - 60, y);
  assert.equal(Math.round((await shift()) - rest), -60);
  await page.mouse.up();
  await page.getByRole('button', { name: 'Delete' }).waitFor();
  await page.waitForTimeout(300);
  const actions = await page.locator('.swipe-actions').boundingBox();
  assert.equal(Math.round((await shift()) - rest), -Math.round(actions.width));
  assert.equal(Math.round(actions.x + actions.width), Math.round(box.x + box.width));
  assert.equal(await page.locator('#done').textContent(), '', 'the swipe is not a press');

  await page.getByRole('button', { name: 'Rename' }).click();
  assert.equal(await page.locator('#done').textContent(), 'renamed');
  await page.waitForTimeout(300);
  assert.equal(Math.round(await shift()), Math.round(rest));

  // A short pull springs back, and a press still opens the row.
  await page.mouse.move(from, y);
  await page.mouse.down();
  await page.mouse.move(from - 14, y);
  await page.mouse.up();
  await page.waitForTimeout(300);
  assert.equal(Math.round(await shift()), Math.round(rest));
  await page.getByRole('button', { name: 'Holiday photos' }).click();
  assert.equal(await page.locator('#done').textContent(), 'opened');
});

browserTest('a sheet can be pulled down by its handle, and springs back from a short pull', async (t) => {
  const page = await openFixture(t, PHONE, 'controls');
  await page.waitForFunction(() => window.fx?.openSheet);
  await page.evaluate(() => window.fx.openSheet());
  const sheet = page.getByRole('dialog', { name: 'Move to' });
  await sheet.waitFor();
  await page.waitForTimeout(300);
  const top = async () => (await sheet.boundingBox()).y;
  const rest = await top();
  const pull = async (by) => {
    await page.mouse.move(195, rest + 12);
    await page.mouse.down();
    await page.mouse.move(195, rest + 12 + by / 2);
    await page.mouse.move(195, rest + 12 + by);
  };
  await pull(20);
  assert.equal(Math.round((await top()) - rest), 20);
  await page.waitForTimeout(200);
  await page.mouse.up();
  await page.waitForTimeout(300);
  assert.equal(Math.round(await top()), Math.round(rest));

  await pull(140);
  await page.mouse.up();
  await sheet.waitFor({ state: 'detached' });
});
