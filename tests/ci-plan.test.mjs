import assert from 'node:assert/strict';
import path from 'node:path';
import test from 'node:test';
import { builtFrom, changedFiles, crateGraph, plan } from '../scripts/ci-plan.mjs';

const graph = crateGraph(path.resolve(import.meta.dirname, '..'));
const needed = files => Object.entries(plan(files, graph)).filter(([, value]) => value === true).map(([job]) => job);

test('every job runs on main and when a change can reach all of them', () => {
  const all = plan(null, graph);
  assert.ok(Object.entries(all).every(([job, value]) => value === (job === 'alone' ? Object.keys(graph).join(' ') : true)), JSON.stringify(all));
  assert.equal(changedFiles('.', { GITHUB_EVENT_NAME: 'push' }), null);
  for (const file of ['Cargo.lock', 'Cargo.toml', 'rust-toolchain.toml', 'crates/clippy.toml', 'scripts/ci-plan.mjs']) {
    assert.deepEqual(plan([file], graph), all, file);
  }
});

test('a pull request runs what its files are part of', () => {
  assert.ok(builtFrom(graph, ['legion-cli']).has('legion-proto'), 'dependencies of dependencies count');
  assert.deepEqual(needed(['docs/legion/files.md', 'crates/legion-sync/README.md']), []);
  assert.deepEqual(needed(['crates/legion-sync/src/engine.rs']), ['throughput']);
  assert.deepEqual(needed(['crates/legion-sync/tests/simulator.rs']), []);
  assert.deepEqual(needed(['crates/legion-net/tests/stream.rs']), ['features']);
  assert.deepEqual(needed(['crates/legion-proto/src/lib.rs']), ['features', 'throughput', 'browser']);
  assert.deepEqual(needed(['apps/ui/app.js']), ['scripts', 'browser']);
  assert.deepEqual(needed(['install/legion.sh']), ['scripts']);
});

test('a crate is built alone when it changes, and when a manifest below it does', () => {
  const alone = file => plan([file], graph).alone.split(' ').filter(Boolean);
  assert.deepEqual(alone('docs/legion/files.md'), []);
  assert.deepEqual(alone('crates/legion-net/src/lib.rs'), ['legion-net']);
  const dependents = Object.keys(graph).filter(name => builtFrom(graph, [name]).has('legion-xfer'));
  assert.deepEqual(alone('crates/legion-xfer/Cargo.toml'), dependents);
  assert.ok(dependents.length > 2);
});
