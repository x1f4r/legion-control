import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import test from 'node:test';
import { READS, affected, builtTests, longestFirst } from '../scripts/check-rust-tests.mjs';

const repository = path.resolve(import.meta.dirname, '..');
const posix = { skip: process.platform === 'win32' };

const artifact = (pkg, name, { kind = 'test', test: profile = true, fresh = false, executable = `/out/${name}` } = {}) => JSON.stringify({
  reason: 'compiler-artifact', manifest_path: `/repo/crates/${pkg}/Cargo.toml`, target: { name, kind: [kind] },
  profile: { test: profile }, executable, fresh,
});
const finished = '{"reason":"build-finished","success":true}';

test('the programs to run and the rebuilt binaries are read from the messages of a finished build', async () => {
  const built = await builtTests([
    'warning: not a message', artifact('a', 'lib', { kind: 'lib' }), artifact('a', 'tool', { test: false }),
    artifact('b', 'other', { test: false, fresh: true }), artifact('b', 'plain', { executable: null }), finished,
  ], '/repo');
  assert.deepEqual(built.tests.map(({ pkg, name, inside, fresh }) => [pkg, name, inside, fresh]), [['a', 'lib', 'crates/a/', false]]);
  assert.deepEqual([...built.rebuilt], ['a']);

  await assert.rejects(builtTests([artifact('a', 'cut off')], '/repo'), /did not finish/);
  await assert.rejects(builtTests([finished], '/repo'), /No tests found/);
});

test('a program that already passed is left out only when nothing it is made of or reads has changed', () => {
  const of = (pkg, name, fresh = true) => ({ pkg, name, fresh, inside: `crates/${pkg}/` });
  const chosen = (tests, changed, rebuilt = []) => affected({ tests, rebuilt: new Set(rebuilt) }, changed).map(each => each.name);
  const tests = [of('legion-core', 'core'), of('legion-cli', 'cli'), of('legion-os', 'os')];
  assert.deepEqual(chosen(tests, ['docs/legion/files.md']), []);
  assert.deepEqual(chosen([of('legion-os', 'os', false)], []), ['os'], 'rebuilt');
  assert.deepEqual(chosen(tests, ['crates/legion-os/tests/fixtures/one.bin']), ['os'], 'a file of its own');
  assert.deepEqual(chosen(tests, ['examples/legion/fleet.toml']), ['cli'], 'a file it reads elsewhere');
  assert.deepEqual(chosen(tests, [], ['legion-cli']), ['cli'], 'the program its tests start');
  for (const file of ['scripts/check-rust-tests.mjs', '.github/workflows/checks.yml', '.github/actions/rust/action.yml']) {
    assert.deepEqual(chosen(tests, [file]), ['core', 'cli', 'os'], `${file} decides how they run`);
  }
});

test('the slowest programs start first and the others keep their order', () => {
  assert.deepEqual(longestFirst(['b', 'sync', 'a', 'thumb_worker'].map(name => ({ name }))).map(each => each.name),
    ['thumb_worker', 'sync', 'b', 'a']);
});

