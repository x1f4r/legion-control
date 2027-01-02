import assert from 'node:assert/strict';
import test from 'node:test';
import { canDropInto, sendWithinMachine } from '../files-local.js';

const file = (path) => ({ path, name: path.split('/').pop(), kind: 'file' });

test('moving several items reports what moved, what failed and which folders changed', async () => {
  const calls = [];
  const changes = [];
  const result = await sendWithinMachine({
    machine: 'tower',
    items: [file('/home/me/a.txt'), file('/home/me/b.txt'), file('/home/me/Docs/c.txt')],
    targetDir: '/home/me/Docs',
    isMove: true,
    link: {
      call: async (tool, args, opts) => {
        calls.push([tool, args, opts]);
        if (args.from.endsWith('b.txt')) throw { code: 'conflict', message: 'exists' };
      },
    },
    folderChanges: { changed: (machine, dir, opts) => changes.push([dir, opts.throttle]) },
  });
  assert.deepEqual(calls[0], [
    'fs.move',
    { from: '/home/me/a.txt', to: '/home/me/Docs/a.txt' },
    { on: 'tower' },
  ]);
  assert.equal(calls.length, 2, 'An item already in the folder is not asked for');
  assert.deepEqual(result.moved, [{ from: '/home/me/a.txt', to: '/home/me/Docs/a.txt', kind: 'file' }]);
  assert.equal(result.tone, 'error');
  assert.match(result.message, /^Moved 1 of 2 items to Docs\./);
  assert.deepEqual(changes.slice(-2), [['/home/me/Docs', false], ['/home/me', false]]);
});

test('a lost answer is not told as a failure, and the folders are looked at again', async () => {
  const changes = [];
  const result = await sendWithinMachine({
    machine: 'tower',
    items: [file('/home/me/a.txt')],
    targetDir: '/home/me/Docs',
    isMove: true,
    link: {
      call: async () => {
        throw { code: 'unreachable', message: 'Could not reach the server.', machine: null };
      },
    },
    folderChanges: { changed: (machine, dir) => changes.push(dir) },
  });
  assert.match(result.message, /^a\.txt may not have been moved\. Can't reach tower right now\.$/);
  assert.deepEqual(changes, ['/home/me/Docs', '/home/me']);
});

test('a folder takes a drop only when that would change something', () => {
  const folder = { path: '/home/me/Films', name: 'Films', kind: 'dir' };
  assert.equal(canDropInto('/home/me/Docs', [folder]), true);
  assert.equal(canDropInto('/home/me/Films', [folder]), false);
  assert.equal(canDropInto('/home/me/Films/Old', [folder]), false);
  assert.equal(canDropInto('/home/me/Films 2', [folder]), true);
  assert.equal(canDropInto('/home/me', [folder]), false);
  assert.equal(canDropInto('C:\\Users\\me\\Films\\Old', [{ path: 'C:\\Users\\me\\Films', kind: 'dir' }]), false);
  assert.equal(canDropInto('c:/users/me', [{ path: 'C:\\Users\\me\\Films', kind: 'dir' }]), false);
  // To Unix this is another folder beside Films, not one inside it.
  assert.equal(canDropInto('/home/me/Films\\Old', [folder]), true);
  assert.equal(canDropInto('/home/me/Docs', []), false);
});
