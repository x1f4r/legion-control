import assert from 'node:assert/strict';
import test from 'node:test';
import { lost } from '../scripts/ci-rerun-lost.mjs';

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
