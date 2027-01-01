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
  // One branch, two pull requests: each has a run for the commit, until the next push.
  const two = { ...run, pull_requests: [{ number: 1 }, { number: 2 }], head_sha: 'a' };
  assert.equal(replaced(two, [two, { ...two, run_number: 6 }]), false);
  assert.equal(replaced(two, [two, { ...two, run_number: 7, head_sha: 'b' }]), true);
  // Closed and opened again, or from a fork, where GitHub names no pull request.
  for (const pull_requests of [[{ number: 1 }], [], undefined]) {
    const one = { ...two, pull_requests };
    assert.equal(replaced(one, [one, { ...one, run_number: 6 }]), true);
  }
  // Runs on main do not cancel each other, and each commit there counts.
  const push = { ...run, event: 'push', head_branch: 'main' };
  assert.equal(replaced(push, [push, { ...push, run_number: 6 }]), false);
});
