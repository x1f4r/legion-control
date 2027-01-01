import assert from 'node:assert/strict';
import test from 'node:test';
import { lost, replaced } from '../scripts/ci-rerun-lost.mjs';

const job = (name, conclusion, steps = [{}], messages = []) => ({ name, conclusion, steps, messages });
const without = name => job(name, 'cancelled', [], [
  'The job was not acquired by Runner of type hosted even after multiple attempts',
  'Due to capacity constraints, jobs targeting macOS arm64 runners may experience longer queue times.',
]);
const fine = [job('Linux', 'success'), job('Windows', 'skipped', [])];

test('jobs that never got a machine run again', () => {
  assert.deepEqual(lost([...fine, without('macOS'), without('iPhone')]), ['macOS', 'iPhone']);
});

test('a run with any other failure is left alone', () => {
  assert.deepEqual(lost(fine), []);
  assert.deepEqual(lost([...fine, without('macOS'), job('Linux', 'failure')]), []);
  // Cancelled by hand or by a newer push: it has no steps either.
  assert.deepEqual(lost([...fine, without('macOS'), job('iPhone', 'cancelled', [])]), []);
  // The machine was lost halfway, which a program that eats all its memory also causes.
  assert.deepEqual(lost([job('macOS', 'failure', [{}], ['The hosted runner lost communication with the server.'])]), []);
});

test('a run that a newer one of the same pull request replaced stays as it is', () => {
  const run = { event: 'pull_request', workflow_id: 1, head_branch: 'fix', head_repository: { id: 7 }, run_number: 5 };
  assert.equal(replaced(run, [run, { ...run, run_number: 6 }]), true);
  assert.equal(replaced(run, [run, { ...run, run_number: 4 }]), false);
  for (const other of [{ workflow_id: 2 }, { head_branch: 'main' }, { head_repository: { id: 8 } }, { event: 'push' }]) {
    assert.equal(replaced(run, [run, { ...run, run_number: 6, ...other }]), false);
  }
  // Runs on main do not cancel each other, and each commit there counts.
  const push = { ...run, event: 'push', head_branch: 'main' };
  assert.equal(replaced(push, [push, { ...push, run_number: 6 }]), false);
});
