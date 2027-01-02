import assert from 'node:assert/strict';
import { browserTest, launchBrowser, startStaticUiServer, waitForLayoutSettled } from './browser-helpers.mjs';

browserTest('Text reader: scroll, resize, scrub, resume and wrap at phone and desktop widths', async (_t, tracker) => {
  const server = await startStaticUiServer();
  const browser = await launchBrowser();
  try {
    const page = tracker.attach(await browser.newPage({ viewport: { width: 390, height: 844 }, hasTouch: true }));
    await page.goto(server.url + '/?mock#/files/tower//home/me/Documents');
    const open = () => page.locator('.list a.row', { hasText: 'long-log.txt' }).click();
    const scroll = page.getByRole('region', { name: 'File contents' });
    const slider = page.getByRole('slider', { name: 'Reading position' });
    const text = page.locator('pre.viewer-text');
    await open();
    await scroll.waitFor();
    await page.keyboard.press('PageDown');
    assert.ok(await scroll.evaluate((el) => el.scrollTop > 0));
    const box = await slider.boundingBox();
    await page.touchscreen.tap(box.x + box.width / 2, box.y + box.height / 2);
    await page.getByText('50%', { exact: true }).waitFor();
    // Size and wrapping sit behind one button, out of the way of the text.
    assert.equal(await page.getByRole('button', { name: 'Increase text size' }).count(), 0);
    await page.getByRole('button', { name: 'Text settings' }).tap();
    await page.getByRole('button', { name: 'Increase text size' }).tap();
    assert.equal(await text.evaluate((el) => getComputedStyle(el).fontSize), '18px');
    await page.getByRole('button', { name: 'Wrap lines' }).tap();
    assert.ok(await scroll.evaluate((el) => el.scrollWidth > el.clientWidth));
    await page.setViewportSize({ width: 1100, height: 720 });
    await waitForLayoutSettled(page);
    const progress = await slider.inputValue();
    assert.ok(Math.abs(Number(progress) - 50) <= 1);
    await page.getByRole('button', { name: 'Close', exact: true }).click();
    await open();
    await scroll.waitFor();
    assert.equal(await slider.inputValue(), progress);
    assert.equal(await text.evaluate((el) => getComputedStyle(el).fontSize), '18px');
    // Also from Recent, before the machine has said how the file is now.
    await page.addInitScript(() => {
      window.__LEGION_MOCK_CALL_GATE__ = ({ tool }) => (tool === 'fs.stat' ? new Promise(() => {}) : null);
    });
    await page.goto(server.url + '/?mock&again#/files/@recent');
    await open();
    await scroll.waitFor();
    assert.equal(await slider.inputValue(), progress);
    await scroll.focus();
    await page.keyboard.press('End');
    await page.getByText('100%', { exact: true }).waitFor();
    assert.match(await text.textContent(), /#2600/);
    await page.keyboard.press('Home');
    await page.getByText('0%', { exact: true }).waitFor();
    assert.match(await text.textContent(), /#0001/);
    await slider.focus();
    await page.keyboard.press('Escape');
    await scroll.waitFor({ state: 'detached' });
  } finally {
    await browser.close();
    await server.stop();
  }
});

browserTest('Text reader: bounded paging, failed reads and retry without losing the visible text', async (_t, tracker) => {
  const server = await startStaticUiServer();
  const browser = await launchBrowser();
  try {
    const page = tracker.attach(await browser.newPage({ viewport: { width: 390, height: 844 } }));
    await page.goto(server.url + '/?mock');
    await page.evaluate(async () => {
      const { h, render } = await import('/vendor/preact-htm.js');
      const { FilesViewer } = await import('/views/files-viewer.js');
      const mount = document.body.appendChild(document.createElement('div'));
      const content = Array.from({ length: 24000 }, (_, i) => String(i).padStart(6, '0') + ' Output from tower.\n').join('');
      window.reads = [];
      const link = {
        async call(name, { offset, length }) {
          if (name !== 'fs.read') throw new Error(name);
          window.reads.push(offset);
          if (window.reads.length === 2) throw new Error('Try again.');
          const part = content.slice(offset, offset + length);
          return { offset, length: part.length, size: content.length, content: part, eof: offset + part.length >= content.length };
        },
      };
      render(h(FilesViewer, { path: '/home/me/test.log', machine: 'tower', caps: { hasRead: true }, link }), mount);
    });
    const scroller = page.locator('.reader-scroll');
    const scrollNearEnd = async () => {
      await scroller.evaluate((el) => { el.scrollTop = el.scrollHeight - 2 * el.clientHeight; });
      await waitForLayoutSettled(page);
      await page.keyboard.press('PageDown');
    };
    const more = page.getByRole('button', { name: 'Load more' });
    const text = page.locator('pre.viewer-text');
    const first = await text.textContent();
    await scrollNearEnd();
    await page.locator('.reader-error').waitFor();
    assert.equal(await text.textContent(), first);
    await more.click();
    await page.locator('pre [data-offset="131072"]').waitFor();
    const two = await text.textContent();
    assert.ok(two.startsWith(first));
    await scrollNearEnd();
    await page.locator('pre [data-offset="262144"]').waitFor();
    assert.equal((await text.textContent()).length, two.length);
    assert.deepEqual(await page.evaluate(() => window.reads), [0, 0, 0, 131072]);
    const oldEnd = await scroller.evaluate((el) => {
      const node = el.querySelector('pre span:last-child').firstChild;
      const range = document.createRange();
      range.setStart(node, 0);
      return range.getBoundingClientRect().top - el.getBoundingClientRect().bottom;
    });
    assert.ok(Math.abs(oldEnd) < 160, 'previous end must stay near the screen edge after a page rolls off');
    assert.equal(await page.locator('pre [data-offset="0"]').count(), 0);
    await page.getByRole('button', { name: 'Load previous' }).click();
    await page.locator('pre [data-offset="0"]').waitFor();
    assert.equal(await text.textContent(), two);
  } finally {
    await browser.close();
    await server.stop();
  }
});

browserTest('Text reader: appending logs, folder refresh and virtual files reporting zero bytes', async (_t, tracker) => {
  const server = await startStaticUiServer();
  const browser = await launchBrowser();
  try {
    const page = tracker.attach(await browser.newPage({ viewport: { width: 390, height: 844 } }));
    page.setDefaultTimeout(5000);
    await page.goto(server.url + '/?mock');
    await page.evaluate(async () => {
      const { h, render } = await import('/vendor/preact-htm.js');
      const { FilesViewer } = await import('/views/files-viewer.js');
      const mount = document.body.appendChild(document.createElement('div'));
      let content = 'Initial output.\n'.repeat(17000);
      window.reads = [];
      const link = {
        async call(name, { offset, length, path }) {
          if (name !== 'fs.read') throw new Error(name);
          window.reads.push(offset);
          if (path === '/proc/meminfo') return { offset, size: 0, content: 'MemTotal:   4096 kB', eof: true };
          const part = content.slice(offset, offset + length);
          return { offset, length: part.length, size: content.length, content: part, eof: offset + part.length >= content.length };
        },
      };
      window.rotateLog = () => {
        // Same size, with a matching block immediately before the page boundary.
        content = 'x'.repeat(260096) + content.slice(260096, 262144) + 'x'.repeat(content.length - 262144);
      };
      window.showLog = (mtime, append = '', path = '/test.log') => {
        content += append;
        const entry = { path, name: path.split('/').pop(), kind: 'file', mtime, size: content.length };
        render(h(FilesViewer, { path, machine: 'tower', entry, caps: { hasRead: true }, link }), mount);
      };
      window.showLog(1);
    });
    const scroller = page.locator('.reader-scroll');
    const text = page.locator('pre.viewer-text');
    await scroller.waitFor();
    await page.evaluate(() => window.showLog(1, 'Appended.\n'.repeat(15000)));
    await page.getByRole('button', { name: 'Load more' }).click();
    await page.locator('pre [data-offset="131072"]').waitFor();
    await scroller.evaluate((el) => { el.scrollTop = 5000; });
    await waitForLayoutSettled(page);
    await page.evaluate(() => window.showLog(2));
    await waitForLayoutSettled(page);
    assert.equal(await scroller.evaluate((el) => el.scrollTop), 5000);
    assert.equal((await text.textContent()).length, 262144);
    assert.deepEqual(await page.evaluate(() => window.reads), [0, 0]);
    await page.evaluate(() => window.rotateLog());
    await page.getByRole('button', { name: 'Load more' }).click();
    await page.locator('.reader-error').waitFor();
    assert.ok(!(await text.textContent()).includes('xxxxx'), 'never combine old and replaced log pages');
    await page.evaluate(() => window.showLog(3, 'Newest entry.\n'));
    await scroller.focus();
    await page.keyboard.press('End');
    await page.getByText('100%', { exact: true }).waitFor();
    assert.ok((await text.textContent()).endsWith('Newest entry.\n'));
    await page.evaluate(() => window.showLog(4, 'Tail update.\n'));
    await page.keyboard.press('End');
    await page.waitForFunction(() => document.querySelector('pre.viewer-text').textContent.endsWith('Tail update.\n'));
    await page.evaluate(() => window.showLog(3, '', '/proc/meminfo'));
    await page.getByText('MemTotal:   4096 kB', { exact: true }).waitFor();
    assert.equal(await text.evaluate((el) => getComputedStyle(el).fontFamily.includes('mono')), true);
  } finally {
    await browser.close();
    await server.stop();
  }
});

async function withOpenReader(tracker, run) {
  const server = await startStaticUiServer();
  const browser = await launchBrowser();
  try {
    const page = tracker.attach(await browser.newPage({ viewport: { width: 1100, height: 720 } }));
    page.setDefaultTimeout(5000);
    await page.goto(server.url + '/?mock#/files/tower//home/me/Documents');
    await page.locator('.list a.row', { hasText: 'long-log.txt' }).click();
    const scroll = page.locator('.reader-scroll');
    await scroll.waitFor();
    await run(page, scroll);
  } finally {
    await browser.close();
    await server.stop();
  }
}

browserTest('Text reader: drag returns to starting percentage without freezing progress', (_t, tracker) =>
  withOpenReader(tracker, async (page, scroll) => {
    const slider = page.getByLabel('Reading position');
    const box = await slider.boundingBox();
    const y = box.y + box.height / 2;
    await page.mouse.move(box.x + 2, y);
    await page.mouse.down();
    await page.mouse.move(box.x + box.width / 2, y);
    assert.equal(await slider.inputValue(), '50');
    await page.mouse.move(box.x + 2, y);
    await page.mouse.up();
    assert.equal(await slider.inputValue(), '0');
    // Background layout or paging can change the underlying percentage during a drag.
    await page.mouse.down();
    await page.mouse.move(box.x + box.width / 2, y);
    await scroll.evaluate((el) => { el.scrollTop = el.scrollHeight / 5; });
    await waitForLayoutSettled(page);
    await page.mouse.move(box.x + 2, y);
    await page.mouse.up();
    await scroll.evaluate((el) => { el.scrollTop = el.scrollHeight / 3; });
    await waitForLayoutSettled(page);
    assert.ok(Number(await slider.inputValue()) > 10);
    assert.equal(await page.locator('.reader-percent span').innerText(), (await slider.inputValue()) + '%');
  }));

browserTest('Text reader: missing caret and empty caret rectangles fall back to reading progress', (_t, tracker) =>
  withOpenReader(tracker, async (page, scroll) => {
    const errors = [];
    page.on('pageerror', (err) => errors.push(err.message));
    await scroll.evaluate((el) => {
      el.scrollTop = el.scrollHeight / 3;
      document.caretPositionFromPoint = () => ({ offsetNode: null, offset: 0 });
    });
    await waitForLayoutSettled(page);
    const slider = page.getByLabel('Reading position');
    const initial = Number(await slider.inputValue());
    await page.getByRole('button', { name: 'Text settings' }).click();
    await page.getByLabel('Increase text size').click();
    assert.deepEqual(errors, []);
    assert.equal(await page.locator('pre.viewer-text').evaluate((el) => getComputedStyle(el).fontSize), '18px');
    await page.evaluate(() => {
      document.caretPositionFromPoint = () => ({ offsetNode: document.querySelector('pre span').firstChild, offset: 1 });
      Range.prototype.getBoundingClientRect = () => new DOMRect();
    });
    await page.getByText('Wrap lines', { exact: true }).click();
    await waitForLayoutSettled(page);
    assert.ok(Math.abs(Number(await slider.inputValue()) - initial) <= 1);
    assert.deepEqual(errors, []);
  }));

browserTest('Text reader: closing during slow resume preserves the saved location', async (_t, tracker) => {
  const server = await startStaticUiServer();
  const browser = await launchBrowser();
  try {
    const page = tracker.attach(await browser.newPage());
    await page.goto(server.url + '/?mock');
    const progress = await page.evaluate(async () => {
      const { h, render } = await import('/vendor/preact-htm.js');
      const { TextReader } = await import('/views/text-reader.js');
      const { readReaderSettings, saveReaderSettings } = await import('/lib/text-reader.js');
      const mount = document.body.appendChild(document.createElement('div'));
      saveReaderSettings(localStorage, 'log', 16, 0.8);
      let pending;
      render(h(TextReader, {
        positionKey: 'log', storage: localStorage,
        first: { content: 'start', offset: 0, end: 5, size: 800000 },
        read: (_offset, _length, signal) => {
          pending = signal;
          return new Promise(() => {});
        },
      }), mount);
      await new Promise(requestAnimationFrame);
      const duringSeek = mount.querySelector('input[type=range]').value;
      const message = mount.querySelector('.reader-percent').textContent;
      render(null, mount);
      return [pending.aborted, readReaderSettings(localStorage).positions[0]?.progress, duringSeek, message];
    });
    assert.deepEqual(progress, [true, 0.8, '80', 'Loading 80%…']);
  } finally {
    await browser.close();
    await server.stop();
  }
});
