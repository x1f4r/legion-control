import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import test from 'node:test';

const repository = path.resolve(import.meta.dirname, '..');

// scripts/check.sh in a scratch checkout that holds only what a test puts there, run with a node
// and a cargo that note what they were asked to do. node runs the scratch test files for real so
// failure propagation through scripts/check.sh is exercised directly.
function scratch(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'legion-check-'));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const write = (file, text, mode) => {
    fs.mkdirSync(path.dirname(path.join(root, file)), { recursive: true });
    fs.writeFileSync(path.join(root, file), text, { mode });
  };
  write('scripts/check.sh', fs.readFileSync(path.join(repository, 'scripts', 'check.sh')), 0o755);
  const note = (name) => `printf '%s\\n' "${name} $*" >> "$LEGION_TEST_CALLS"\n`;
  write('bin/cargo', `#!/bin/sh\n${note('cargo')}`, 0o755);
  write('bin/node', `#!/bin/sh\n${note('node')}case "$1 $2" in\n  "--test tests/"*|"--test apps/ui/lib/test/"*) exec "$LEGION_TEST_NODE" "$@" ;;\nesac\n`, 0o755);
  const calls = path.join(root, 'calls');
  // Without NODE_TEST_CONTEXT, which this test's own runner sets: a node --test that inherits it
  // reports to that runner instead of through its exit status, and then passes whatever failed.
  const inherited = Object.fromEntries(Object.entries(process.env).filter(([name]) => name !== 'NODE_TEST_CONTEXT'));
  const run = (...args) => {
    fs.rmSync(calls, { force: true });
    const result = spawnSync('bash', [path.join(root, 'scripts', 'check.sh'), ...args], {
      encoding: 'utf8',
      env: { ...inherited, PATH: `${path.join(root, 'bin')}${path.delimiter}${process.env.PATH}`, LEGION_TEST_CALLS: calls, LEGION_TEST_NODE: process.execPath },
    });
    return { ...result, calls: fs.existsSync(calls) ? fs.readFileSync(calls, 'utf8').trim().split('\n') : [] };
  };
  return { root, write, run };
}

const PASSING = "import test from 'node:test';\ntest('holds', () => {});\n";
const FAILING = "import assert from 'node:assert/strict';\nimport test from 'node:test';\ntest('a planted failure', () => assert.fail('planted in tests'));\n";

test('the scripts leg checks syntax, invisible characters, media table sync, script and UI tests, and private data in order', { skip: process.platform === 'win32' }, (t) => {
  const { write, run } = scratch(t);
  write('tests/passing.test.mjs', PASSING);
  write('apps/ui/lib/test/passing.test.mjs', PASSING);

  const green = run('scripts');
  assert.equal(green.status, 0, green.stderr);
  assert.deepEqual(green.calls, [
    'node scripts/check-syntax.mjs',
    'node scripts/check-invisible.mjs',
    'node scripts/sync-media-table.mjs --check',
    'node --test tests/passing.test.mjs',
    'node --test apps/ui/lib/test/passing.test.mjs',
    'node scripts/check-private-data.mjs',
  ]);

  // One failing test fails the scripts leg.
  write('tests/planted.test.mjs', FAILING);
  const red = run('scripts');
  assert.notEqual(red.status, 0, red.stdout);
  assert.match(red.stdout, /planted in tests/);
});

// That a failure in either fails the whole run is up to check-rust-tests.mjs and its own tests.
test('both legs together run side by side', { skip: process.platform === 'win32' }, (t) => {
  const { run } = scratch(t);
  assert.deepEqual(run('all').calls, [
    'cargo fmt --all --check',
    'node scripts/check-rust-tests.mjs --clippy --scripts --workspace',
    'node scripts/legion-tools-doc.mjs --bin target/debug/legion --check',
  ]);
});

test('the rust leg runs fmt, every test with Clippy beside them, and the generated tool reference check', { skip: process.platform === 'win32' }, (t) => {
  const { run } = scratch(t);
  const green = run('rust');
  assert.equal(green.status, 0, green.stderr);
  assert.deepEqual(green.calls, [
    'cargo fmt --all --check',
    'node scripts/check-rust-tests.mjs --clippy --workspace',
    'node scripts/legion-tools-doc.mjs --bin target/debug/legion --check',
  ]);
});

test('CI lints for every system at once, and runs only the tests on each', { skip: process.platform === 'win32' }, (t) => {
  const { run } = scratch(t);
  assert.deepEqual(run('rust-tests').calls, [
    'node scripts/check-rust-tests.mjs --workspace',
    'node scripts/legion-tools-doc.mjs --bin target/debug/legion --check',
  ]);
  assert.equal(run('rust-tests', '--scripts').calls[0], 'node scripts/check-rust-tests.mjs --scripts --workspace');
  assert.equal(run('clippy').calls[0], 'cargo fmt --all --check');
});

test('an unknown component name is refused with usage and exit status 2', { skip: process.platform === 'win32' }, (t) => {
  const { run } = scratch(t);
  const bad = run('unknown');
  assert.equal(bad.status, 2);
  assert.match(bad.stderr, /Usage: .* \[all\|scripts\|rust\|rust-tests\|clippy\]/);
  assert.deepEqual(bad.calls, []);
});
