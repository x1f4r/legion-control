import assert from 'node:assert/strict';
import path from 'node:path';
import test from 'node:test';
import { appPlan, builtFrom, changedFiles, crateGraph, plan } from '../scripts/ci-plan.mjs';

const graph = crateGraph(path.resolve(import.meta.dirname, '..'));
const needed = files => Object.entries(plan(files, graph)).filter(([, value]) => value === true).map(([job]) => job);

test('every job runs on main and when a change can reach all of them', () => {
  const all = plan(null, graph);
  assert.ok(Object.entries(all).every(([job, value]) => value === (job === 'alone' ? Object.keys(graph).join(' ') : true)), JSON.stringify(all));
  assert.equal(changedFiles('.', { GITHUB_EVENT_NAME: 'push' }), null);
  for (const file of ['Cargo.lock', 'Cargo.toml', 'rust-toolchain.toml', 'crates/clippy.toml', 'scripts/ci-plan.mjs', 'scripts/check-rust-tests.mjs', '.github/actions/rust/action.yml']) {
    assert.deepEqual(plan([file], graph), all, file);
  }
});

test('a pull request runs what its files are part of', () => {
  assert.ok(builtFrom(graph, ['legion-cli']).has('legion-proto'), 'dependencies of dependencies count');
  assert.deepEqual(needed(['docs/legion/files.md', 'crates/legion-sync/README.md']), []);
  assert.deepEqual(needed(['crates/legion-sync/src/engine.rs']), ['throughput']);
  assert.deepEqual(needed(['crates/legion-sync/tests/simulator.rs']), []);
  assert.deepEqual(needed(['crates/legion-net/tests/stream.rs']), ['features']);
  assert.deepEqual(needed(['crates/legion-proto/src/lib.rs']), ['features', 'throughput', 'e2e', 'browser']);
  assert.deepEqual(needed(['apps/ui/app.js']), ['scripts', 'browser']);
  assert.deepEqual(needed(['crates/legion-tools/tests/fixtures/pictures/one.heic']), ['browser'], 'its pictures come from there');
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
    .filter(([job, value]) => job !== 'distros' || value.includes('debian'))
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
