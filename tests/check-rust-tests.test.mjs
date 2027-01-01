import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import test from 'node:test';
import { MEASURED, READS, builtTests, fingerprints, longestFirst } from '../scripts/check-rust-tests.mjs';

const repository = path.resolve(import.meta.dirname, '..');
const posix = { skip: process.platform === 'win32' };

const artifact = (pkg, name, { kind = 'test', test: profile = true, executable = `/out/${name}` } = {}) => JSON.stringify({
  reason: 'compiler-artifact', manifest_path: `/repo/crates/${pkg}/Cargo.toml`, target: { name, kind: [kind] },
  profile: { test: profile }, executable,
});
const finished = '{"reason":"build-finished","success":true}';

test('the programs to run and those they start are read from the messages of a finished build', async () => {
  const tests = await builtTests([
    'warning: not a message', artifact('a', 'lib', { kind: 'lib' }), artifact('a', 'tool', { test: false }),
    artifact('b', 'other', { test: false }), artifact('b', 'plain', { executable: null }), finished,
  ], '/repo');
  assert.deepEqual(tests.map(({ pkg, name, inside, starts }) => [pkg, name, inside, starts]), [['a', 'lib', 'crates/a/', ['/out/tool']]]);

  await assert.rejects(builtTests([artifact('a', 'cut off')], '/repo'), /did not finish/);
  await assert.rejects(builtTests([finished], '/repo'), /No tests found/);
});

