import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';

const repository = path.resolve(import.meta.dirname, '..');

// Playwright waits up to 30 s for the element these read or act on. Catching the timeout turns "is
// not there" into a pause nobody notices: two of them once took 30 s of every run. `count`,
// `isVisible` and `allTextContents` answer at once.
test('no browser test sits out a timeout and then ignores it', () => {
  const waits = /\.(innerText|innerHTML|textContent|inputValue|getAttribute|boundingBox|click|tap|fill|press|hover)\([^()]*\)\s*\.catch\(/;
  const files = fs.globSync('apps/{ui/test/*,legion-app/*}.mjs', { cwd: repository });
  assert.ok(files.length > 15, `found ${files.length} files`);
  const found = files.flatMap(file => fs.readFileSync(path.join(repository, file), 'utf8').split('\n')
    .flatMap((line, index) => (waits.test(line) && !/timeout:/.test(line) ? [`${file}:${index + 1}: ${line.trim()}`] : [])));
  assert.deepEqual(found, []);
});
