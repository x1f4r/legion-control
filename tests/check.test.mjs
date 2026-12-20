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
  const run = (component, env = {}) => {
    fs.rmSync(calls, { force: true });
    const args = component === undefined ? [path.join(root, 'scripts', 'check.sh')] : [path.join(root, 'scripts', 'check.sh'), component];
    const result = spawnSync('bash', args, {
      encoding: 'utf8',
      env: { ...inherited, PATH: `${path.join(root, 'bin')}${path.delimiter}${process.env.PATH}`, LEGION_TEST_CALLS: calls, LEGION_TEST_NODE: process.execPath, ...env },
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

  // One failing test stops the scripts leg and prevents later legs from running under `all`.
  write('tests/planted.test.mjs', FAILING);
  const red = run('scripts');
  assert.notEqual(red.status, 0, red.stdout);
  assert.match(red.stdout, /planted in tests/);
  const all = run('all');
  assert.notEqual(all.status, 0, all.stdout);
  assert.equal(all.calls.some((call) => call.startsWith('cargo ')), false, 'nothing after the failing leg runs');
});

test('the rust leg runs fmt, clippy, workspace tests, and the generated tool reference check', { skip: process.platform === 'win32' }, (t) => {
  const { run } = scratch(t);
  const green = run('rust');
  assert.equal(green.status, 0, green.stderr);
  assert.deepEqual(green.calls, [
    'cargo fmt --all --check',
    'cargo clippy --workspace --all-targets --locked -- -D warnings',
    'cargo test --workspace --locked --no-fail-fast',
    'node scripts/legion-tools-doc.mjs --bin target/debug/legion --check',
  ]);
  const tests = run('rust-tests');
  assert.equal(tests.status, 0, tests.stderr);
  assert.deepEqual(tests.calls, green.calls.slice(2), 'rust-tests skips only fmt and clippy');
});

test('an unknown component name is refused with usage and exit status 2', { skip: process.platform === 'win32' }, (t) => {
  const { run } = scratch(t);
  const bad = run('unknown');
  assert.equal(bad.status, 2);
  assert.match(bad.stderr, /Usage: .* \[all\|scripts\|rust\|rust-tests\]/);
  assert.deepEqual(bad.calls, []);
});

test('parallel Cargo jobs preserve active targets and report failures after all suites run', { skip: process.platform === 'win32' }, (t) => {
  const { run, write } = scratch(t);
  write('scripts/check-rust-tests.mjs', fs.readFileSync(path.join(repository, 'scripts', 'check-rust-tests.mjs')));
  write('bin/node', '#!/bin/sh\nif [ "$1" = scripts/check-rust-tests.mjs ]; then exec "$LEGION_TEST_NODE" "$@"; fi\n', 0o755);
  const target = name => ({ name, kind: ['test'] });
  const packages = [
    { id: 'cli', name: 'cli', targets: [target('pairing'), target('shared'), target('transfer'), target('keep_open')] },
    { id: 'link', name: 'link', targets: [target('pairing'), target('shared')] },
  ];
  const artifacts = [
    ['cli', 'transfer'], ['cli', 'pairing'], ['cli', 'keep_open'], ['cli', 'shared'], ['link', 'shared'],
  ].map(([package_id, name]) => JSON.stringify({
    reason: 'compiler-artifact', profile: { test: true }, package_id, target: target(name), executable: name,
  }));
  write('bin/cargo', `#!/bin/sh
printf '%s\\n' "$*" >> "$LEGION_TEST_CALLS"
case "$*" in
  "metadata "*) echo '${JSON.stringify({ packages })}' ;;
  *--no-run*)
    printf '%s\\n' '${artifacts.join('\n')}'
    if [ -z "$TRUNCATE" ]; then echo '{"reason":"build-finished","success":true}'; fi ;;
  *"--test pairing"*) exit 42 ;;
esac
`, 0o755);
  const result = run('rust', { LEGION_TEST_JOBS: '2' });
  assert.equal(result.status, 1, result.stderr);
  assert.match(result.stderr, /Failed: cargo test --workspace --test pairing/);
  const prefix = 'test --workspace --locked --no-fail-fast ';
  assert.deepEqual(result.calls.filter(call => call.startsWith(prefix)).slice(0, 3), [
    prefix + '--test transfer', prefix + '--test pairing --exclude link', prefix + '--test keep_open',
  ]);
  assert.deepEqual(result.calls.filter(call => call.startsWith(prefix)).sort(), [
    '--lib --bins', '--doc', '--test pairing --exclude link', '--test shared', '--test transfer', '--test keep_open',
  ].map(args => prefix + args).sort());

  const partial = run('rust', { LEGION_TEST_JOBS: '2', TRUNCATE: '1' });
  assert.notEqual(partial.status, 0);
  assert.match(partial.stderr, /Incomplete Cargo test build/);
  assert.equal(partial.calls.some(call => call.startsWith(prefix)), false);
});

test('Windows shards run the full suite once and isolate deadline-sensitive suites and cases', { skip: process.platform === 'win32' }, (t) => {
  const { run, write } = scratch(t);
  write('scripts/check-rust-tests.mjs', fs.readFileSync(path.join(repository, 'scripts', 'check-rust-tests.mjs')));
  write('bin/node', '#!/bin/sh\nif [ "$1" = scripts/check-rust-tests.mjs ]; then exec "$LEGION_TEST_NODE" "$@"; fi\n', 0o755);
  write('bin/cargo', `#!/bin/sh
printf '%s\\n' "$*" >> "$LEGION_TEST_CALLS"
case "$*" in
  "metadata "*) echo '{"packages":[]}' ;;
  *--no-run*)
    for name in $TARGETS; do
      printf '{"reason":"compiler-artifact","profile":{"test":true},"package_id":"cli","target":{"name":"%s","kind":["test"]},"executable":"test"}\\n' "$name"
    done
    echo '{"reason":"build-finished","success":true}' ;;
  *"--test transfer") exit 42 ;;
  *"--test fleet -- --exact "*) exit 42 ;;
  *"--test review4_resilience") if [ -n "$FAIL_REVIEW" ]; then exit 42; fi ;;
esac
`, 0o755);
  const resilience = 'review4_resilience review_probes';
  const disk = 'review3_resilience review5_resilience review6_resilience real_disk simulator placement_races deletion_brake';
  const check = (group, targets, component = 'rust', env = {}) => run(component, {
    LEGION_TEST_JOBS: group === 'native' ? '3' : '1', LEGION_TEST_GROUP: group, TARGETS: targets, ...env,
  });
  const executed = result => result.calls.filter(call => call.includes('--no-fail-fast')).map(call => call.split('--no-fail-fast ')[1]);
  for (const [group, targets, component] of [['disk', disk, 'rust'], ['resilience', resilience, 'rust-tests']]) {
    const heavy = check(group, targets, component);
    assert.equal(heavy.status, 0, heavy.stderr);
    const selections = targets.split(' ').map(name => '--test ' + name);
    assert.ok(heavy.calls.includes('test --workspace --locked --no-run --message-format=json-render-diagnostics ' + selections.join(' ')));
    assert.deepEqual(executed(heavy).sort(), selections.sort());
    const extra = check(group, targets + ' other', component);
    assert.match(extra.stderr, /Unexpected disk test: other/);
    assert.notEqual(extra.status, 0);
    assert.deepEqual(executed(extra), []);
  }
  const failed = check('resilience', resilience, 'rust-tests', { FAIL_REVIEW: '1' });
  assert.equal(failed.status, 1, failed.stderr);
  assert.match(failed.stderr, /Failed: cargo test --workspace --test review4_resilience/);
  assert.deepEqual(executed(failed), ['--test review4_resilience', '--test review_probes']);

  const fleet = 'multiplexes_concurrent_calls_and_reuses_one_session';
  const relay = 'relayed_tunnel_idle_survives_short_timeout_revocation_and_teardown';
  const targets = `other ${disk} ${resilience} transfer pairing keep_open thumb_worker fleet stream_relay`;
  for (const component of ['rust', 'rust-tests']) {
    const native = check('native', targets, component);
    assert.equal(native.status, 1, native.stderr);
    assert.match(native.stderr, /Failed: cargo test --workspace --test transfer/);
    assert.match(native.stderr, /Failed: cargo test --workspace --test fleet -- --exact/);
    assert.deepEqual(executed(native).slice(0, 5), [
      '--test transfer', '--test pairing', '--test keep_open',
      `--test fleet -- --exact ${fleet}`, `--test stream_relay -- --exact ${relay}`,
    ]);
    assert.deepEqual(executed(native).slice(5).sort(), [
      '--doc', '--lib --bins', '--test other', '--test thumb_worker',
      `--test fleet -- --skip ${fleet}`, `--test stream_relay -- --skip ${relay}`,
    ].sort());
  }
  const renamed = check('native', targets.replace('stream_relay', 'renamed'));
  assert.match(renamed.stderr, /Missing stream_relay suite/);
  for (const group of ['native', 'disk', 'resilience']) {
    const missing = check(group, 'review3_resilience');
    assert.notEqual(missing.status, 0);
    assert.match(missing.stderr, /Missing disk test/);
    assert.deepEqual(executed(missing), []);
  }
});