test('a test program counts as another one when anything it is made of, starts or reads has changed', () => {
  const of = (pkg, name) => ({ pkg, name, executable: `/out/${name}`, starts: [`/out/${pkg}-bin`], inside: `crates/${pkg}/` });
  const tests = [of('legion-core', 'core'), of('legion-cli', 'cli'), of('legion-os', 'os')];
  const marks = (files = {}, contents = {}, system = {}) => [...fingerprints(tests, { 'docs/a.md': '1', ...files }, file => contents[file] ?? file, system).values()];
  const usual = marks();
  assert.equal(new Set(usual).size, 3);
  const other = (files, contents, system) => {
    const now = marks(files, contents, system);
    return tests.filter((_, at) => now[at] !== usual[at]).map(each => each.name);
  };
  assert.deepEqual(other(), []);
  assert.deepEqual(other({ 'docs/a.md': '2', 'docs/legion/files.md': '1' }), []);
  assert.deepEqual(other({}, { '/out/os': 'rebuilt' }), ['os'], 'its own bytes');
  assert.deepEqual(other({}, { '/out/legion-cli-bin': 'rebuilt' }), ['cli'], 'the program its tests start');
  assert.deepEqual(other({ 'crates/legion-os/tests/fixtures/one.bin': '1' }), ['os'], 'a file of its own');
  assert.deepEqual(other({ 'examples/legion/fleet.toml': '1' }), ['cli'], 'a file it reads elsewhere');
  assert.deepEqual(other({}, {}, { ImageOS: 'ubuntu24', ImageVersion: '20261201.1' }), ['core', 'cli', 'os'], 'another system');
  for (const file of ['scripts/check-rust-tests.mjs', 'scripts/ci-apt.sh', '.github/workflows/checks.yml', '.github/actions/rust/action.yml', 'crates/legion-os/.gitattributes']) {
    assert.deepEqual(other({ [file]: '1' }), ['core', 'cli', 'os'], `${file} decides how they run`);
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
  const program = (pkg, name, body) => JSON.stringify({
    ...JSON.parse(artifact(pkg, name, { executable: write(`out/${name}`, `#!/bin/sh\n${body}\n`) })),
    manifest_path: path.join(root, 'crates', pkg, 'Cargo.toml'),
  });
  fs.mkdirSync(path.join(root, 'crates/a'), { recursive: true });
  const run = (messages, args, env = {}) => {
    write('messages', messages.join('\n') + '\n');
    write('bin/cargo', `#!/bin/sh
printf '%s\\n' "$*" >> "${root}/calls"
case "$*" in *--no-run*) cat "${root}/messages" ;; *clippy*) echo linted; exit "\${CLIPPY:-0}" ;; esac
`);
    fs.rmSync(path.join(root, 'calls'), { force: true });
    const result = spawnSync(process.execPath, [path.join(repository, 'scripts/check-rust-tests.mjs'), ...args], {
      cwd: root, encoding: 'utf8',
      env: { ...process.env, GITHUB_ACTIONS: '', GITHUB_OUTPUT: '', GITHUB_REF: 'refs/heads/main', GITHUB_RUN_NUMBER: '7', LEGION_TEST_RECORD: '', LEGION_CARGO_CONFIG: '', PATH: `${path.join(root, 'bin')}${path.delimiter}${process.env.PATH}`, ...env },
    });
    return { ...result, calls: fs.readFileSync(path.join(root, 'calls'), 'utf8').trim().split('\n') };
  };
  return { root, write, program, run };
}

test('every program runs in its package directory, and a failure is reported after all have run', posix, (t) => {
  const { write, program, run } = scratch(t);
  const passing = program('a', 'passing', 'test "$PWD" = "$CARGO_MANIFEST_DIR"');
  const green = run([passing, finished], ['--clippy']);
  assert.equal(green.status, 0, green.stdout + green.stderr);
  assert.deepEqual(green.calls.sort(), [
    'clippy --workspace --all-targets --locked -- -D warnings',
    'test --workspace --locked --doc',
    'test --workspace --locked --no-run --message-format=json-render-diagnostics',
  ]);

  const configured = run([passing, finished], ['--clippy'], { LEGION_CARGO_CONFIG: 'ci.toml' });
  assert.equal(configured.status, 0, configured.stdout + configured.stderr);
  assert.deepEqual(configured.calls.sort(), green.calls.map(call => `--config ci.toml ${call}`), 'as CI builds, everything it builds');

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

  write('scripts/check.sh', 'echo "checked the $1"; exit "${SCRIPTS:-0}"');
  const scripts = run([passing, finished], ['--scripts']);
  assert.equal(scripts.status, 0, scripts.stdout + scripts.stderr);
  assert.match(scripts.stdout, /ok scripts/);
  const bad = run([passing, finished], ['--scripts'], { SCRIPTS: '1' });
  assert.equal(bad.status, 1);
  assert.match(bad.stdout, /FAILED scripts .*exit code 1\nchecked the scripts/);
  assert.match(bad.stdout, /ok a\/passing/);
  assert.match(run([passing], ['--scripts'], { SCRIPTS: '1' }).stdout, /FAILED scripts/, 'also beside a build that fails');

  const partial = run([passing], []);
  assert.notEqual(partial.status, 0);
  assert.match(partial.stderr, /did not finish/);
  assert.doesNotMatch(partial.stdout, /passing/);
});

test('a pull request leaves out what passed on main or on an earlier push, and main nothing', posix, (t) => {
  const { root, program, run } = scratch(t);
  const git = (...args) => spawnSync('git', args, { cwd: root });
  git('init', '-q');
  const messages = (a, b, c) => [program('a', 'one', a), program('a', 'two', b), program('a', 'three', c), finished];
  const ran = ({ stdout }) => [...stdout.matchAll(/^(?:ok|FAILED) a\/(\w+)/gm)].map(match => match[1]).sort();

  const main = { LEGION_TEST_RECORD: 'main' };
  assert.deepEqual(ran(run(messages('exit 0', 'exit 0', 'exit 1'), [], main)), ['one', 'three', 'two']);
  const again = run(messages('exit 0', 'exit 0', 'exit 1'), [], main);
  assert.deepEqual(ran(again), ['one', 'three', 'two'], 'main tests everything every time');
  assert.equal(again.status, 1);

  // One program changed, one passed on main, and one did not. A failure keeps nobody else's result back.
  const pull = { LEGION_TEST_RECORD: 'pull', GITHUB_REF: 'refs/pull/3/merge', GITHUB_RUN_NUMBER: '8' };
  const first = run(messages('exit 0', 'exit 0 # changed', 'exit 1'), [], pull);
  assert.deepEqual(ran(first), ['three', 'two']);
  assert.match(first.stdout, /not run again \(1\):\n {2}in main run 7: a\/one$/m);
  assert.equal(first.status, 1, 'what failed is not forgotten');

  const second = run(messages('exit 0', 'exit 0 # changed', 'exit 0 # fixed'), [], pull);
  assert.deepEqual(ran(second), ['three']);
  assert.match(second.stdout, /in pull\/3\/merge run 8: a\/two$/m);
  assert.equal(second.status, 0, second.stdout + second.stderr);

  fs.writeFileSync(path.join(root, 'crates/a/fixture'), 'read while it runs');
  git('add', 'crates');
  assert.deepEqual(ran(run(messages('exit 0', 'exit 0 # changed', 'exit 0 # fixed'), [], pull)), ['one', 'three', 'two']);
  assert.deepEqual(ran(run(messages('exit 0', 'exit 0', 'exit 0'), [])), ['one', 'three', 'two'], 'without a record everything runs');
});

test('CI measures once nothing else runs, and a measurement has a record of its own', posix, (t) => {
  const { root, program, run } = scratch(t);
  spawnSync('git', ['init', '-q'], { cwd: root });
  const messages = (floor) => [
    program('legion-sync', 'sync', `if [ -z "$*" ]; then sleep 0.3; echo done > ${root}/done; exit 0; fi\ncat ${root}/done; echo "$LEGION_SYNC_BENCH_FLOOR $*"; test ${floor} -ge "$LEGION_SYNC_BENCH_FLOOR"`),
    program('a', 'other', 'test -z "$*"'), finished,
  ];
  fs.mkdirSync(path.join(root, 'crates/legion-sync'), { recursive: true });
  assert.doesNotMatch(run(messages(0), []).stdout, /apply_throughput/, 'a desk may be busy with something else');

  const pull = { GITHUB_ACTIONS: 'true', LEGION_TEST_RECORD: 'pull' };
  const floor = Number(MEASURED[0].env.LEGION_SYNC_BENCH_FLOOR);
  const slow = run(messages(floor - 1), [], pull);
  assert.equal(slow.status, 1);
  assert.match(slow.stdout, /FAILED legion-sync\/sync perf_scale::apply_throughput_1k\w* .*exit code 1\ndone\n\d+ --ignored --exact --nocapture perf_scale::apply_throughput_1k/);
  const again = run(messages(floor - 1), [], pull);
  assert.equal(again.status, 1, 'the program passed, the measurement did not');
  assert.match(again.stdout, /not run again \(2\)/);
  assert.equal(run(messages(floor), [], pull).status, 0);

  // A name nothing has would pass without measuring anything.
  for (const { pkg, test: name } of MEASURED) {
    const [file, fn] = name.split('::');
    assert.match(fs.readFileSync(path.join(repository, `crates/${pkg}/tests/${file}.rs`), 'utf8'), new RegExp(`#\\[ignore[^\\n]*\\r?\\nfn ${fn}\\(`));
  }
});