// A test that opens a file of another crate, or of the repository, has to say so in READS. Without
// that a pull request that changes the file would not run it.
test('every crate whose tests leave its own directory at run time is listed with what they read', () => {
  const leaving = new Set();
  const places = fs.readdirSync(repository, { withFileTypes: true }).filter(each => each.isDirectory() && /^\w+$/.test(each.name));
  const outside = new RegExp(`(?<!include(?:_str|_bytes)?!\\(\\s*|path = )"[^"\\n]*\\.\\./(?:${places.map(each => each.name).join('|')})/`);
  for (const reading of ['concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/legion/files.md")', 'root.join("../../docs/legion")', '"../../docs/"']) assert.match(reading, outside);
  assert.doesNotMatch('include_str!("../../../apps/ui/one.js")', outside);
  for (const file of fs.globSync('crates/*/{src,tests}/**/*.rs', { cwd: repository })) {
    const text = fs.readFileSync(path.join(repository, file), 'utf8');
    if (outside.test(text)) leaving.add(file.split(path.sep)[1]);
    for (const { index } of text.matchAll(/env!\("CARGO_MANIFEST_DIR"\)/g)) {
      // The rest of the expression decides where it leads.
      const expression = text.slice(index, text.indexOf(';', index));
      if (/"\.\.|parent|ancestors/.test(expression)) leaving.add(file.split(path.sep)[1]);
    }
  }
  // The benchmark in legion-sync only makes its scratch folder under target/.
  leaving.delete('legion-sync');
  assert.deepEqual([...leaving].sort(), Object.keys(READS).sort());
  for (const each of Object.values(READS).flat()) assert.ok(fs.existsSync(path.join(repository, each)), each);
});

// Where one program holds the tests of several files, Cargo looks for no others by itself.
test('every test file of a crate that lists its test programs is in one of them', () => {
  let some = 0;
  for (const manifest of fs.globSync('crates/*/Cargo.toml', { cwd: repository })) {
    const text = fs.readFileSync(path.join(repository, manifest), 'utf8');
    if (!/^autotests = false/m.test(text)) continue;
    some += 1;
    const main = fs.readFileSync(path.join(repository, path.dirname(manifest), 'tests/main.rs'), 'utf8');
    const listed = [...text.matchAll(/^\[\[test\]\]\r?\nname = "(\w+)"/gm), ...main.matchAll(/^mod (\w+);/gm)].map(match => match[1]);
    const files = fs.globSync(`${path.dirname(manifest)}/tests/*.rs`, { cwd: repository }).map(file => path.basename(file, '.rs'));
    assert.deepEqual(files.filter(file => file !== 'main' && !listed.includes(file)), [], `${manifest}: not in any test program`);
  }
  assert.ok(some > 0);
});

// The runner itself, with a cargo that reports three programs and notes what it was asked.
function scratch(t) {
  const root = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'legion-tests-')));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const write = (file, text) => {
    fs.mkdirSync(path.dirname(path.join(root, file)), { recursive: true });
    fs.writeFileSync(path.join(root, file), text, { mode: 0o755 });
    return path.join(root, file);
  };
  const program = (pkg, name, body, fresh) => JSON.stringify({
    ...JSON.parse(artifact(pkg, name, { executable: write(`out/${name}`, `#!/bin/sh\n${body}\n`), fresh })),
    manifest_path: path.join(root, 'crates', pkg, 'Cargo.toml'),
  });
  fs.mkdirSync(path.join(root, 'crates/a'), { recursive: true });
  const run = (messages, args, env = {}) => {
    write('messages', messages.join('\n') + '\n');
    write('bin/cargo', `#!/bin/sh
printf '%s\\n' "$*" >> "${root}/calls"
case "$*" in *--no-run*) cat "${root}/messages" ;; clippy*) echo linted; exit "\${CLIPPY:-0}" ;; esac
`);
    fs.rmSync(path.join(root, 'calls'), { force: true });
    const result = spawnSync(process.execPath, [path.join(repository, 'scripts/check-rust-tests.mjs'), ...args], {
      cwd: root, encoding: 'utf8',
      env: { ...process.env, GITHUB_ACTIONS: '', GITHUB_OUTPUT: '', LEGION_TEST_SINCE_SNAPSHOT: '', PATH: `${path.join(root, 'bin')}${path.delimiter}${process.env.PATH}`, ...env },
    });
    return { ...result, calls: fs.readFileSync(path.join(root, 'calls'), 'utf8').trim().split('\n') };
  };
  return { program, run };
}

test('every program runs in its package directory, and a failure is reported after all have run', posix, (t) => {
  const { program, run } = scratch(t);
  const passing = program('a', 'passing', 'test "$PWD" = "$CARGO_MANIFEST_DIR"');
  const green = run([passing, finished], ['--clippy']);
  assert.equal(green.status, 0, green.stdout + green.stderr);
  assert.deepEqual(green.calls.sort(), [
    'clippy --workspace --all-targets --locked -- -D warnings',
    'test --workspace --locked --doc',
    'test --workspace --locked --no-run --message-format=json-render-diagnostics',
  ]);

  const output = path.join(os.tmpdir(), `legion-output-${process.pid}`);
  t.after(() => fs.rmSync(output, { force: true }));
  const red = run([program('a', 'broken', 'echo what went wrong; exit 3'), passing, finished], ['-p', 'a'], { LEGION_TEST_JOBS: '1', GITHUB_OUTPUT: output });
  assert.equal(red.status, 1);
  assert.equal(fs.readFileSync(output, 'utf8'), 'built=true\n', 'a failed test does not hide that everything was built');
  assert.match(red.stdout, /FAILED a\/broken .*exit code 3\nwhat went wrong/);
  assert.match(red.stdout, /ok a\/passing/);
  assert.match(red.stderr, /Failed: a\/broken$/m);
  assert.ok(red.calls.every(call => !call.startsWith('clippy') && call.startsWith('test -p a ')), red.calls.join('\n'));

  const lint = run([passing, finished], ['--clippy'], { CLIPPY: '101' });
  assert.equal(lint.status, 1);
  assert.match(lint.stderr, /Failed: clippy$/m);

  const partial = run([passing], []);
  assert.notEqual(partial.status, 0);
  assert.match(partial.stderr, /did not finish/);
  assert.doesNotMatch(partial.stdout, /passing/);
});
