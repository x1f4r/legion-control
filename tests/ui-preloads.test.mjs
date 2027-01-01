import assert from 'node:assert/strict';
import { test } from 'node:test';
import fs from 'node:fs';
import { startModules, withPreloads } from '../scripts/ui-preloads.mjs';

const page = fs.readFileSync(new URL('../apps/ui/index.html', import.meta.url), 'utf8');

test('the page names every module the start needs, and only those', () => {
  const modules = startModules();
  assert.equal(withPreloads(page, modules), page, 'Run: node scripts/ui-preloads.mjs --write');
  assert.ok(modules.includes('/vendor/preact-htm.js') && modules.includes('/link/http.js'), modules.join(' '));
  assert.ok(!modules.includes('/app.js'));
  assert.deepEqual(modules.filter((module) => module.startsWith('/link/mock')), []);
});

test('writing the list again replaces it', () => {
  const head = '<head>\n  <title>x</title>\n</head>\n';
  const one = withPreloads(head, ['/a.js', '/b.js']);
  assert.equal(
    one,
    '<head>\n  <title>x</title>\n  <link rel="modulepreload" href="/a.js">\n  <link rel="modulepreload" href="/b.js">\n</head>\n',
  );
  assert.equal(withPreloads(one, ['/c.js']), '<head>\n  <title>x</title>\n  <link rel="modulepreload" href="/c.js">\n</head>\n');
  assert.equal(withPreloads(one, []), head);
});

test('a page with the line ends of Windows keeps them', () => {
  const page = '<head>\r\n  <link rel="modulepreload" href="/old.js">\r\n</head>\r\n';
  assert.equal(withPreloads(page, ['/a.js']), '<head>\r\n  <link rel="modulepreload" href="/a.js">\r\n</head>\r\n');
});
