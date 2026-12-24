import assert from 'node:assert/strict';
import path from 'node:path';
import test from 'node:test';
import { appPlan, builtFrom, changedFiles, crateGraph, listedPlan, passedBefore, plan } from '../scripts/ci-plan.mjs';

const graph = crateGraph(path.resolve(import.meta.dirname, '..'));
const needed = files => Object.entries(plan(files, graph)).filter(([, value]) => value === true).map(([job]) => job);

test('every job runs on main and when a change can reach all of them', () => {
  const all = plan(null, graph);
  const { alone, keys, ...jobs } = all;
  assert.ok(Object.values(jobs).every(value => value === true), JSON.stringify(jobs));
  assert.equal(alone, Object.keys(graph).join(' '));
  assert.equal(keys, '{}', 'nobody asks main what passed');
  assert.equal(changedFiles('.', { GITHUB_EVENT_NAME: 'push' }), null);
  for (const file of ['Cargo.lock', 'Cargo.toml', 'rust-toolchain.toml', 'crates/clippy.toml', 'scripts/ci-plan.mjs', 'scripts/check-rust-tests.mjs', '.github/actions/rust/action.yml']) {
    assert.deepEqual(plan([file], graph), all, file);
  }
});

test('a pull request runs what its files are part of', () => {
  assert.ok(builtFrom(graph, ['legion-cli']).has('legion-proto'), 'dependencies of dependencies count');
  assert.deepEqual(needed(['docs/legion/files.md', 'crates/legion-sync/README.md']), []);
  assert.deepEqual(needed(['crates/legion-sync/src/engine.rs']), ['clippy', 'throughput']);
  assert.deepEqual(needed(['crates/legion-sync/tests/simulator.rs']), ['clippy']);
  assert.deepEqual(needed(['crates/legion-net/tests/stream.rs']), ['clippy', 'features']);
  assert.deepEqual(needed(['crates/legion-proto/src/lib.rs']), ['clippy', 'features', 'throughput', 'e2e', 'browser']);
  assert.deepEqual(needed(['apps/ui/app.js']), ['scripts', 'browser']);
  assert.deepEqual(needed(['crates/legion-tools/tests/fixtures/pictures/one.heic']), ['clippy', 'browser'], 'its pictures come from there');
  assert.deepEqual(needed(['install/legion.sh']), ['scripts', 'e2e']);
});

test('a crate is built alone when it or one below it changes', () => {
  const alone = file => plan([file], graph).alone.split(' ').filter(Boolean);
  assert.deepEqual(alone('docs/legion/files.md'), []);
  assert.deepEqual(alone('crates/legion-net/tests/stream.rs'), ['legion-net']);
  const dependents = Object.keys(graph).filter(name => builtFrom(graph, [name]).has('legion-xfer'));
  for (const file of ['Cargo.toml', 'src/lib.rs']) assert.deepEqual(alone(`crates/legion-xfer/${file}`), dependents, file);
  assert.ok(dependents.length > 2);
});

test('the app is tried where a change can break it, and packed and updated where that is at stake', () => {
  const app = (...files) => Object.entries(appPlan(files, graph)).filter(([, value]) => value !== false && value !== '[]')
    .filter(([job, value]) => job !== 'keys' && (job !== 'distros' || value.includes('debian')))
    .map(([job, value]) => value === true || job === 'distros' ? job : `${job} ${JSON.parse(value).join('+')}`);
  const src = 'apps/legion-app/src-tauri';
  assert.deepEqual(app('docs/legion/files.md', 'crates/legion-link/tests/link.rs', 'apps/ui/test/browser.test.mjs', 'apps/ui/design/index.html', `${src}/deny.toml`), []);
  assert.deepEqual(app('crates/legion-tools/src/lib.rs', 'Cargo.lock'), ['rust']);
  assert.deepEqual(app('crates/legion-net/src/updates.rs'), ['rust', 'linux update']);
  assert.deepEqual(app('apps/ui/app.js'), ['rust']);
  const everywhere = ['rust', 'android', 'linux bundle', 'ios iphone', 'macos app', 'windows app'];
  assert.deepEqual(app('crates/legion-link/src/link.rs'), everywhere);
  assert.deepEqual(app(`${src}/src/content.rs`), everywhere);
  assert.deepEqual(app(`${src}/gen/android/app/build.gradle.kts`), ['rust', 'android', 'phone']);
  assert.deepEqual(app(`${src}/gen/apple/project.yml`), ['rust', 'ipa', 'ios iphone+ipad']);
  assert.deepEqual(app('scripts/legion-app-distro-test.sh'), ['linux bundle+update', 'distros']);
  // Another version of a crate can ask for more than the app's own code does.
  assert.deepEqual(app(`${src}/Cargo.lock`), ['rust', 'android', 'phone', 'ipa', ...everywhere.slice(2), 'distros']);
  for (const file of ['crates/legion-update/src/trust.rs', `${src}/src/updater/desktop.rs`]) {
    assert.deepEqual(app(file), ['rust', 'android', 'linux bundle+update', 'ios iphone', 'macos app+update', 'windows app+update'], file);
  }
  const all = ['rust', 'android', 'phone', 'ipa', 'linux bundle+update', 'ios iphone+ipad', 'macos bundle+update', 'windows bundle+update', 'distros'];
  assert.deepEqual(app('.github/workflows/legion-app.yml'), all);
});

