import assert from 'node:assert/strict';
import test from 'node:test';
import { createIncoming } from '../../link/incoming.js';
import { uploadsEndedText } from '../../link/browser-door.js';
import { createUploads, groupUploads, numberedName, windowsName } from '../../link/uploads.js';
import { deviceTransferProblem, formatDeviceTransferTitle, formatPastTransferLine } from '../activity.js';
import { deriveSendState, shareView } from '../share.js';

const MIB = 1024 * 1024;

// What fits an answer of 1 MiB as base64, which is all a machine reads at a time.
const MAX_READ_BYTES = 768 * 1024 - 384;

/**
 * A machine with the tools an upload uses. `hooks.before` and `hooks.after` lose answers, and
 * `hooks.old` makes it an older Legion, without `expect_size` and with `invalid_args` for a folder.
 * It refuses the names its system does, and a new file whose name leaves no room for a machine's own.
 * With `hooks.merges` its disk takes names for one that differ only in case or in how they spell a letter.
 */
function fakeMachine(hooks = {}, os = 'linux') {
  const files = new Map();
  const dirs = new Set(['~']);
  const calls = [];
  const fail = (code) => {
    throw { code, message: code };
  };
  const check = (path, room = 255) => {
    const names = path.split(/[\\/]/).slice(1);
    if (os === 'windows' && names.some((name) => /[:*?"<>|]|[. ]$|^(aux|con|nul)(\.|$)/i.test(name))) fail('invalid_args');
    if (names.some((name, i) => Buffer.byteLength(name) > (i === names.length - 1 ? room : 255))) fail('failed');
  };
  const folded = (path) => path.normalize('NFD').toLowerCase();
  /** `path` as the disk spells what there is of it. */
  const onDisk = (path) => {
    if (!hooks.merges || !path) return path;
    const there = [...files.keys(), ...dirs].find((name) => folded(name) === folded(path));
    const cut = path.lastIndexOf('/');
    return there ?? (cut > 0 ? onDisk(path.slice(0, cut)) + path.slice(cut) : path);
  };
  const tools = {
    'meta.version': () => ({ os }),
    'fs.write'({ path, content, mode, expect_size }) {
      const bytes = Buffer.from(content, 'base64');
      check(path, mode === 'create' ? 214 : 255);
      if (expect_size !== undefined) {
        if (hooks.old) fail('invalid_args');
        if (!files.has(path) && expect_size > 0) fail('not_found');
        if ((files.get(path)?.length ?? 0) !== expect_size) fail('conflict');
      }
      if (dirs.has(path)) fail(mode === 'create' && !hooks.old ? 'exists' : 'invalid_args');
      if (mode === 'create' && files.has(path)) fail('exists');
      files.set(path, mode === 'append' ? Buffer.concat([files.get(path) || Buffer.alloc(0), bytes]) : bytes);
      return { path, size: files.get(path).length };
    },
    'fs.list'({ path, limit, offset = 0 }) {
      if (!dirs.has(path)) fail('not_found');
      const all = [...files].filter(([name]) => name.slice(0, name.lastIndexOf('/')) === path);
      const entries = all.slice(offset, offset + limit).map(([name, { length }]) => ({ name: name.slice(path.length + 1), size: length }));
      return { entries, truncated: offset + entries.length < all.length };
    },
    'fs.stat'({ path }) {
      check(path);
      if (dirs.has(path)) return { path, kind: 'dir', size: 4096 };
      return files.has(path) ? { path, kind: 'file', size: files.get(path).length } : fail('not_found');
    },
    'fs.read'({ path, offset = 0, length }) {
      if (!files.has(path)) fail('not_found');
      return { size: files.get(path).length, content: files.get(path).subarray(offset, offset + Math.min(length, MAX_READ_BYTES)).toString('base64') };
    },
    'fs.move'({ from, to }) {
      check(to);
      if (!files.has(from) && !dirs.has(from)) fail('not_found');
      if (files.has(to) || dirs.has(to)) fail('exists');
      if (dirs.delete(from)) {
        dirs.add(to);
        return {};
      }
      files.set(to, files.get(from));
      files.delete(from);
      return {};
    },
    'fs.mkdir'({ path, parents }) {
      check(path);
      if ((dirs.has(path) && !parents) || files.has(path)) fail('exists');
      for (let at = path.length; at > 0 && !dirs.has(path.slice(0, at)); at = path.lastIndexOf('/', at - 1)) dirs.add(path.slice(0, at));
      return {};
    },
    'fs.remove'({ path }) {
      if (!files.delete(path) && !dirs.delete(path)) fail('not_found');
      return {};
    },
  };
  for (const [name, tool] of Object.entries(tools)) {
    tools[name] = ({ ...args }) => {
      for (const each of ['path', 'from', 'to']) if (args[each]) args[each] = onDisk(args[each]);
      return tool(args);
    };
  }
  async function call(tool, args, options) {
    const seen = { tool, args, on: options.on, number: calls.filter((c) => c.tool === tool).length + 1 };
    calls.push(seen);
    await hooks.before?.(seen);
    const result = tools[tool](args);
    await hooks.after?.(seen);
    return result;
  }
  return { files, dirs, calls, call, tools };
}

const bytesOf = (size, seed = 1) => {
  const bytes = new Uint8Array(size);
  for (let i = 0, x = seed; i < size; i += 1) {
    x = (x * 1103515245 + 12345) & 0x7fffffff;
    bytes[i] = x >> 16;
  }
  return bytes;
};
const fileOf = (name, bytes) => new File([bytes], name);
const offline = { code: 'unreachable', message: 'Could not reach the server.' };

function start(machine, options = {}) {
  const uploads = createUploads({ call: machine.call, wait: async () => {}, ...options });
  const settled = (id, states = ['done', 'failed', 'cancelled']) =>
    new Promise((resolve) => {
      const look = (list) => {
        const item = list.find((each) => each.id === id);
        if (!item || !states.includes(item.state)) return;
        stop();
        resolve(item);
      };
      const stop = uploads.onTransferEvent(look);
      uploads.transfers().then(look);
    });
  return { uploads, settled };
}

test('numberedName keeps the extension and leaves dotfiles and folders whole', () => {
  assert.equal(numberedName('a.tar.gz', 1), 'a.tar.gz');
  assert.equal(numberedName('photo.jpg', 2), 'photo (2).jpg');
  assert.equal(numberedName('.env', 2), '.env (2)');
  assert.equal(numberedName('v1.2', 3, { folder: true }), 'v1.2 (3)');
});

test('a name no machine could store is cut, with its extension and number', () => {
  const long = `${'日'.repeat(100)}.jpg`;
  assert.equal(numberedName(long, 1), `${'日'.repeat(83)}.jpg`);
  assert.equal(numberedName(long, 2), `${'日'.repeat(82)} (2).jpg`);
  assert.equal(Buffer.byteLength(numberedName('😀'.repeat(90), 12)), 252 - 4 + 5);
  const fits = `${'a'.repeat(251)}.jpg`;
  assert.equal(numberedName(fits, 1), fits);
});

test('windowsName changes only what Windows refuses', () => {
  for (const [name, safe] of [
    ['Scan 10:20.pdf', 'Scan 10_20.pdf'],
    ['a\\b?*"<>|.txt', 'a_b______.txt'],
    ['ends with a dot.', 'ends with a dot_'],
    ['space ', 'space_'],
    ['aux.c', '_aux.c'],
    ['COM1', '_COM1'],
    ['nul .txt', '_nul .txt'],
    ['auxiliary.c', 'auxiliary.c'],
    ['.env', '.env'],
    ['über 日本 😀.txt', 'über 日本 😀.txt'],
  ]) {
    assert.equal(windowsName(name), safe);
  }
});

test('groupUploads makes one row per loose file and per folder, and refuses paths that climb', () => {
  const a = fileOf('a.txt', bytesOf(1));
  const groups = groupUploads([
    a,
    { file: a, path: 'trip/day 1/a.txt' },
    { file: a, path: 'trip/b.txt' },
    { path: 'trip/empty/' },
    { path: 'alone/' },
    { file: a, path: '../evil/a.txt' },
    { file: a, path: 'trip/../../evil.txt' },
    // As Chrome gives a file "a\\b.txt" of a chosen folder.
    Object.assign(fileOf('a\\b.txt', bytesOf(1)), { webkitRelativePath: 'trip/day 2/a/b.txt' }),
  ]);
  assert.deepEqual(
    groups.map((g) => [g.name, g.folder, g.files.map((f) => f.parts.join('/')), g.dirs?.map((d) => d.parts.join('/'))]),
    [
      ['a.txt', false, [''], undefined],
      ['trip', true, ['day 1/a.txt', 'b.txt', 'day 2/a\\b.txt'], ['empty']],
      ['alone', true, [], []],
    ],
  );
});

test('a small file is one create call, and a taken name is numbered instead of overwritten', async () => {
  const machine = fakeMachine();
  machine.files.set('~/a.txt', Buffer.from('mine'));
  const { uploads, settled } = start(machine);
  const { id, count } = await uploads.upload({ machine: 'tower', dir: '~', files: [fileOf('a.txt', bytesOf(10))] });
  const item = await settled(id);
  assert.equal(count, 1);
  assert.equal(item.state, 'done');
  assert.equal(item.path, '~/a (2).txt');
  assert.equal(item.bytes_done, 10);
  assert.equal(machine.files.get('~/a.txt').toString(), 'mine');
  assert.deepEqual(machine.files.get('~/a (2).txt'), Buffer.from(bytesOf(10)));
  assert.ok(machine.calls.every((c) => c.on === 'tower'));
});

test('a small file gets a number beside a folder of its name, also on an older machine', async () => {
  for (const old of [false, true]) {
    const machine = fakeMachine({ old });
    machine.dirs.add('~/notes');
    const { uploads, settled } = start(machine);
    const { id } = await uploads.upload({ machine: 'tower', dir: '~', files: [fileOf('notes', bytesOf(10))] });
    const item = await settled(id);
    assert.deepEqual([item.error, item.path], [null, '~/notes (2)'], `old: ${old}`);
  }
});

test('an empty file arrives', async () => {
  const machine = fakeMachine();
  const { uploads, settled } = start(machine);
  const { id } = await uploads.upload({ machine: 'tower', dir: 'C:\\Users\\me', files: [fileOf('e', bytesOf(0))] });
  assert.equal((await settled(id)).state, 'done');
  assert.equal(machine.files.get('C:\\Users\\me\\e').length, 0);
});

test('a large file grows in a hidden partial file and takes its name only when it is whole', async () => {
  const machine = fakeMachine();
  const bytes = bytesOf(7 * MIB + 3);
  const { uploads, settled } = start(machine);
  const { id } = await uploads.upload({ machine: 'tower', dir: '/home/me', files: [fileOf('film.mkv', bytes)] });
  const item = await settled(id);
  assert.equal(item.error, null);
  assert.deepEqual([...machine.files.keys()], ['/home/me/film.mkv']);
  assert.ok(machine.files.get('/home/me/film.mkv').equals(Buffer.from(bytes)));
  const writes = machine.calls.filter((c) => c.tool === 'fs.write');
  assert.ok(writes.length > 1);
  assert.ok(writes.every((c) => /^\/home\/me\/\.legion-put-[0-9a-f]{16}\.legion-part$/.test(c.args.path)));
  // The door refuses a request body over 4 MiB.
  assert.ok(writes.every((c) => JSON.stringify(c.args).length < 4 * MIB - 1024));
});

test('a lost answer never sends bytes twice, whether or not the piece arrived', async () => {
  for (const when of ['before', 'after']) {
    const machine = fakeMachine({
      [when](c) {
        if ((c.tool === 'fs.write' && c.number === 2) || (c.tool === 'fs.move' && c.number === 1)) throw offline;
      },
    });
    const bytes = bytesOf(5 * MIB);
    const { uploads, settled } = start(machine);
    const { id } = await uploads.upload({ machine: 'tower', dir: '~', files: [fileOf('film.mkv', bytes)] });
    const item = await settled(id);
    assert.equal(item.error, null, when);
    assert.deepEqual([...machine.files.keys()], ['~/film.mkv'], when);
    assert.ok(machine.files.get('~/film.mkv').equals(Buffer.from(bytes)), when);
  }
});

test('a piece that arrives late, at any time, never gets into the file', async () => {
  for (const old of [false, true]) {
    // The first piece is lost, and lands after as many further calls as `after` says, or in the end.
    for (const after of [1, 2, 3, 4, 5, Infinity]) {
      const what = `${old ? 'old' : 'new'} ${after}`;
      let late = null;
      let since = 0;
      const land = () => {
        try {
          machine.tools['fs.write'](late);
        } catch {
          // Refused, and nobody hears of it.
        }
        late = null;
      };
      const machine = fakeMachine({
        old,
        before(c) {
          const piece = c.tool === 'fs.write' && (!old || c.args.expect_size === undefined);
          if (piece && late === null && since === 0) {
            late = c.args;
            throw offline;
          }
          if (late && (since += 1) === after) land();
        },
      });
      const bytes = bytesOf(5 * MIB);
      const { uploads, settled } = start(machine);
      const { id } = await uploads.upload({ machine: 'tower', dir: '~', files: [fileOf('film.mkv', bytes)] });
      const item = await settled(id);
      if (late) land();
      assert.equal(item.error, null, what);
      assert.ok(machine.files.get('~/film.mkv').equals(Buffer.from(bytes)), what);
    }
  }
});

test('a small file is known again although a machine reads less than all of it at a time', async () => {
  const machine = fakeMachine({
    after(c) {
      if (c.tool === 'fs.write' && c.number === 1) throw offline;
    },
  });
  const { uploads, settled } = start(machine);
  const { id } = await uploads.upload({ machine: 'tower', dir: '~', files: [fileOf('a.jpg', bytesOf(900_000))] });
  assert.equal((await settled(id)).path, '~/a.jpg');
  assert.deepEqual([...machine.files.keys()], ['~/a.jpg']);
});

test('the uploads of a share that is still held stay listed, so that Retry finds them', async () => {
  let refuse = true;
  const machine = fakeMachine({
    before(c) {
      if (refuse && c.args.path === '~/held') throw { code: 'denied', message: 'No.' };
    },
  });
  let held = null;
  const { uploads, settled } = start(machine, { isHeld: (batch) => batch === held });
  const many = (from, count) => Array.from({ length: count }, (_, i) => fileOf(String(from + i), bytesOf(1)));
  const share = await uploads.upload({ machine: 'tower', dir: '~', files: [fileOf('held', bytesOf(1))] });
  held = share.batch;
  await settled(share.id);
  for (const files of [many(0, 51), many(100, 1), many(200, 1)]) {
    const { ids } = await uploads.upload({ machine: 'tower', dir: '~', files });
    for (const id of ids) await settled(id);
  }
  refuse = false;
  await uploads.transferControl(share.id, 'resume');
  assert.equal((await settled(share.id)).state, 'done');
});

test('a folder whose answer was lost is not made a second time', async () => {
  const files = [{ file: fileOf('a', bytesOf(3)), path: 'trip/a' }];
  for (const tool of ['fs.mkdir', 'fs.move']) {
    const machine = fakeMachine({
      after(c) {
        if (c.tool === tool && c.number === 1) throw offline;
      },
    });
    const { uploads, settled } = start(machine);
    const { id } = await uploads.upload({ machine: 'tower', dir: '~', files });
    assert.equal((await settled(id)).path, '~/trip');
    assert.deepEqual([...machine.dirs], ['~', '~/trip']);
  }
  // A folder that was there before is never taken for the lost one, also when it is empty.
  const other = fakeMachine({
    before(c) {
      if (c.tool === 'fs.mkdir' && c.number === 1) throw offline;
    },
  });
  other.dirs.add('~/trip');
  const second = start(other);
  const sent = await second.uploads.upload({ machine: 'tower', dir: '~', files });
  assert.equal((await second.settled(sent.id)).path, '~/trip (2)');
});

test('trying a folder again sends what has gone from the machine since', async () => {
  const files = ['a', 'sub/b', 'sub/c', 'sub/d'].map((path, i) => ({
    file: fileOf(path, bytesOf(i + 1)),
    path: `docs/${path}`,
  }));
  for (const [what, lose] of [
    ['nothing', () => {}],
    ['what was in a folder', (m) => ['b', 'c'].forEach((n) => m.files.delete(`~/docs/sub/${n}`))],
    [
      'the folder itself',
      (m) => {
        for (const name of [...m.files.keys()]) m.files.delete(name);
        for (const name of [...m.dirs]) if (name !== '~') m.dirs.delete(name);
      },
    ],
  ]) {
    let refuse = true;
    const machine = fakeMachine({
      before(c) {
        if (refuse && c.tool === 'fs.write' && c.args.path.endsWith('/d')) throw { code: 'failed', message: 'No.' };
      },
    });
    const { uploads, settled } = start(machine);
    const { id } = await uploads.upload({ machine: 'tower', dir: '~', files });
    assert.equal((await settled(id)).state, 'failed', what);
    lose(machine);
    refuse = false;
    const from = machine.calls.length;
    await uploads.transferControl(id, 'resume');
    const item = await settled(id);
    assert.deepEqual([item.state, item.path, item.bytes_done], ['done', '~/docs', 10], what);
    assert.deepEqual([...machine.files.keys()].sort(), ['~/docs/a', '~/docs/sub/b', '~/docs/sub/c', '~/docs/sub/d'], what);
    if (what === 'nothing') assert.equal(machine.calls.slice(from).filter((c) => c.tool === 'fs.write').length, 1);
  }
});

test('a folder refused once more says what has gone from the machine since', async () => {
  let refuse = (c) => c.args.path.startsWith('~/trip/new/');
  const machine = fakeMachine({
    before(c) {
      if (c.tool === 'fs.write' && refuse(c)) throw { code: 'failed', message: 'No space left.' };
    },
  });
  const { uploads, settled } = start(machine);
  const paths = ['a', 'b', ...Array.from({ length: 30 }, (_, i) => `new/${i}`)];
  const files = paths.map((path) => ({ file: fileOf(path, bytesOf(1)), path: `trip/${path}` }));
  const { id } = await uploads.upload({ machine: 'tower', dir: '~', files });
  assert.equal((await settled(id)).unsent.count, 30);
  machine.files.delete('~/trip/a');
  refuse = () => true;
  await uploads.transferControl(id, 'resume');
  assert.equal((await settled(id)).unsent.count, 31);
});

test('trying a folder again counts only the empty folders that are still there', async () => {
  let refused = /b$/;
  let blind = false;
  const machine = fakeMachine({
    before(c) {
      if ((c.tool === 'fs.mkdir' && refused.test(c.args.path)) || (blind && c.tool === 'fs.stat')) throw { code: 'denied', message: 'No.' };
    },
  });
  const { uploads, settled } = start(machine);
  const { id } = await uploads.upload({ machine: 'tower', dir: '~', files: [{ path: 'trip/a/' }, { path: 'trip/b/' }] });
  assert.equal((await settled(id)).state, 'failed');
  const again = async () => {
    await uploads.transferControl(id, 'resume');
    const { state, unsent, unsure } = await settled(id);
    return [state, unsent?.names, unsure];
  };
  refused = /a$/;
  blind = true;
  assert.deepEqual(await again(), ['failed', ['trip/a'], true]);
  machine.dirs.delete('~/trip/a');
  blind = false;
  assert.deepEqual(await again(), ['failed', ['trip/a'], true]);
  refused = /-/;
  assert.equal((await again())[0], 'done');
  assert.ok(machine.dirs.has('~/trip/a') && machine.dirs.has('~/trip/b'));
});

test('a file in the place of an empty folder is not taken for it when trying again', async () => {
  let refused = true;
  const machine = fakeMachine({
    before(c) {
      if (refused && c.tool === 'fs.write') throw { code: 'denied', message: 'No.' };
    },
  });
  const { uploads, settled } = start(machine);
  const { id } = await uploads.upload({ machine: 'tower', dir: '~', files: [{ path: 'trip/empty/' }, { file: fileOf('z', bytesOf(9)), path: 'trip/z' }] });
  assert.equal((await settled(id)).state, 'failed');
  refused = false;
  machine.dirs.delete('~/trip/empty');
  machine.files.set('~/trip/empty', bytesOf(3));
  await uploads.transferControl(id, 'resume');
  const { state, unsent } = await settled(id);
  assert.deepEqual([state, unsent?.names], ['failed', ['trip/empty']]);
});

test('a file of a folder that can no longer be read is named', async () => {
  const { uploads, settled } = start(fakeMachine());
  const locked = fileOf('locked.raw', bytesOf(3));
  locked.arrayBuffer = () => Promise.reject(new Error('gone'));
  const files = [{ file: fileOf('a', bytesOf(1)), path: 'trip/a' }, { file: locked, path: 'trip/locked.raw' }];
  const { id } = await uploads.upload({ machine: 'tower', dir: '~', files });
  assert.match((await settled(id)).error.message, /^locked\.raw can no longer be read/);
});

test('a file that was saved while it was being cancelled is done', async () => {
  let release;
  const held = new Promise((resolve) => (release = resolve));
  const machine = fakeMachine({ after: (c) => (c.tool === 'fs.write' ? held : undefined) });
  const { uploads, settled } = start(machine);
  const { id } = await uploads.upload({ machine: 'tower', dir: '~', files: [fileOf('a', bytesOf(3))] });
  while (!machine.files.has('~/a')) await new Promise((resolve) => setTimeout(resolve, 1));
  await uploads.transferControl(id, 'cancel');
  release();
  assert.equal((await settled(id)).state, 'done');
});

test('a small file whose answer was lost is not stored a second time', async () => {
  const machine = fakeMachine({
    after(c) {
      if (c.tool === 'fs.write' && c.number === 1) throw offline;
    },
  });
  const { uploads, settled } = start(machine);
  const { id } = await uploads.upload({ machine: 'tower', dir: '~', files: [fileOf('a.txt', bytesOf(10))] });
  assert.equal((await settled(id)).path, '~/a.txt');
  assert.deepEqual([...machine.files.keys()], ['~/a.txt']);
});

test('an upload that gave up goes on from where it stopped', async () => {
  let down = false;
  const machine = fakeMachine({
    before(c) {
      if (c.tool === 'fs.write' && c.number === 3) down = true;
      if (down) throw offline;
    },
  });
  const bytes = bytesOf(6 * MIB);
  const { uploads, settled } = start(machine);
  const { id } = await uploads.upload({ machine: 'tower', dir: '~', files: [fileOf('film.mkv', bytes)] });
  const failed = await settled(id);
  assert.equal(failed.state, 'failed');
  assert.equal(failed.error.code, 'unreachable');
  const [partial] = machine.files.values();
  const before = partial.length;
  assert.ok(before > 0);
  down = false;
  const from = machine.calls.length;
  await uploads.transferControl(id, 'resume');
  assert.equal((await settled(id)).state, 'done');
  assert.ok(machine.files.get('~/film.mkv').equals(Buffer.from(bytes)));
  const sentAgain = machine.calls.slice(from).filter((c) => c.tool === 'fs.write');
  const resent = sentAgain.reduce((sum, c) => sum + Buffer.from(c.args.content, 'base64').length, 0);
  assert.equal(resent, bytes.length - before);
});

test('pause holds the place without holding up other uploads, and cancel removes the partial file', async () => {
  let release;
  const held = new Promise((resolve) => (release = resolve));
  const machine = fakeMachine({ before: (c) => (c.tool === 'fs.write' && c.number === 2 ? held : undefined) });
  const { uploads, settled } = start(machine);
  const bytes = bytesOf(4 * MIB);
  const { id } = await uploads.upload({ machine: 'tower', dir: '~', files: [fileOf('film.mkv', bytes)] });
  while (machine.calls.length < 2) await new Promise((resolve) => setTimeout(resolve, 1));
  assert.equal((await uploads.transferControl(id, 'pause')).state, 'paused');
  release();
  const others = await uploads.upload({
    machine: 'tower',
    dir: '~',
    files: [1, 2, 3, 4].map((n) => fileOf(`${n}.txt`, bytesOf(n))),
  });
  for (const other of others.ids) assert.equal((await settled(other)).state, 'done');
  assert.equal((await uploads.transfers())[0].state, 'paused');
  assert.ok(uploads.isBusy());

  await uploads.transferControl(id, 'resume');
  assert.equal((await settled(id)).state, 'done');
  assert.ok(machine.files.get('~/film.mkv').equals(Buffer.from(bytes)));
  assert.equal(uploads.isBusy(), false);

  const second = await uploads.upload({ machine: 'tower', dir: '~', files: [fileOf('b.mkv', bytes)] });
  await settled(second.id, ['running']);
  await uploads.transferControl(second.id, 'cancel');
  assert.equal((await settled(second.id)).state, 'cancelled');
  assert.ok(![...machine.files.keys()].some((name) => name.includes('legion-part') || name.includes('b.mkv')));
});

test('a silent machine holds up no other, and its own uploads go on in their order', async () => {
  let away = true;
  const waits = [];
  const machine = fakeMachine({
    before: (c) => {
      if (away && c.on === 'laptop') throw offline;
    },
  });
  const { uploads, settled } = start(machine, { wait: () => new Promise((resolve) => waits.push(resolve)) });
  const listed = async (ids) => (await uploads.transfers()).filter((item) => ids.includes(item.id));
  const files = (...names) => names.map((name) => fileOf(name, bytesOf(2 * MIB)));
  const late = await uploads.upload({ machine: 'laptop', dir: '~', files: files('1.bin', '2.bin', '3.bin', '4.bin') });
  const other = await uploads.upload({ machine: 'tower', dir: '~', files: files('a.bin', 'b.bin', 'c.bin', 'd.bin') });
  for (const id of other.ids) assert.equal((await settled(id)).state, 'done');
  assert.deepEqual((await listed(late.ids)).map((item) => [item.state, item.waiting]), [
    ['running', true],
    ['running', true],
    ['running', true],
    ['queued', true],
  ]);
  away = false;
  uploads.retryNow();
  for (const id of late.ids) assert.equal((await settled(id)).state, 'done');
  assert.ok((await listed(late.ids)).every((item) => !item.waiting));
});

test('no more than three files are on their way, also once a silent machine is back', async () => {
  let away = true;
  let now = 0;
  let most = 0;
  const machine = fakeMachine({
    before: async (c) => {
      if (away && c.on === 'laptop') throw offline;
      if (c.tool !== 'fs.write') return;
      most = Math.max(most, (now += 1));
      await new Promise((resolve) => setTimeout(resolve, 1));
      now -= 1;
    },
  });
  const films = (size, ...names) => names.map((name) => fileOf(name, bytesOf(size)));
  for (const size of [1, 8 * MIB]) {
    away = true;
    most = 0;
    const { uploads, settled } = start(machine, { wait: () => new Promise((resolve) => setTimeout(resolve, 2)) });
    const late = await uploads.upload({ machine: 'laptop', dir: '~', files: films(size, '1.bin', '2.bin', '3.bin') });
    const other = await uploads.upload({ machine: 'tower', dir: '~', files: films(8 * MIB, 'a.bin', 'b.bin', 'c.bin') });
    await settled(other.ids[0], ['running']);
    await new Promise((resolve) => setTimeout(resolve, 5));
    away = false;
    for (const id of [...late.ids, ...other.ids]) assert.equal((await settled(id)).state, 'done');
    assert.equal(most, 3, `${size} bytes`);
  }
});

test('Cancel does not wait for a silent machine, which loses the partial file once it answers', async () => {
  let silent = false;
  const machine = fakeMachine({ after: (c) => (silent ||= c.number === 2 && c.tool === 'fs.write') });
  const call = (tool, args, { signal, ...options }) => {
    if (!silent) return machine.call(tool, args, options);
    return new Promise((_, reject) => signal.addEventListener('abort', () => reject({ code: 'cancelled' })));
  };
  const { uploads, settled } = start({ call }, { wait: () => new Promise((resolve) => setTimeout(resolve, 1)) });
  const { id } = await uploads.upload({ machine: 'tower', dir: '~', files: [fileOf('film.mkv', bytesOf(20 * MIB))] });
  while (!silent) await new Promise((resolve) => setTimeout(resolve, 1));
  const from = Date.now();
  await uploads.transferControl(id, 'cancel');
  assert.equal((await settled(id)).state, 'cancelled');
  assert.ok(Date.now() - from < 10_000);
  assert.equal(machine.files.size, 1);
  silent = false;
  while (machine.files.size > 0) await new Promise((resolve) => setTimeout(resolve, 1));
});

test('Cancel ends soon at whichever step a machine falls silent, and says what may have arrived', async () => {
  const small = [fileOf('a.txt', bytesOf(10))];
  const film = [fileOf('film.mkv', bytesOf(2 * MIB))];
  const trip = [{ file: fileOf('x', bytesOf(1)), path: 'trip/x' }, { path: 'trip/a/' }];
  /** Cancels while `tool` gets no answer. With `back`, the machine answers what comes after that. */
  const cancelAt = async (files, tool, back) => {
    let hit = false;
    let silent = false;
    const asked = [];
    const machine = fakeMachine();
    const call = (name, args, { signal, ...options }) => {
      if (!hit && name === tool) hit = silent = true;
      if (!silent) return machine.call(name, args, options);
      return new Promise((_, reject) => {
        const stop = () => reject({ code: 'cancelled' });
        asked.push(stop);
        if (signal.aborted) stop();
        signal.addEventListener('abort', stop);
      });
    };
    const { uploads, settled } = start({ call });
    const { id } = await uploads.upload({ machine: 'tower', dir: '~', files });
    while (!hit) await new Promise((resolve) => setTimeout(resolve, 1));
    const from = Date.now();
    await uploads.transferControl(id, 'cancel');
    silent = !back;
    const item = await settled(id);
    uploads.clear();
    for (const stop of asked) stop();
    assert.equal(item.state, 'cancelled');
    assert.ok(Date.now() - from < 6_000, `${tool} ended after ${Date.now() - from} ms`);
    return item.unsure;
  };
  const steps = [[small, 'fs.write'], [film, 'fs.write'], [film, 'fs.move'], [trip, 'fs.mkdir'], [trip, 'fs.move'], [trip, 'fs.write']];
  const ends = (back) => Promise.all(steps.map(([files, tool]) => cancelAt(files, tool, back)));
  const [silent, back] = await Promise.all([ends(false), ends(true)]);
  assert.deepEqual(silent, [true, false, true, false, false, true]);
  // Without its partial file nothing can take its name any more. A small file may still come.
  assert.deepEqual(back, [true, false, false, false, false, true]);
});

test('Cancel does not wait for a file that this device cannot finish reading', async () => {
  const file = fileOf('a.txt', bytesOf(10));
  file.arrayBuffer = () => new Promise(() => {});
  const { uploads, settled } = start(fakeMachine());
  const { id } = await uploads.upload({ machine: 'tower', dir: '~', files: [file] });
  await uploads.transferControl(id, 'cancel');
  assert.deepEqual([(await settled(id)).state, (await settled(id)).unsure], ['cancelled', false]);
});

test('a folder is one row, keeps its tree, and never merges into a folder of the same name', async () => {
  const machine = fakeMachine();
  machine.dirs.add('~/trip');
  const { uploads, settled } = start(machine);
  const files = [
    { file: fileOf('a.jpg', bytesOf(10)), path: 'trip/day 1/a.jpg' },
    { file: fileOf('b.jpg', bytesOf(20)), path: 'trip/day 2/b.jpg' },
    { file: fileOf('c.mov', bytesOf(2 * MIB)), path: 'trip/c.mov' },
    { path: 'trip/empty/' },
  ];
  const { id, count } = await uploads.upload({ machine: 'tower', dir: '~', files });
  const item = await settled(id);
  assert.equal(count, 1);
  assert.equal(item.error, null);
  assert.equal(item.path, '~/trip (2)');
  assert.equal(item.bytes_done, 30 + 2 * MIB);
  assert.deepEqual([...machine.files.keys()].sort(), [
    '~/trip (2)/c.mov',
    '~/trip (2)/day 1/a.jpg',
    '~/trip (2)/day 2/b.jpg',
  ]);
  assert.ok(machine.dirs.has('~/trip (2)/empty'));
});

test('a refusal fails the upload with the machine\'s own reason, and a cancelled picker does nothing', async () => {
  const machine = fakeMachine({
    before() {
      throw { code: 'denied', message: 'The role "viewer" may not use fs.write.' };
    },
  });
  const ended = [];
  const { uploads, settled } = start(machine, { pick: async () => [], onSettled: (items) => ended.push(items) });
  assert.equal(await uploads.upload({ machine: 'tower', dir: '~' }), null);
  const { id } = await uploads.upload({ machine: 'tower', dir: '~', files: [fileOf('a', bytesOf(1))] });
  const item = await settled(id);
  assert.equal(item.state, 'failed');
  assert.match(item.error.message, /may not use fs.write/);
  assert.equal(machine.calls.length, 1);
  assert.deepEqual(ended.map((items) => items.map((each) => each.state)), [['failed']]);
});

test('a batch longer than the history is reported whole, and leaves the history whole', async () => {
  const machine = fakeMachine({
    before(c) {
      if (c.args.path === '~/0') throw { code: 'denied', message: 'No.' };
    },
  });
  const ended = [];
  const { uploads, settled } = start(machine, { onSettled: (items) => ended.push(items) });
  const many = (from, count) => Array.from({ length: count }, (_, i) => fileOf(String(from + i), bytesOf(1)));
  const first = await uploads.upload({ machine: 'tower', dir: '~', files: many(0, 70) });
  await settled(first.ids.at(-1));
  while (ended.length < 1) await new Promise((resolve) => setTimeout(resolve, 1));
  assert.equal(ended[0].length, 70);
  assert.deepEqual(ended[0].filter((item) => item.state === 'failed').map((item) => item.name), ['0']);
  assert.equal((await uploads.transfers()).length, 70);

  const second = await uploads.upload({ machine: 'tower', dir: '~', files: many(100, 60) });
  while (ended.length < 2) await new Promise((resolve) => setTimeout(resolve, 1));
  const third = await uploads.upload({ machine: 'tower', dir: '~', files: many(200, 1) });
  while (ended.length < 3) await new Promise((resolve) => setTimeout(resolve, 1));
  assert.deepEqual((await uploads.transfers()).map((item) => item.id), [...second.ids, ...third.ids]);
});

test('a backslash in a name never becomes a separator on Windows, and stays elsewhere', async () => {
  const send = async (machine) => {
    const { uploads, settled } = start(machine);
    const files = [
      { file: fileOf('x', bytesOf(1)), path: '..\\..\\loose.txt' },
      { file: fileOf('x', bytesOf(1)), path: 'trip/..\\..\\evil.txt' },
      { file: fileOf('x', bytesOf(1)), path: 'trip/day\\1/a.txt' },
      { path: 'trip/..\\..\\empty/' },
    ];
    const { ids } = await uploads.upload({ machine: 'tower', dir: '~', files });
    for (const id of ids) assert.equal((await settled(id)).error, null);
    return [[...machine.files.keys()].sort(), [...machine.dirs].sort()];
  };
  const safe = [
    ['~/.._.._loose.txt', '~/trip/.._.._evil.txt', '~/trip/day_1/a.txt'],
    ['~', '~/trip', '~/trip/.._.._empty', '~/trip/day_1'],
  ];
  assert.deepEqual(await send(fakeMachine({}, 'windows')), safe);
  const silent = fakeMachine({
    before(c) {
      if (c.tool === 'meta.version') throw { code: 'denied', message: 'No.' };
    },
  });
  assert.deepEqual(await send(silent), safe);
  assert.deepEqual(await send(fakeMachine()), [
    ['~/..\\..\\loose.txt', '~/trip/..\\..\\evil.txt', '~/trip/day\\1/a.txt'],
    ['~', '~/trip', '~/trip/..\\..\\empty', '~/trip/day\\1'],
  ]);
});

test('folders that differ only in a backslash stay apart on Windows', async () => {
  const machine = fakeMachine({}, 'windows');
  const { uploads, settled } = start(machine);
  const files = ['A\\B/a', 'A_B/b', 'A\\B/in\\side/c', 'A_B (2)/d', 'A\\B/e'].map((path, i) => ({
    file: fileOf('x', bytesOf(i + 1)),
    path: `trip/${path}`,
  }));
  const { id } = await uploads.upload({ machine: 'tower', dir: '~', files: [...files, { path: 'trip/A\\B/empty/' }] });
  assert.equal((await settled(id)).error, null);
  assert.deepEqual([...machine.files.keys()].sort(), [
    '~/trip/A_B (2)/d',
    '~/trip/A_B (3)/a',
    '~/trip/A_B (3)/e',
    '~/trip/A_B (3)/in_side/c',
    '~/trip/A_B/b',
  ]);
  assert.ok(machine.dirs.has('~/trip/A_B (3)/empty'));
});

test('names that differ only in case stay apart on a disk that merges them, and are kept on any other', async () => {
  const paths = ['A/x', 'a/y', 'a/A/z', 'a/a/z', 'a (2)/x', 'B', 'b/x', 'e\u0301/x', '\u00e9/x'];
  const send = async (hooks, os) => {
    const machine = fakeMachine(hooks, os);
    const { uploads, settled } = start(machine);
    const files = paths.map((path, i) => ({ file: fileOf('x', bytesOf(i + 1)), path: `trip/${path}` }));
    const { id } = await uploads.upload({ machine: 'tower', dir: '~', files: [...files, { path: 'trip/C/' }, { path: 'trip/c/' }] });
    const item = await settled(id);
    assert.equal(item.error, null);
    const found = paths.map((_, i) => [...machine.files].find(([, bytes]) => bytes.length === i + 1)[0].slice('~/trip/'.length));
    return { found, item, dirs: machine.dirs };
  };
  const deny = (...tools) => (c) => {
    if (tools.includes(c.tool)) throw { code: 'denied', message: 'No.' };
  };
  for (const [hooks, os] of [
    [{ merges: true }, 'windows'],
    [{ merges: true }, 'macos'],
    [{ merges: true }, 'linux'],
    [{ merges: true, before: deny('meta.version') }, 'macos'],
    [{ merges: true, before: deny('fs.stat') }, 'linux'],
    [{ merges: true, before: deny('meta.version', 'fs.stat') }, 'macos'],
  ]) {
    const { found, item, dirs } = await send(hooks, os);
    assert.deepEqual(found, ['A/x', 'a (3)/y', 'a (3)/A/z', 'a (3)/a (2)/z', 'a (2)/x', 'B', 'b (2)/x', 'e\u0301/x', '\u00e9 (2)/x']);
    assert.ok(dirs.has('~/trip/C') && dirs.has('~/trip/c (2)'));
    assert.deepEqual(item.renamed.map((each) => each.saved), ['a (3)', 'a (2)', 'b (2)', '\u00e9 (2)', 'c (2)']);
  }
  for (const hooks of [{}, { before: deny('meta.version') }]) {
    const { found, item, dirs } = await send(hooks, 'linux');
    assert.deepEqual([found, item.renamed], [paths, undefined]);
    assert.ok(dirs.has('~/trip/C') && dirs.has('~/trip/c'));
  }
  // One that is refused is named as the person knows it.
  const before = (c) => {
    if (c.tool === 'fs.mkdir' && c.args.path.endsWith('c (2)')) throw { code: 'failed', message: 'No.' };
  };
  const { uploads, settled } = start(fakeMachine({ merges: true, before }, 'macos'));
  const { id } = await uploads.upload({ machine: 'tower', dir: '~', files: [{ path: 'trip/C/' }, { path: 'trip/c/' }] });
  assert.deepEqual((await settled(id)).unsent.names, ['trip/c']);
});

test('a name keeps every backslash on Unix, also one in front that hides a parent', async () => {
  const machine = fakeMachine();
  const { uploads, settled } = start(machine);
  const files = [
    { file: fileOf('x', bytesOf(1)), path: 'folder/\\../file' },
    { file: fileOf('x', bytesOf(1)), path: '\\..' },
  ];
  const { ids } = await uploads.upload({ machine: 'tower', dir: '/home/me', files });
  for (const id of ids) assert.equal((await settled(id)).error, null);
  assert.deepEqual([...machine.files.keys()].sort(), ['/home/me/\\..', '/home/me/folder/\\../file']);
  assert.ok(machine.dirs.has('/home/me/folder/\\..'));
});

test('trying again after the file took its name does not send it a second time', async () => {
  for (const [what, size, lostFrom] of [
    ['the check of a large file', 2 * MIB, { tool: 'fs.stat', when: 'before' }],
    ['the move of a large file', 2 * MIB, { tool: 'fs.move', when: 'after' }],
    ['the write of a small file', 10, { tool: 'fs.write', when: 'after' }],
  ]) {
    let down = false;
    let armed = true;
    const machine = fakeMachine({
      before(c) {
        if (armed && lostFrom.when === 'before' && c.tool === lostFrom.tool) down = true;
        if (down) throw offline;
      },
      after(c) {
        if (armed && lostFrom.when === 'after' && c.tool === lostFrom.tool) down = true;
        if (down) throw offline;
      },
    });
    const bytes = bytesOf(size);
    const { uploads, settled } = start(machine);
    const { id } = await uploads.upload({ machine: 'tower', dir: '~', files: [fileOf('x', bytes)] });
    assert.equal((await settled(id)).error.code, 'unreachable', what);
    assert.deepEqual([...machine.files.keys()], ['~/x'], what);
    down = false;
    armed = false;
    await uploads.transferControl(id, 'resume');
    const item = await settled(id);
    assert.deepEqual([item.state, item.path], ['done', '~/x'], what);
    assert.deepEqual([...machine.files.keys()], ['~/x'], what);
    assert.ok(machine.files.get('~/x').equals(Buffer.from(bytes)), what);
  }
});

test('a file that may have arrived is still said to be so when a second try is cancelled', async () => {
  let refuse = false;
  let second = false;
  const machine = fakeMachine({
    before(c) {
      if (refuse) throw { code: 'denied', message: 'No.' };
      if (second) throw { code: 'failed', message: 'No.' };
    },
    after(c) {
      if (c.tool !== 'fs.move') return;
      refuse = true;
      throw offline;
    },
  });
  const { uploads, settled } = start(machine);
  const { id } = await uploads.upload({ machine: 'tower', dir: '~', files: [fileOf('film.mkv', bytesOf(2 * MIB))] });
  assert.equal((await settled(id)).unsure, true);
  refuse = false;
  second = true;
  await uploads.transferControl(id, 'resume');
  assert.equal((await settled(id)).unsure, true);
  await uploads.transferControl(id, 'cancel');
  assert.deepEqual([(await settled(id, ['cancelled'])).unsure, machine.files.has('~/film.mkv')], [true, true]);
});

test('trying again while the machine is still away keeps to the name that may have arrived', async () => {
  const sources = { small: ['x', 10], large: ['x', 2 * MIB], folder: ['x/a', 10] };
  for (const [kind, [path, size]] of Object.entries(sources)) {
    let down = false;
    let armed = true;
    const machine = fakeMachine({
      before() {
        if (down) throw offline;
      },
      after(c) {
        if (armed && (c.args.to || (c.args.mode === 'create' && c.args.path)) === '~/x (2)') down = true;
        if (down) throw offline;
      },
    });
    // Someone else's.
    if (kind === 'folder') machine.dirs.add('~/x');
    else machine.files.set('~/x', Buffer.from(bytesOf(size, 7)));
    const before = [...machine.files.keys()];
    const { uploads, settled } = start(machine);
    const { id } = await uploads.upload({ machine: 'tower', dir: '~', files: [{ file: fileOf(path.split('/').at(-1), bytesOf(size)), path }] });
    await settled(id);
    await uploads.transferControl(id, 'resume');
    assert.equal((await settled(id)).error.code, 'unreachable', kind);
    down = false;
    armed = false;
    await uploads.transferControl(id, 'resume');
    const item = await settled(id);
    assert.deepEqual([item.state, item.path], ['done', '~/x (2)'], kind);
    assert.deepEqual([...machine.files.keys()], [...before, path.replace('x', '~/x (2)')], kind);
  }
});

test('a folder that was sent and could not be checked again is not said to be missing', async () => {
  const no = { code: 'denied', message: 'No.' };
  for (const [tool, problem, state] of [['fs.list', offline, 'failed'], ['fs.mkdir', no, 'done']]) {
    let again = false;
    const machine = fakeMachine({
      before(c) {
        if (again ? c.tool === tool : c.args.path === '~/docs/b') throw again ? problem : no;
      },
    });
    const { uploads, settled } = start(machine);
    const files = [{ path: 'docs/empty/' }, ...['a', 'b'].map((name) => ({ path: `docs/${name}`, file: fileOf(name, bytesOf(3)) }))];
    const { id } = await uploads.upload({ machine: 'tower', dir: '~', files });
    assert.equal((await settled(id)).unsent.count, 1);
    again = true;
    await uploads.transferControl(id, 'resume');
    const item = await settled(id);
    assert.deepEqual([item.state, item.unsent, item.unsure], [state, null, state === 'failed'], tool);
  }
});

test('an upload whose size the machine does not confirm is not done', async () => {
  for (const size of [10, 2 * MIB]) {
    for (const answer of [null, {}, { size: size - 1 }]) {
      const machine = fakeMachine();
      const call = async (tool, ...rest) => {
        const result = await machine.call(tool, ...rest);
        return tool === 'fs.write' ? answer : result;
      };
      const { uploads, settled } = start({ call });
      const { id } = await uploads.upload({ machine: 'tower', dir: '~', files: [fileOf('x', bytesOf(size))] });
      const item = await settled(id);
      assert.deepEqual([item.state, item.error?.code], ['failed', 'conflict'], `${size} ${JSON.stringify(answer)}`);
    }
  }
});

test('cancelling a folder makes no further folders, and ends as done only when all of it is there', async () => {
  // The calls are: make the folder, name it, then make the two inside it. What was made under its
  // hidden name is removed again.
  for (const [blocked, state, calls] of [[1, 'cancelled', 2], [3, 'cancelled', 3], [4, 'done', 4]]) {
    let release;
    const held = new Promise((resolve) => (release = resolve));
    const machine = fakeMachine({ before: (c) => (machine.calls.length === blocked ? held : undefined) });
    const ended = [];
    const { uploads, settled } = start(machine, { onSettled: (items) => ended.push(items) });
    const { id } = await uploads.upload({ machine: 'tower', dir: '~', files: [{ path: 'trip/a/' }, { path: 'trip/b/' }] });
    while (machine.calls.length < blocked) await new Promise((resolve) => setTimeout(resolve, 1));
    await uploads.transferControl(id, 'cancel');
    release();
    assert.equal((await settled(id)).state, state);
    assert.equal(machine.calls.length, calls);
    assert.equal(ended.length, state === 'done' ? 1 : 0);
  }
});

test('a role that may write but not look sends everything whole, whichever answer is lost', async () => {
  const loose = [{ file: fileOf('film', bytesOf(2.5 * MIB)), path: 'film' }];
  const folder = [...loose, { file: fileOf('a', bytesOf(3)), path: 'a' }].map((each) => ({ ...each, path: `trip/${each.path}` }));
  for (const [files, there] of [[loose, ['~/film']], [folder, ['~/trip/a', '~/trip/film']]]) {
    for (let lost = 0, more = true; more; lost += 1) {
      const machine = fakeMachine({
        before(c) {
          if (['fs.stat', 'fs.read', 'fs.list', 'fs.remove'].includes(c.tool)) throw { code: 'denied', message: 'No.' };
        },
        after() {
          if (machine.calls.length === lost) throw offline;
        },
      });
      const { uploads, settled } = start(machine);
      const { id } = await uploads.upload({ machine: 'tower', dir: '~', files });
      assert.equal((await settled(id)).state, 'done', `answer ${lost}`);
      // Nobody can say whose a small file is that took the name meanwhile, so it may be there twice.
      const arrived = [...machine.files].filter(([path]) => !path.includes('.legion-put-') && path !== '~/trip/a (2)');
      assert.deepEqual(arrived.map(([path]) => path).sort(), there, `answer ${lost}`);
      for (const [path, bytes] of arrived) assert.ok(bytes.equals(Buffer.from(bytesOf(path.endsWith('a') ? 3 : 2.5 * MIB))), path);
      more = machine.calls.length > lost;
    }
  }
});

test('on an older machine a small file whose answer was lost is told by its content when a role may not look', async () => {
  // Written, a longer file of another person in its place, and the same where nothing may be read.
  for (const [taken, mayRead, paths] of [
    [null, true, ['~/a']],
    [Buffer.concat([Buffer.from(bytesOf(10)), Buffer.from('more')]), true, ['~/a', '~/a (2)']],
    [Buffer.from(bytesOf(10, 2)), false, ['~/a', '~/a (2)']],
  ]) {
    let answers = 0;
    const machine = fakeMachine({
      old: true,
      before({ tool }) {
        if (tool === 'fs.stat' || (tool === 'fs.read' && !mayRead)) throw { code: 'denied', message: 'No.' };
        if (taken && (answers += 1) === 1) throw offline;
      },
      after() {
        if (!taken && (answers += 1) === 1) throw offline;
      },
    });
    if (taken) machine.files.set('~/a', taken);
    const { uploads, settled } = start(machine);
    const { id } = await uploads.upload({ machine: 'tower', dir: '~', files: [fileOf('a', bytesOf(10))] });
    const item = await settled(id);
    assert.deepEqual([item.state, item.path], ['done', paths.at(-1)]);
    assert.deepEqual([...machine.files.keys()], paths);
    assert.ok(machine.files.get(item.path).equals(Buffer.from(bytesOf(10))));
  }
});

test('a folder that ends in the middle says how much of it is missing', async () => {
  const files = ['a', 'b', 'c'].map((name) => ({ file: fileOf(name, bytesOf(3)), path: `trip/${name}` }));
  for (const [end, state] of [['lost', 'failed'], ['cancel', 'cancelled']]) {
    let id;
    let gone = false;
    const machine = fakeMachine({
      async before(c) {
        if (c.args.path?.endsWith('/b') && end === 'cancel') await uploads.transferControl(id, 'cancel');
        gone ||= end === 'lost' && Boolean(c.args.path?.endsWith('/b'));
        if (gone) throw offline;
      },
    });
    const { uploads, settled } = start(machine);
    ({ id } = await uploads.upload({ machine: 'tower', dir: '~', files }));
    const item = await settled(id);
    assert.equal(item.state, state);
    assert.deepEqual(item.unsent, { names: [], count: 3 - machine.files.size, total: 3 });
  }
});

test('files picked by someone who signed out meanwhile go nowhere', async () => {
  const machine = fakeMachine();
  let choose;
  const { uploads } = start(machine, { pick: () => new Promise((resolve) => (choose = resolve)) });
  const asked = uploads.upload({ machine: 'tower', dir: '~' });
  uploads.clear();
  choose([fileOf('x', bytesOf(1))]);
  assert.equal(await asked, null);
  assert.deepEqual(machine.calls, []);
});

test('names Windows does not allow arrive under another one, and the person can read which', async () => {
  const files = ['Scan 10:20.pdf', 'aux.c', 'what?/ever.txt', 'plain.txt', '.env'].map((path, i) => ({
    file: fileOf(path, bytesOf(i + 1)),
    path: `trip/${path}`,
  }));
  const machine = fakeMachine({}, 'windows');
  const { uploads, settled } = start(machine);
  const loose = { file: fileOf('notes: draft.md', bytesOf(3)) };
  const { ids } = await uploads.upload({ machine: 'winbox', dir: '~', files: [...files, loose] });
  const [folder, file] = await Promise.all(ids.map((id) => settled(id)));
  assert.deepEqual([folder.state, file.state, file.name], ['done', 'done', 'notes_ draft.md']);
  assert.deepEqual([...machine.files.keys()].sort(), [
    '~/notes_ draft.md',
    '~/trip/.env',
    '~/trip/Scan 10_20.pdf',
    '~/trip/_aux.c',
    '~/trip/plain.txt',
    '~/trip/what_/ever.txt',
  ]);
  assert.deepEqual(folder.renamed, [
    { original: 'what?', saved: 'what_' },
    { original: 'Scan 10:20.pdf', saved: 'Scan 10_20.pdf' },
    { original: 'aux.c', saved: '_aux.c' },
  ]);
  const linux = fakeMachine();
  const other = start(linux);
  await other.settled((await other.uploads.upload({ machine: 'tower', dir: '~', files })).id);
  assert.ok(linux.files.has('~/trip/Scan 10:20.pdf') && linux.files.has('~/trip/aux.c'));
});

test('long names arrive whole as far as a machine takes them, also of an empty file', async () => {
  const machine = fakeMachine();
  const { uploads, settled } = start(machine);
  const whole = `${'日'.repeat(83)}.jpg`;
  machine.files.set(`~/${whole}`, Buffer.from('mine'));
  const files = [whole, `${'x'.repeat(250)}.md`].map((name, i) => ({ file: fileOf(name, bytesOf(i)) }));
  const dir = '語'.repeat(90);
  const { ids } = await uploads.upload({ machine: 'tower', dir: '~', files: [...files, { file: fileOf('a', bytesOf(1)), path: `${dir}/${dir}/a` }] });
  for (const id of ids) assert.equal((await settled(id)).error, null);
  const cut = '語'.repeat(85);
  assert.deepEqual(
    [...machine.files.keys()].sort(),
    [`~/${whole}`, `~/${'日'.repeat(82)} (2).jpg`, `~/${'x'.repeat(250)}.md`, `~/${cut}/${cut}/a`].sort(),
  );
});

test('a refused file does not stop the others, and is named', async () => {
  let refuse = true;
  const machine = fakeMachine({
    before(c) {
      if (refuse && /\/(bad|locked)/.test(c.args.path || '')) throw { code: 'denied', message: 'No.' };
    },
  });
  const { uploads, settled } = start(machine);
  const names = ['bad.txt', ...Array.from({ length: 30 }, (_, i) => `${i}.jpg`), ...Array.from({ length: 20 }, (_, i) => `locked/${i}`), 'z'];
  const files = names.map((name) => ({ file: fileOf(name, bytesOf(1)), path: `trip/${name}` }));
  const { id } = await uploads.upload({ machine: 'tower', dir: '~', files });
  const item = await settled(id);
  assert.equal(machine.files.size, 31);
  assert.equal(item.error.message, 'trip/bad.txt and 20 more could not be sent.');
  assert.deepEqual([item.unsent.names.slice(0, 2), item.unsent.count, item.unsent.total], [['trip/bad.txt', 'trip/locked/0'], 21, 52]);
  refuse = false;
  await uploads.transferControl(id, 'resume');
  const again = await settled(id);
  assert.deepEqual([again.state, again.unsent, machine.files.size], ['done', null, 52]);
});

test('a folder whose every file is refused stops soon, with the machine\'s own reason', async () => {
  const machine = fakeMachine({
    before(c) {
      if (c.tool === 'fs.write') throw { code: 'denied', message: 'No.' };
    },
  });
  const { uploads, settled } = start(machine);
  const files = Array.from({ length: 500 }, (_, i) => ({ file: fileOf('x', bytesOf(1)), path: `trip/${i}` }));
  const { id } = await uploads.upload({ machine: 'tower', dir: '~', files });
  const item = await settled(id);
  assert.deepEqual([item.error.code, item.unsent], ['denied', null]);
  assert.ok(machine.calls.length < 20);
});

test('a disk in a format of Windows gets names it takes, whatever the machine runs', async () => {
  const machine = fakeMachine({
    merges: true,
    before(c) {
      if (/[:?]/.test(c.args.to || (c.tool === 'fs.write' && c.args.path) || '')) throw { code: 'failed', message: 'Invalid argument.' };
      if (c.tool === 'fs.mkdir' && /[:?]/.test(c.args.path)) throw { code: 'failed', message: 'Invalid argument.' };
    },
  });
  const { uploads, settled } = start(machine);
  const names = ['a.txt', 'CON', 'end./c', 'day?/b.txt', 'Day?/c.txt', ...Array.from({ length: 30 }, (_, i) => `Scan 10:${i}.pdf`)];
  const files = names.map((name) => ({ file: fileOf(name, bytesOf(1)), path: `trip/${name}` }));
  const loose = { file: fileOf('c:d.txt', bytesOf(1)) };
  const { ids } = await uploads.upload({ machine: 'tower', dir: '~', files: [...files, loose, { file: fileOf('x', bytesOf(1)), path: 'e:f/x' }] });
  const items = await Promise.all(ids.map((id) => settled(id)));
  assert.deepEqual(items.map((item) => [item.name, item.state]), [['trip', 'done'], ['c_d.txt', 'done'], ['e_f', 'done']]);
  assert.deepEqual(items[0].renamed.slice(0, 2), [{ original: 'day?', saved: 'day_' }, { original: 'Day?', saved: 'Day_ (2)' }]);
  assert.equal(items[0].renamed.length, 32);
  assert.equal(machine.files.size, 37);
  assert.ok(machine.files.has('~/trip/CON') && machine.files.has('~/trip/end./c'));
  assert.ok(machine.files.has('~/trip/day_/b.txt') && machine.files.has('~/trip/Scan 10_29.pdf'));
});

test('a full disk stops a folder soon and is the reason given, and unreadable files stop nothing', async () => {
  let full = false;
  const machine = fakeMachine({
    before(c) {
      full ||= c.tool === 'fs.write' && c.number > 5;
      if (full && c.tool === 'fs.write') throw { code: 'failed', message: 'No space left.' };
    },
  });
  const { uploads, settled } = start(machine);
  const files = Array.from({ length: 300 }, (_, i) => ({ file: fileOf('x', bytesOf(1)), path: `trip/a:${i}` }));
  const item = await settled((await uploads.upload({ machine: 'tower', dir: '~', files })).id);
  assert.deepEqual([item.error.message, item.unsent], ['No space left.', { names: [], count: 295, total: 300 }]);
  assert.ok(machine.calls.length < 30);

  const gone = Array.from({ length: 40 }, (_, i) => {
    const file = fileOf(`gone ${i}`, bytesOf(1));
    return { file: Object.assign(file, { arrayBuffer: () => Promise.reject(new Error('gone')) }), path: `trip/gone ${i}` };
  });
  const other = fakeMachine();
  const second = start(other);
  const last = { file: fileOf('last', bytesOf(1)), path: 'trip/last' };
  const partly = await second.settled((await second.uploads.upload({ machine: 'tower', dir: '~', files: [...gone, last] })).id);
  assert.deepEqual([partly.unsent.count, [...other.files.keys()]], [40, ['~/trip/last']]);
});

test('after a pause the remaining files go first, and the sent ones are checked a folder at a time', async () => {
  let pauseAt = 200;
  const machine = fakeMachine({
    after(c) {
      if (c.tool === 'fs.write' && c.number === pauseAt) uploads.transferControl(id, 'pause');
    },
  });
  const { uploads, settled } = start(machine);
  const files = Array.from({ length: 300 }, (_, i) => ({ file: fileOf('x', bytesOf(1)), path: `trip/${i % 3}/${i}` }));
  const { id } = await uploads.upload({ machine: 'tower', dir: '~', files });
  while ((await uploads.transfers())[0].state !== 'paused' || machine.calls.length !== (await new Promise((r) => setTimeout(() => r(machine.calls.length), 5))));
  machine.files.delete('~/trip/0/0');
  const from = machine.calls.length;
  await uploads.transferControl(id, 'resume');
  assert.equal((await settled(id)).state, 'done');
  assert.equal(machine.files.size, 300);
  const calls = machine.calls.slice(from).map((c) => c.tool);
  assert.ok(calls.indexOf('fs.write') < calls.indexOf('fs.list'));
  assert.equal(calls.filter((tool) => tool === 'fs.list').length, 3);
  // The folder itself, and the one file that was gone.
  assert.equal(calls.filter((tool) => tool === 'fs.stat').length, 2);
});

// Each step of an upload is hit by a fault, and what is on the disk is compared with what the person
// reads in Activity, on the share screen and in the notification. `UPLOAD_FAULTS=all` tries every
// fault, older machines, both kinds of disk and the roles in between, which takes minutes.
const LOOKING = ['fs.stat', 'fs.read', 'fs.list'];
const ALL_FAULTS = process.env.UPLOAD_FAULTS === 'all';
const most = (all, few) => (ALL_FAULTS ? all : few);
const ROLES = {
  all: [],
  'write only': [...LOOKING, 'fs.remove'],
  ...(ALL_FAULTS && { 'no stat': ['fs.stat'], 'no read': ['fs.read'], 'no remove': ['fs.remove'], 'no look': LOOKING, 'knows nothing': ['meta.version', ...LOOKING] }),
};
const SENT = {
  small: [['a.txt', 10]],
  large: [['film.mkv', MIB + 9]],
  folder: [['docs/a.txt', 10], ['docs/sub/film.mkv', MIB + 9], ['docs/empty/', null]],
  several: [['a.txt', 10], ['docs/b.txt', 10], ['film.mkv', MIB + 9]],
  twins: [['docs/A/a.txt', 10], ['docs/a/a.txt', 10], ['docs/E/', null], ['docs/e/', null]],
};
const SOURCES = Object.fromEntries(
  Object.entries(SENT).map(([kind, list]) => [
    kind,
    list.map(([path, size], i) => (size === null ? { path } : { path, bytes: Buffer.from(bytesOf(size, i + 1)), file: fileOf(path.split('/').at(-1), bytesOf(size, i + 1)) })),
  ]),
);
const HITS = most(['request lost', 'answer lost', 'late', 'none'], ['answer lost']);
const THEN = ['goes on', 'away', 'refused', 'pause', 'cancel', 'cancel, away', 'sign-out', 'sign-out, away'].filter((then) => ALL_FAULTS || !/goes on|pause|t, away/.test(then));
const ENDED = ['done', 'failed', 'cancelled'];

async function hitUpload({ kind, role, old, taken, merges, hit, then, at, after = 'retry' }) {
  const late = [];
  let away = false;
  let refused = false;
  let calls = 0;
  let happened = false;
  const deny = (c) => {
    if (ROLES[role].includes(c.tool)) throw { code: 'denied', message: 'No.' };
  };
  const land = (until) => {
    for (const each of late.splice(0)) {
      if (each.turn > until) late.push(each);
      else try { machine.tools[each.tool](each.args); } catch { /* Nobody hears of it. */ }
    }
  };
  const machine = fakeMachine({
    old,
    merges,
    async before(c) {
      c.turn = calls += 1;
      land(c.turn);
      if (away) throw offline;
      deny(c);
      if (refused && !happened) {
        happened = true;
        throw { code: 'denied', message: 'No.' };
      }
      if (c.turn !== at) return;
      if (hit !== 'answer lost') await next();
      if (hit === 'late') late.push({ ...c, turn: at + 2 });
      if (hit !== 'none' && hit !== 'answer lost') throw offline;
    },
  }, merges ? 'macos' : 'linux');
  async function call(...args) {
    const turn = calls + 1;
    const answer = machine.call(...args);
    if (hit !== 'answer lost' || turn !== at) return answer;
    await answer.catch(() => {});
    await next();
    throw offline;
  }
  const sources = SOURCES[kind];
  const tops = [...new Set(sources.map(({ path }) => path.split('/')[0]))];
  const mine = new Map();
  if (taken) {
    for (const source of sources) {
      const [top, ...rest] = source.path.split('/');
      if (rest.length > 0) machine.dirs.add(`~/${top}`);
      else machine.files.set(`~/${top}`, Buffer.from(bytesOf(source.bytes.length, 77)));
    }
    for (const [path, bytes] of machine.files) mine.set(path, bytes);
  }
  const ended = [];
  const uploads = createUploads({ call, wait: async () => {}, isHeld: (batch) => incoming.holds(batch), onSettled: (items) => ended.push(items) });
  const incoming = createIncoming({ uploads, hash: () => '#/machines', mayNotify: () => false });
  incoming.offer(sources.map(({ file, path }) => ({ file, path })));
  const summary = await incoming.share.pending();
  let sent = { ids: [] };
  let cancelled = false;
  let outAt = null;
  async function next() {
    away = then.endsWith('away');
    refused = then === 'refused';
    if (then === 'pause') for (const id of sent.ids) await uploads.transferControl(id, 'pause');
    if (then.startsWith('cancel')) {
      cancelled = true;
      incoming.share.discard(summary.id);
      await new Promise((resolve) => setImmediate(resolve));
    }
    if (then.startsWith('sign-out')) {
      incoming.clear();
      uploads.clear();
      outAt = calls;
    }
  }
  const rest = async (states) => {
    for (let quiet = 0, seen = -1, turns = 0; quiet < 4; seen = calls) {
      if ((turns += 1) > 3_000) throw new Error(`It never ends: ${JSON.stringify({ kind, role, old, taken, merges, hit, then, at, after })}`);
      await new Promise((resolve) => setTimeout(resolve, 0));
      const items = await uploads.transfers();
      quiet = seen === calls && items.every((item) => states.includes(item.state)) ? quiet + 1 : 0;
    }
  };
  const wrong = [];
  /** Which of the things sent are there, each under the name it was given. */
  const judge = (items, when) => {
    const screen = deriveSendState({ summary, send: { ids: sent.ids }, transfers: items, cancelled });
    const view = shareView(screen, { machine: 'tower', dir: '~', firstName: tops[0], ownFiles: true, deviceNoun: 'browser' });
    const note = (items.every((item) => ENDED.includes(item.state)) && uploadsEndedText(items)?.title) || '';
    const say = (why, text) => wrong.push(`${when}: ${why}: "${text}"`);
    const shared = `${view.title}. ${view.sentence} ${view.detail}`;
    let allThere = true;
    let whole = 0;
    let some = false;
    items.forEach((item, i) => {
      const own = sources.filter(({ path }) => path.split('/')[0] === tops[i]);
      const folder = own[0].path.includes('/');
      const isThere = ({ path, bytes }, under) => {
        const inside = [under, ...path.split('/').slice(1)].join('/').replace(/\/$/, '');
        if (!bytes) return machine.dirs.has(inside) || (kind === 'twins' && machine.dirs.has(`${inside} (2)`));
        if (kind === 'twins') return [inside, inside.replace('/a/', '/a (2)/')].some((name) => machine.files.get(name)?.equals(bytes));
        const [, stem, end] = /^(.*?)(\.[a-z]+)$/.exec(inside);
        return [...machine.files].some(([name, there]) => there.equals(bytes) && !mine.has(name) && name.startsWith(stem) && name.endsWith(end));
      };
      const count = own.filter((source) => isThere(source, item.path)).length;
      const files = own.filter((source) => source.bytes && isThere(source, item.path)).length;
      if (count === own.length) whole += 1;
      else allThere = false;
      if (files > 0) some = true;
      const line = [formatDeviceTransferTitle(item), item.state, formatPastTransferLine(item), deviceTransferProblem(item, { deviceNoun: 'browser' })].join(' | ');
      if (item.state === 'done') {
        if (count < own.length) say('not there', line);
        const numbered = [...machine.files.keys(), ...machine.dirs].filter((name) => /\/[a-e] \(2\)$/.test(name)).length;
        const said = (item.renamed || []).filter(({ original }) => original.length === 1).length;
        if (kind === 'twins' && numbered !== said) say(`${numbered} renamed, not ${said}`, line);
        // Where a role may neither look nor know the system, nobody can tell.
        if (numbered > 0 && !merges && role !== 'knows nothing' && then !== 'refused') say('renamed in vain', line);
        if (!folder && !machine.files.get(item.path)?.equals(own[0].bytes)) say('another name', line);
        return;
      }
      const [, least, k] = /(at least )?(\d+) of \d+ sent/.exec(line) || [];
      if (k !== undefined) {
        if (least ? count < k : count !== Number(k)) say(`${count} there`, line);
      } else if (files > 0 && item.state !== 'paused' && !/may have arrived/.test(line)) say(`${count} there`, line);
    });
    for (const [text, countOf] of [[shared, screen.kind], [note, 'note']]) {
      if (!text || countOf === 'paused' || (countOf === 'note' && cancelled)) continue;
      const [, least, k, n] = /(At least )?(\d+) of (\d+)/.exec(text) || [];
      if (/^Sent to/.test(text)) {
        if (!allThere) say('not all there', text);
      } else if (k !== undefined && Number(n) === items.length && items.length > 1) {
        if (least ? whole < k : whole !== Number(k)) say(`${whole} there`, text);
      } else if (k === undefined && some && !/Couldn't reach|[Pp]artly|[Mm]ay|What was already sent/.test(text)) say(`something is there (${countOf})`, text);
      if (/couldn't be sent|Only partly/.test(text) && allThere) say('all there', text);
    }
    for (const { action } of view.bar) {
      if (action === 'retry' && !incoming.holds(sent.batch)) say('Try again cannot work', shared);
    }
    return view;
  };
  const copies = () => {
    const count = (bytes) => [...machine.files].filter(([path, there]) => !path.includes('.legion-') && there.equals(bytes)).length;
    return sources.some(({ bytes }) => bytes && count(bytes) > 1);
  };
  sent = await incoming.share.send({ id: summary.id, machine: 'tower', dir: '~' });
  await rest([...ENDED, 'paused']);
  if (outAt !== null) {
    await rest(ENDED);
    // Only what was left behind is still taken away.
    const sends = ({ tool, args }) => tool === 'fs.mkdir' || (tool === 'fs.write' && args.content) || (tool === 'fs.move' && !args.to.includes('.legion-put-'));
    if ((await uploads.transfers()).length > 0 || ended.length > 0 || machine.calls.slice(outAt).some(sends)) wrong.push('goes on after the sign-out');
  } else {
    let items = await uploads.transfers();
    judge(items, 'first');
    if (items.some((item) => item.state === 'paused' || item.state === 'failed')) {
      away = after === 'cancel, away';
      if (after === 'retry') {
        for (const { id, state } of items) if (state === 'paused') await uploads.transferControl(id, 'resume');
        if (items.some((item) => item.state === 'failed') && !cancelled) await incoming.share.send({ id: summary.id, machine: 'tower', dir: '~' });
      } else {
        cancelled = true;
        await incoming.share.discard(summary.id);
      }
      await rest(ENDED);
      items = await uploads.transfers();
      judge(items, after);
      if (after === 'retry' && !cancelled && items.some((item) => item.state !== 'done')) wrong.push(`does not arrive: ${JSON.stringify(items.map((item) => item.error))}`);
    }
  }
  for (const [path, bytes] of mine) if (!machine.files.get(path)?.equals(bytes)) wrong.push(`${path} was overwritten`);
  const mayRead = !ROLES[role].includes('fs.read');
  if (copies() && mayRead) wrong.push('there twice');
  return { wrong, calls };
}

/** As in a browser, and many times faster than what stands in for it. */
class QuickReader {
  async readAsDataURL(blob) {
    this.result = `data:,${Buffer.from(await blob.arrayBuffer()).toString('base64')}`;
    this.onload();
  }
}

test('whatever goes wrong at whichever step of an upload, what the person reads is true', async (t) => {
  globalThis.FileReader = QuickReader;
  t.after(() => delete globalThis.FileReader);
  const problems = new Map();
  for (const kind of most(Object.keys(SENT), ['several', 'twins'])) {
    for (const role of Object.keys(ROLES)) {
      for (const old of most([false, true], [false])) {
        for (const [taken, merges] of kind === 'twins' ? most([[false, false], [false, true]], [[false, true]]) : most([[false], [true]], [[true]])) {
          const { calls } = await hitUpload({ kind, role, old, taken, merges, hit: 'none', then: 'goes on', at: 0 });
          const jobs = [];
          for (const hit of HITS) {
            for (const then of THEN) {
              for (const after of then.startsWith('cancel') || then.startsWith('sign') || then === 'goes on' ? ['retry'] : most(['retry', 'cancel', 'cancel, away'], ['cancel'])) {
                for (let at = 1; at <= calls; at += 1) jobs.push({ kind, role, old, taken, merges, hit, then, at, after });
              }
            }
          }
          while (jobs.length > 0) {
            await Promise.all(
              jobs.splice(0, 50).map(async (each) => {
                const { wrong } = await hitUpload(each);
                for (const one of wrong) problems.set(one, JSON.stringify(each));
              }),
            );
          }
        }
      }
    }
  }
  assert.deepEqual([...problems], []);
});
