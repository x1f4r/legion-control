import assert from 'node:assert/strict';
import test from 'node:test';
import { createIncoming } from '../../link/incoming.js';
import { readFiles } from '../file-drop.js';

/** An upload queue that records what it is asked and lets the test set each state. */
function fakeUploads() {
  const items = [];
  const asked = [];
  return {
    items,
    asked,
    async upload({ machine, dir, files }) {
      const ids = files.map((file) => {
        items.push({ id: `u${items.length}`, machine, dir, name: file.path, state: 'running' });
        return items.at(-1).id;
      });
      return { id: ids[0], ids, batch: `b${items.length}`, count: ids.length };
    },
    transfers: async () => items.map((item) => ({ ...item })),
    async transferControl(id, action) {
      asked.push(`${action} ${id}`);
      const item = items.find((each) => each.id === id);
      item.state = action === 'cancel' ? 'cancelled' : 'running';
    },
  };
}

const named = (name, size = 3) => ({ file: new File([new Uint8Array(size)], name, { type: 'image/png' }), path: name });

function setup(hash = '#/files/tower/~/Photos') {
  const uploads = fakeUploads();
  const incoming = createIncoming({ uploads, hash: () => hash, mayNotify: () => false });
  let shown = 0;
  incoming.share.watch(() => (shown += 1));
  return { uploads, ...incoming, shown: () => shown };
}

test('dropped files wait for the share screen, with the open folder as where they most likely go', async () => {
  const { offer, share, shown } = setup();
  assert.equal(share.ownFiles, true);
  assert.equal(await share.pending(), null);
  offer([]);
  assert.equal(shown(), 0);
  offer([named('a.png'), named('b.png', 4)]);
  assert.equal(shown(), 1);
  const held = await share.pending();
  assert.deepEqual(
    [held.kind, held.count, held.totalBytes, held.shortcutMachine, held.shortcutDir, held.sent],
    ['files', 2, 7, 'tower', '~/Photos', null],
  );
  assert.deepEqual(held.items[0], { name: 'a.png', size: 3, mime: 'image/png' });
  const elsewhere = setup('#/machines');
  elsewhere.offer([named('a.png')]);
  assert.equal((await elsewhere.share.pending()).shortcutMachine, null);
});

test('sending again to the same place resumes what failed, and to another place starts over', async () => {
  const { uploads, offer, share } = setup();
  offer([named('a.png'), named('b.png')]);
  const { id } = await share.pending();
  const first = await share.send({ id, machine: 'tower', dir: '~' });
  assert.deepEqual([first.ids, first.count, first.notifications], [['u0', 'u1'], 2, false]);
  uploads.items[0].state = 'done';
  uploads.items[1].state = 'failed';
  const again = await share.send({ id, machine: 'tower', dir: '~' });
  assert.deepEqual(again.ids, first.ids);
  assert.deepEqual(uploads.asked, ['resume u1']);
  const other = await share.send({ id, machine: 'pi', dir: '~' });
  assert.deepEqual(other.ids, ['u2', 'u3']);
  assert.deepEqual(uploads.asked, ['resume u1', 'cancel u1']);
});

test('discard stops what is unfinished, and a later share is another one', async () => {
  const { uploads, offer, share } = setup();
  offer([named('a.png'), named('trip')]);
  const { id } = await share.pending();
  await share.send({ id, machine: 'tower', dir: '~' });
  Object.assign(uploads.items[1], { state: 'failed', unsent: { count: 1, total: 3 } });
  await share.discard('web-99');
  assert.ok(await share.pending());
  await share.discard(id);
  assert.deepEqual(uploads.items.map((item) => item.state), ['cancelled', 'failed']);
  assert.equal(await share.pending(), null);
  await assert.rejects(share.send({ id, machine: 'tower', dir: '~' }), (err) => err.code === 'not_found');
});

test('a drop while another share is being sent changes nothing about that one', async () => {
  const { uploads, offer, share } = setup();
  offer([named('one')]);
  const { id } = await share.pending();
  const sending = share.send({ id, machine: 'tower', dir: '~' });
  offer([named('two')]);
  const sent = await sending;
  assert.deepEqual(uploads.items.map((item) => item.name), ['one']);
  assert.deepEqual(sent.ids, ['u0']);
  const next = await share.pending();
  assert.deepEqual([next.items[0].name, next.sent], ['two', null]);
});

test('a drop while the last share is put away stays', async () => {
  const { offer, share } = setup();
  offer([named('one')]);
  const { id } = await share.pending();
  const away = share.discard(id);
  offer([named('two')]);
  await away;
  assert.equal((await share.pending())?.items[0].name, 'two');
});

for (const [name, letGo] of [
  ['put away', ({ share }, id) => share.discard(id)],
  ['let go at sign-out', ({ clear }) => clear()],
]) {
  test(`a share ${name} before its files were queued sends nothing`, async () => {
    const all = setup();
    const { uploads, offer, share } = all;
    offer([named('one')]);
    const { id } = await share.pending();
    const sending = share.send({ id, machine: 'tower', dir: '~' });
    const refused = assert.rejects(sending, { code: 'not_found' });
    await letGo(all, id);
    await refused;
    assert.deepEqual(uploads.items, []);
  });
}

test('a folder that was still being read is not offered to whoever signs in next', async () => {
  const { expect, clear, share } = setup();
  const slow = expect();
  clear();
  slow([named('one')]);
  assert.equal(await share.pending(), null);
  const older = expect();
  const newer = expect();
  newer([named('new')]);
  older([named('old')]);
  assert.equal((await share.pending()).items[0].name, 'new');
});

test('what cannot be read of a drop is named, and the rest is offered', async () => {
  const gone = (ok, fail) => fail(new Error('gone'));
  const file = (name, give = (ok) => ok(new File(['x'], name))) => ({ name, isFile: true, file: give });
  const folder = (name, children) => ({
    name,
    isDirectory: true,
    createReader: () => ({ readEntries: children ? (ok) => ok(children.splice(0, 1)) : gone }),
  });
  const drop = (...entries) => ({
    items: entries.map((entry) => ({ kind: 'file', webkitGetAsEntry: () => entry, getAsFile: () => null })),
  });
  const { offer, share, shown } = setup();
  const some = await readFiles(drop(folder('trip', [file('a'), folder('locked'), file('b', gone), file('c')])));
  offer(some.files, some.unread);
  const held = await share.pending();
  assert.deepEqual([held.count, held.totalBytes, held.skipped, held.unread], [1, 2, 2, ['trip/locked', 'trip/b']]);
  assert.equal(held.items[0].folder, true);
  const none = await readFiles(drop(folder('locked')));
  offer(none.files, none.unread);
  assert.equal(shown(), 2);
  assert.equal((await share.pending()).count, 0);
});