test('main packs and updates the app for every change to it or to its node, and a run started by hand does everything', () => {
  const everything = appPlan(null, graph);
  assert.equal(everything.rust && everything.android, true);
  assert.deepEqual(JSON.parse(everything.macos), ['bundle', 'update']);
  assert.deepEqual(JSON.parse(appPlan(['.github/workflows/legion-app.yml'], graph).macos), ['bundle+update'], 'one macOS runner for a pull request');
  assert.deepEqual(appPlan(['crates/legion-link/src/link.rs'], graph, { main: true }), everything);
  assert.deepEqual(appPlan(['apps/ui/app.js'], graph, { main: true }), everything);
  assert.deepEqual(appPlan(['crates/legion-doors/src/lib.rs'], graph, { main: true }), everything);
  assert.equal(appPlan(['crates/legion-sync/src/engine.rs'], graph, { main: true }).macos, '[]', 'not part of the program yet');
  // A preview is for people to install, so the job that packs it must have done all of it.
  const preview = appPlan(null, graph, { preview: true });
  for (const system of ['linux', 'macos', 'windows']) assert.deepEqual(JSON.parse(preview[system]), ['bundle+update']);
  assert.deepEqual(JSON.parse(preview.ios), ['iphone', 'ipad']);
});

const HEAD = [['Cargo.lock', '1'], ['apps/ui/app.js', '2'], ['apps/legion-app/src-tauri/src/content.rs', '3'], ['apps/legion-app/src-tauri/tauri.conf.json', '4'],
  ['apps/legion-app/src-tauri/gen/apple/project.yml', '5'], ['apps/legion-app/src-tauri/gen/android/app/build.gradle.kts', '6'], ['crates/legion-net/src/lib.rs', '7'],
  ['crates/legion-sync/tests/simulator.rs', '8'], ['crates/legion-sync/src/engine.rs', '9'], ['docs/legion/files.md', '10'], ['install/legion.sh', '11']];
const ALL = HEAD.map(([file]) => file);
const now = (...changed) => HEAD.map(([file, blob]) => [file, changed.includes(file) ? `${blob} changed` : blob]);

test('a job that passed on an earlier push runs again only when a file that concerns it changed since', () => {
  const passed = new Set(Object.values(JSON.parse(plan(ALL, graph, { files: now(), passed: new Set() }, 'Linux').keys)));
  assert.equal(passed.size, 5);
  const again = (...changed) => Object.entries(plan(ALL, graph, { files: now(...changed), passed }, 'Linux')).filter(([, value]) => value === true).map(([job]) => job);
  assert.deepEqual(again(), ['scripts'], 'it runs beside the Rust tests and has no record');
  assert.deepEqual(again('docs/legion/files.md'), ['scripts']);
  assert.deepEqual(again('apps/ui/app.js'), ['scripts', 'browser']);
  assert.deepEqual(again('crates/legion-sync/tests/simulator.rs'), ['clippy', 'scripts', 'features']);
  assert.deepEqual(again('crates/legion-net/src/lib.rs'), ['clippy', 'scripts', 'features', 'e2e', 'browser']);
  assert.deepEqual(again('install/legion.sh'), ['scripts', 'e2e']);
  assert.deepEqual(again('Cargo.lock'), ['clippy', 'scripts', 'features', 'throughput', 'e2e', 'browser']);
  const crates = (...changed) => plan(ALL, graph, { files: now(...changed), passed }, 'Linux').alone;
  assert.equal(crates('apps/ui/app.js'), '');
  assert.match(crates('crates/legion-sync/tests/simulator.rs'), /legion-net/, 'all crates the pull request changes, not those of the last push');
  assert.equal(plan(ALL, graph, { files: now(), passed }, 'macOS').e2e, true, 'what passed on Linux says nothing about macOS');
});

