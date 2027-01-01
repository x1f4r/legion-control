import assert from 'node:assert/strict';
import test from 'node:test';
import { runMeta } from '../../views/command.js';
import { projectFacts } from '../../views/projects.js';
import { orderServices } from '../../views/services.js';

test('a failed service comes first, and the order then holds while states change', () => {
  const svc = (name, state) => ({ name, scope: 'system', state });
  const first = orderServices([svc('a', 'active'), svc('b', 'failed'), svc('c', 'inactive')]);
  assert.deepEqual(first.map((s) => s.name), ['b', 'a', 'c']);
  const later = orderServices([svc('a', 'failed'), svc('b', 'active'), svc('c', 'inactive')], first);
  assert.deepEqual(later.map((s) => s.name), ['b', 'a', 'c'], 'No row moves under the pointer');
});

test('a project says its branch, its changes and its folder, or where else it is', () => {
  assert.equal(
    projectFacts({ present: true, path: '~/src/site', status: { git: { branch: 'main', changed: 2, staged: 1 } } }),
    'main, 3 changed, ~/src/site',
  );
  assert.equal(projectFacts({ present: false, elsewhere: ['tower', 'pi'] }), 'On tower, pi');
  assert.equal(projectFacts({ present: false }), 'Not on this machine');
});

test('a finished command says how it ended only when that is news', () => {
  const done = { status: 'succeeded', exitCode: 0, durationMs: 1500 };
  assert.doesNotMatch(runMeta(done, false), /exit|Failed/);
  const failed = { ...done, status: 'failed', exitCode: 2 };
  assert.match(runMeta(failed, false), /^Failed, /);
  assert.match(runMeta(failed, true), /^exit 2, /);
  const killed = { ...done, status: 'failed', exitCode: null, signal: 9 };
  assert.match(runMeta(killed, false), /^Failed, /);
  assert.match(runMeta(killed, true), /^signal 9, /);
});
