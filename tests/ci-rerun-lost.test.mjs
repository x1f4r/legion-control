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

test('a run for a commit that a newer one replaced stays as it is', () => {
  const run = { event: 'pull_request', workflow_id: 1, head_branch: 'fix', head_sha: 'a', head_repository: { id: 7 }, run_number: 5 };
  const newer = { ...run, head_sha: 'b', run_number: 6 };
  assert.equal(replaced(run, [run, newer]), true);
  assert.equal(replaced(newer, [run, newer]), false);
  for (const other of [{ workflow_id: 2 }, { head_branch: 'main' }, { head_repository: { id: 8 } }, { event: 'push' }]) {
    assert.equal(replaced(run, [run, { ...newer, ...other }]), false);
  }
  // The same commit in another pull request of the branch, whose runs do not cancel this one.
  assert.equal(replaced(run, [run, { ...newer, head_sha: 'a' }]), false);
  // The fork is gone.
  assert.equal(replaced({ ...run, head_repository: null }, [{ ...newer, head_repository: { id: null } }]), true);
  // Runs on main do not cancel each other, and each commit there counts.
  assert.equal(replaced({ ...run, event: 'push' }, [{ ...newer, event: 'push' }]), false);
});