test('the jobs of the app are left out the same way, each with all of its parts', () => {
  const app = (passed, ...changed) => appPlan(ALL, graph, { files: now(...changed), passed });
  const first = app(new Set());
  const keys = JSON.parse(first.keys);
  assert.deepEqual(Object.keys(keys).sort(), ['android', 'ios', 'ipa', 'linux-bundle', 'linux-update', 'macos-bundle+update', 'rust', 'windows-bundle', 'windows-update']);
  const passed = new Set(Object.values(keys));
  const again = (...changed) => Object.entries(app(passed, ...changed)).filter(([job, value]) => !['keys', 'distros', 'phone'].includes(job) && value !== false && value !== '[]')
    .map(([job, value]) => value === true ? job : `${job} ${JSON.parse(value).join(' ')}`);
  assert.deepEqual(again(), []);
  assert.deepEqual(again('docs/legion/files.md', 'crates/legion-sync/tests/simulator.rs'), []);
  assert.deepEqual(again('apps/ui/app.js'), ['rust']);
  const src = 'apps/legion-app/src-tauri';
  assert.deepEqual(again(`${src}/gen/apple/project.yml`), ['rust', 'ipa', 'ios iphone ipad']);
  assert.deepEqual(again(`${src}/gen/android/app/build.gradle.kts`), ['rust', 'android'], 'also where only the build for phones asks for it');
  assert.deepEqual(again(`${src}/src/content.rs`), ['rust', 'android', 'linux bundle', 'ios iphone ipad', 'macos bundle+update', 'windows bundle']);
  // One that failed left nothing behind.
  passed.delete(keys['linux-update']);
  assert.deepEqual(again(), ['linux update']);
});

test('a workflow with a list of paths goes by that list', () => {
  const workflow = "on:\n  push:\n    paths:\n      - docs/**\n  pull_request:\n    paths:\n      - Cargo.lock\n      - crates/**\n      # Not in the program.\n      - '!crates/*/tests/**'\n      - install/**\n  workflow_dispatch:\n";
  const jobs = (passed, ...changed) => listedPlan('two', workflow, ['cmd', 'powershell'], { files: now(...changed), passed: new Set(passed) });
  const { cmd, powershell } = JSON.parse(jobs([]).keys);
  assert.notEqual(cmd, powershell);
  assert.equal(jobs([]).jobs, '["cmd","powershell"]');
  assert.equal(jobs([cmd]).jobs, '["powershell"]');
  assert.equal(jobs([cmd, powershell], 'apps/ui/app.js', 'docs/legion/files.md', 'crates/legion-sync/tests/simulator.rs').jobs, '[]');
  for (const file of ['Cargo.lock', 'crates/legion-net/src/lib.rs', 'install/legion.sh']) assert.equal(jobs([cmd, powershell], file).jobs, '["cmd","powershell"]', file);
  assert.deepEqual(listedPlan('two', workflow, ['cmd']), { jobs: '["cmd"]', keys: '{}' }, 'outside a pull request');
});

test('only a pull request asks what passed before, and only for itself', () => {
  assert.deepEqual(passedBefore('.', { GITHUB_EVENT_NAME: 'push' }, () => assert.fail('asked')), { files: null, passed: new Set() });
  const env = { GITHUB_EVENT_NAME: 'pull_request', GITHUB_REPOSITORY: 'owner/name', GITHUB_REF: 'refs/pull/7/merge' };
  const tree = ['100644 blob abc\tCargo.lock', '100755 blob def\ta file', ''].join('\0');
  const answer = ask => (command, args) => command === 'git' ? tree : ask(args[1]);
  const before = passedBefore('.', env, answer(query => {
    assert.match(query, /^repos\/owner\/name\/actions\/caches\?key=passed-&ref=refs\/pull\/7\/merge&/);
    return 'passed-one-1\npassed-two-2\n';
  }));
  assert.deepEqual(before, { files: [['Cargo.lock', '100644 blob abc'], ['a file', '100755 blob def']], passed: new Set(['passed-one-1', 'passed-two-2']) });
  const refused = passedBefore('.', env, answer(() => { throw new Error('HTTP 403'); }));
  assert.equal(refused.passed.size, 0, 'without an answer everything runs');
  assert.equal(refused.files.length, 2);
});
