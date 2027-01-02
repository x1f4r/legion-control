import assert from 'node:assert/strict';
import test from 'node:test';

import {
  bytePairInWords,
  confinedRoots,
  DEFAULT_SHARE_FOLDER,
  defaultShareFolder,
  defaultShareMachine,
  deriveSendState,
  firstStatusPassEnded,
  shareOrderSettled,
  isProblemKind,
  isSendingKind,
  machineSubLine,
  readShareMemory,
  rememberShareDestination,
  SHARE_STORAGE_KEY,
  shareMachineRows,
  shareMachineStatus,
  shareSummaryLines,
  shareSummaryNotes,
  shareView,
} from '../share.js';

function memoryStorage(initial = {}) {
  const data = new Map(Object.entries(initial));
  return {
    getItem: (k) => (data.has(k) ? data.get(k) : null),
    setItem: (k, v) => data.set(k, String(v)),
    data,
  };
}

const caps = (tools) => ({ known: true, allowedSet: new Set(tools) });
const WRITER = caps(['fs.list', 'fs.write']);
const OBSERVER = caps(['fs.list', 'fs.read']);

function summary(names = ['IMG_2041.jpg', 'IMG_2042.jpg', 'IMG_2043.jpg'], sizes = [4_800_000, 5_100_000, 4_300_000]) {
  const items = names.map((name, i) => ({ name, size: sizes[i] ?? null, mime: 'image/jpeg' }));
  return {
    id: 's1',
    kind: 'files',
    count: items.length,
    totalBytes: items.reduce((s, it) => s + (it.size || 0), 0),
    sizeKnown: items.every((it) => Number.isFinite(it.size)),
    items,
    textPreview: null,
    saveName: null,
    skipped: 0,
    truncated: false,
    shortcutMachine: null,
    sent: null,
  };
}

function transfer(id, patch = {}) {
  return {
    id,
    direction: 'upload',
    machine: 'tower',
    path: `~/Downloads/${patch.name || id}`,
    name: patch.name || id,
    state: 'queued',
    bytes_done: 0,
    bytes_total: 1_000_000,
    ...patch,
  };
}

const SEND = { ids: ['t0', 't1', 't2'], machine: 'tower', dir: '~/Downloads' };

// ── Remembered destination and defaults ──────────────────────────────────────────────────────────

test('share memory reads nothing from empty or broken storage and remembers machine and folder', () => {
  assert.deepEqual(readShareMemory(null), { machine: null, dirByMachine: {} });
  assert.deepEqual(readShareMemory(memoryStorage({ [SHARE_STORAGE_KEY]: '{oops' })), { machine: null, dirByMachine: {} });
  const storage = memoryStorage();
  rememberShareDestination(storage, 'tower', '~/Downloads');
  rememberShareDestination(storage, 'pi', '~/projects');
  assert.deepEqual(readShareMemory(storage), {
    machine: 'pi',
    dirByMachine: { tower: '~/Downloads', pi: '~/projects' },
  });
  // A storage that throws only loses the memory.
  const throwing = { getItem: () => null, setItem: () => { throw new Error('quota'); } };
  assert.doesNotThrow(() => rememberShareDestination(throwing, 'tower', '~/Downloads'));
});

test('the default folder is ~/Downloads, then the last folder used on that machine', () => {
  assert.equal(DEFAULT_SHARE_FOLDER, '~/Downloads');
  assert.equal(defaultShareFolder({ machine: 'tower' }), '~/Downloads');
  const memory = { machine: 'tower', dirByMachine: { tower: '~/Pictures/Phone' } };
  assert.equal(defaultShareFolder({ machine: 'tower', memory }), '~/Pictures/Phone');
  assert.equal(defaultShareFolder({ machine: 'pi', memory }), '~/Downloads');
});

test('a confined role defaults inside its allowed roots', () => {
  assert.deepEqual(confinedRoots(['~/projects/**', '/srv/media/*', '~/projects/**']), ['~/projects', '/srv/media']);
  assert.equal(confinedRoots(null), null);
  assert.equal(confinedRoots([]), null);
  const editor = { role: 'editor', paths: ['~/projects/**'] };
  assert.equal(defaultShareFolder({ machine: 'tower', whoami: editor }), '~/projects');
  // A remembered folder outside the roots is not used.
  const memory = { machine: 'tower', dirByMachine: { tower: '~/Downloads' } };
  assert.equal(defaultShareFolder({ machine: 'tower', memory, whoami: editor }), '~/projects');
  const last = (dir, ...paths) => defaultShareFolder({ machine: 'tower', memory: { dirByMachine: { tower: dir } }, whoami: { paths } });
  assert.equal(last('~/projects/site', '~/projects/**'), '~/projects/site');
  assert.equal(last('~/projectsX', '~/projects/**'), '~/projects');
  // Windows takes either slash and any case.
  for (const root of ['C:\\Work', 'c:/work/', 'C:\\Work\\**', 'C:\\*']) assert.equal(last('C:\\Work\\Client', root), 'C:\\Work\\Client', root);
  assert.equal(last('C:\\Workshop', 'C:\\Work\\**'), 'C:\\Work');
  assert.equal(last('/srv/a\\b', '/srv/a'), '/srv/a');
  // A role whose roots include ~/Downloads keeps it.
  assert.equal(defaultShareFolder({ machine: 'tower', whoami: { paths: ['~/**'] } }), '~/Downloads');
  // Unconfined (paths null) keeps ~/Downloads.
  assert.equal(defaultShareFolder({ machine: 'tower', whoami: { paths: null } }), '~/Downloads');
});

// ── Machines ────────────────────────────────────────────────────────────────────────────────────

test('machine status: on, off, checking, and unable when the role has no fs.write', () => {
  assert.equal(shareMachineStatus({ name: 'tower', status: 'answering', reachable: true }, WRITER), 'on');
  assert.equal(shareMachineStatus({ name: 'laptop', status: 'offline', reachable: false }, null), 'off');
  assert.equal(shareMachineStatus({ name: 'pi', status: 'asking', asking: true }, null), 'checking');
  assert.equal(shareMachineStatus({ name: 'nas', status: 'answering', reachable: true }, OBSERVER), 'unable');
  // Not answered yet: still selectable.
  assert.equal(shareMachineStatus({ name: 'tower', status: 'answering', reachable: true }, { known: false, allowedSet: null }), 'on');
});

test('machine rows: reachable and able first, then off, then unable; this computer is never listed', () => {
  const machines = [
    { name: 'tower', status: 'answering', reachable: true },
    { name: 'nas', status: 'answering', reachable: true },
    { name: 'laptop', status: 'offline', reachable: false },
    { name: 'pi', status: 'answering', reachable: true },
    { name: 'studio', status: 'answering', reachable: true, isLocalComputer: true },
  ];
  const capsFor = (name) => (name === 'nas' ? OBSERVER : WRITER);
  const rows = shareMachineRows(machines, capsFor);
  assert.deepEqual(rows.map((r) => [r.name, r.status, r.available]), [
    ['pi', 'on', true],
    ['tower', 'on', true],
    ['laptop', 'off', true],
    ['nas', 'unable', false],
  ]);
  // A frozen order holds even when a status changes.
  const frozen = rows.map((r) => r.name);
  const later = shareMachineRows(machines.map((m) => (m.name === 'pi' ? { ...m, status: 'offline', reachable: false } : m)), capsFor, frozen);
  assert.deepEqual(later.map((r) => r.name), frozen);
  assert.equal(later[0].status, 'off');
});

test('the first status pass ends when no machine is still being asked', () => {
  assert.equal(firstStatusPassEnded(null), false);
  assert.equal(firstStatusPassEnded([]), false);
  assert.equal(firstStatusPassEnded([{ name: 'tower', status: 'asking' }]), false);
  assert.equal(firstStatusPassEnded([{ name: 'tower', status: 'answering' }, { name: 'pi', status: 'offline' }]), true);
});

test('the order settles once statuses are in and every answering machine has told its role', () => {
  const machines = [
    { name: 'tower', status: 'answering', reachable: true },
    { name: 'laptop', status: 'offline', reachable: false },
  ];
  assert.equal(shareOrderSettled(machines, () => null), false);
  assert.equal(shareOrderSettled(machines, () => ({ status: 'loading' })), false);
  assert.equal(shareOrderSettled(machines, () => ({ status: 'known' })), true);
  assert.equal(shareOrderSettled(machines, () => ({ status: 'unknown', error: { code: 'timeout' } })), true);
  assert.equal(shareOrderSettled([{ name: 'tower', status: 'asking' }], () => ({ status: 'known' })), false);
  // The dot shows whether a machine answers even where it cannot take files.
  const rows = shareMachineRows([{ name: 'nas', status: 'answering', reachable: true }], () => OBSERVER);
  assert.deepEqual([rows[0].status, rows[0].dot], ['unable', 'on']);
});

test('default machine: direct-share machine, else last sent to, else first reachable able, else first able', () => {
  const rows = [
    { name: 'pi', status: 'on', available: true },
    { name: 'tower', status: 'on', available: true },
    { name: 'laptop', status: 'off', available: true },
    { name: 'nas', status: 'unable', available: false },
  ];
  assert.equal(defaultShareMachine({ rows, shortcutMachine: 'laptop', memory: { machine: 'tower' } }), 'laptop');
  assert.equal(defaultShareMachine({ rows, memory: { machine: 'tower' } }), 'tower');
  assert.equal(defaultShareMachine({ rows, memory: { machine: 'nas' } }), 'pi');
  assert.equal(defaultShareMachine({ rows }), 'pi');
  assert.equal(defaultShareMachine({ rows: [rows[2], rows[3]] }), 'laptop');
  assert.equal(defaultShareMachine({ rows: [rows[3]] }), null);
  // Until all have answered, the first of several may still change.
  assert.equal(defaultShareMachine({ rows, settled: false }), null);
  assert.equal(defaultShareMachine({ rows, settled: false, memory: { machine: 'tower' } }), 'tower');
  assert.equal(defaultShareMachine({ rows: [rows[0]], settled: false }), 'pi');
});

test('machine sub lines', () => {
  assert.equal(machineSubLine('on'), 'On');
  assert.equal(machineSubLine('off'), 'Off');
  assert.equal(machineSubLine('checking'), 'Checking…');
  assert.equal(machineSubLine('unable'), 'Look only from this phone');
  assert.equal(machineSubLine('unable', { deviceNoun: 'tablet' }), 'Look only from this tablet');
});

// ── Summary ─────────────────────────────────────────────────────────────────────────────────────

test('summary lines for one file, many files, unknown sizes, links, and text', () => {
  assert.deepEqual(shareSummaryLines(summary(['IMG_2041.jpg'], [4_800_000])), {
    icon: 'image',
    name: 'IMG_2041.jpg',
    more: '',
    sub: '4.8 MB',
  });
  assert.deepEqual(shareSummaryLines(summary()), {
    icon: 'image',
    name: 'IMG_2041.jpg',
    more: ' and 2 more',
    sub: '3 items, 14 MB',
  });
  const mixed = shareSummaryLines(summary(['clip.mp4', 'notes.pdf'], [9_000_000, null]));
  assert.equal(mixed.icon, 'doc');
  assert.equal(mixed.sub, '2 items');
  assert.equal(shareSummaryLines(summary(['clip.mp4'], [null])).sub, '');
  assert.equal(shareSummaryLines(summary(['clip.mp4'], [3_000_000])).icon, 'video');

  const folder = { ...summary(['trip.jpg'], [31]), items: [{ name: 'trip.jpg', size: 31, folder: true }] };
  assert.equal(shareSummaryLines(folder).icon, 'files');

  const link = { ...summary([]), kind: 'link', count: 0, items: [], textPreview: 'https://docs.example/guide/start' };
  assert.deepEqual(shareSummaryLines(link), { icon: 'link', name: 'docs.example', more: '', sub: 'Link', plain: true });
  assert.equal(shareSummaryLines({ ...link, saveName: 'docs.example.url' }).sub, 'Link, saves as docs.example.url');

  const long = 'a'.repeat(70);
  const text = { ...summary([]), kind: 'text', count: 0, items: [], textPreview: `  ${long}\n` };
  const lines = shareSummaryLines(text);
  assert.equal(lines.icon, 'doc');
  assert.equal(lines.name, `${'a'.repeat(60)}…`);
  assert.equal(lines.sub, 'Text');

  assert.equal(shareSummaryLines({ ...summary([]), items: [] }), null);
  assert.equal(shareSummaryLines(null), null);
});

test('summary notes: skipped items and the item limit', () => {
  assert.deepEqual(shareSummaryNotes(summary()), []);
  assert.deepEqual(shareSummaryNotes({ ...summary(), skipped: 1, unread: ['trip/b'] }), [
    'trip/b could not be read and will not be sent.',
  ]);
  assert.deepEqual(shareSummaryNotes({ ...summary(), skipped: 2, truncated: true }), [
    '2 could not be read and will not be sent.',
    'Only the first 500 items are included. Share the rest again.',
  ]);
  assert.deepEqual(shareSummaryNotes({ ...summary(), folders: 1 }), ['Folders are not included.']);
});

// ── State from the transfer list (every row of the state table) ──────────────────────────────────

test('sending: preparing while nothing was sent, then sending with real numbers', () => {
  const s = summary();
  const preparing = deriveSendState({
    summary: s,
    send: SEND,
    transfers: [
      transfer('t0', { state: 'running', phase: 'preparing', phase_bytes: 400_000 }),
      transfer('t1'),
      transfer('t2'),
    ],
  });
  assert.equal(preparing.kind, 'sending');
  assert.equal(preparing.preparing, true);
  assert.equal(preparing.preparedBytes, 400_000);

  const sending = deriveSendState({
    summary: s,
    send: SEND,
    transfers: [
      transfer('t0', { state: 'done', bytes_done: 1_000_000 }),
      transfer('t1', { state: 'running', phase: 'preparing', phase_bytes: 10 }),
      transfer('t2'),
    ],
  });
  assert.equal(sending.kind, 'sending');
  assert.equal(sending.preparing, false, 'Once something was sent, the next item hashing stays on Sending');
  assert.equal(sending.k, 1);
  assert.equal(sending.sentBytes, 1_000_000);
  assert.equal(sending.totalBytes, 3_000_000);

  // Not in the list yet (the watch has not delivered): still sending.
  assert.equal(deriveSendState({ summary: s, send: SEND, transfers: [] }).kind, 'sending');
  // The machine is off: waiting for it.
  const waiting = deriveSendState({ summary: s, send: SEND, transfers: [transfer('t0', { state: 'running' })], targetStatus: 'off' });
  assert.equal(waiting.waiting, true);
  // So it says while nothing of it goes on, and not for one file whose answer was lost.
  for (const [second, expected] of [[{ state: 'queued', waiting: true }, true], [{ state: 'running' }, false]]) {
    const ofTwo = [transfer('t0', { state: 'running', waiting: true }), transfer('t1', second)];
    assert.equal(deriveSendState({ summary: s, send: SEND, transfers: ofTwo }).waiting, expected);
  }
});

test('paused states: Wi-Fi, Android, and by hand', () => {
  const s = summary();
  const paused = (reason) =>
    deriveSendState({
      summary: s,
      send: SEND,
      transfers: [transfer('t0', { state: 'done' }), transfer('t1', { state: 'paused', pausedReason: reason }), transfer('t2', { state: 'paused', pausedReason: reason })],
    });
  assert.equal(paused('wifi_only').kind, 'wifi');
  assert.equal(paused('fgs_timeout').kind, 'paused_android');
  assert.equal(paused('user').kind, 'paused');
  // Something still running wins over a member waiting for Wi-Fi.
  const mixed = deriveSendState({
    summary: s,
    send: SEND,
    transfers: [transfer('t0', { state: 'running' }), transfer('t1', { state: 'paused', pausedReason: 'wifi_only' }), transfer('t2')],
  });
  assert.equal(mixed.kind, 'sending');
});

test('finished states: done, renamed, unreachable, denied, view only, failed, gone, partial, stopped, no space', () => {
  const s = summary();
  const finished = (states) => deriveSendState({ summary: s, send: SEND, transfers: states.map((p, i) => transfer(`t${i}`, p)) });

  const done = finished([{ state: 'done', name: 'IMG_2041.jpg' }, { state: 'done', name: 'IMG_2042 (2).jpg' }, { state: 'done', name: 'IMG_2043.jpg' }]);
  assert.equal(done.kind, 'done');
  assert.deepEqual(done.renamed, [{ original: 'IMG_2042.jpg', saved: 'IMG_2042 (2).jpg' }]);

  const unreachable = { state: 'failed', error: { code: 'unreachable', message: 'tower did not answer.' } };
  assert.equal(finished([unreachable, unreachable, { ...unreachable, error: { code: 'timeout' } }]).kind, 'unreachable');

  const denied = { state: 'failed', error: { code: 'denied', message: 'no' } };
  assert.equal(finished([denied, denied, denied]).kind, 'denied');
  assert.equal(
    deriveSendState({ summary: s, send: SEND, transfers: [0, 1, 2].map((i) => transfer(`t${i}`, denied)), canWrite: false }).kind,
    'view_only',
  );

  const failed = finished([{ state: 'failed', error: { code: 'failed', message: 'Disk full.' } }, unreachable, unreachable]);
  assert.equal(failed.kind, 'failed');
  assert.equal(failed.error.code, 'failed');

  const gone = { state: 'failed', error: { code: 'not_found', reason: 'share_source_gone' } };
  // One more try helps while any of them can still be read.
  const buttons = (state) => shareView(state, { machine: 'tower' }).bar.map((b) => b.action);
  assert.deepEqual(buttons(finished([{ state: 'done' }, gone, unreachable])), ['done', 'retry']);
  assert.deepEqual(buttons(finished([{ state: 'done' }, gone, gone])), ['done']);
  assert.equal(finished([gone, unreachable, unreachable]).kind, 'unreachable');
  const goneInDetails = { state: 'failed', error: { code: 'not_found', details: { reason: 'share_source_gone' } } };
  assert.equal(finished([goneInDetails, goneInDetails, goneInDetails]).kind, 'gone');

  const noSpace = finished([{ state: 'failed', error: { code: 'failed', reason: 'no_space' } }, { state: 'cancelled' }, { state: 'cancelled' }]);
  assert.equal(noSpace.kind, 'no_space');
  assert.equal(noSpace.name, 'IMG_2041.jpg');

  const partial = finished([{ state: 'done' }, unreachable, unreachable]);
  assert.equal(partial.kind, 'partial');
  assert.equal(partial.k, 1);
  assert.deepEqual(partial.failedNames, ['IMG_2042.jpg', 'IMG_2043.jpg']);

  // Once cancelled, nothing is held that could be sent again, whatever failed before.
  const inPartly = { ...unreachable, unsent: { names: ['trip/a'], count: 1, total: 2 } };
  for (const states of [[inPartly, { state: 'cancelled' }, { state: 'done' }], [denied, denied, { state: 'cancelled' }], [gone, gone, gone]]) {
    const off = deriveSendState({ summary: s, send: SEND, transfers: states.map((p, i) => transfer(`t${i}`, p)), cancelled: true });
    assert.deepEqual([off.kind, buttons(off)], ['stopped', ['done']]);
  }
  const ending = deriveSendState({ summary: s, send: SEND, transfers: [transfer('t0', inPartly), transfer('t1', { state: 'running' }), transfer('t2')], cancelled: true });
  assert.equal(shareView(ending, {}).title, 'Stopping');

  const stopped = finished([{ state: 'done' }, { state: 'cancelled' }, { state: 'cancelled' }]);
  assert.equal(stopped.kind, 'stopped');
  assert.equal(stopped.k, 1);
  const folder = deriveSendState({
    summary: summary(['trip']),
    send: { ...SEND, ids: ['t0'] },
    transfers: [transfer('t0', { state: 'cancelled', unsent: { names: [], count: 2, total: 5 } })],
  });
  assert.deepEqual([folder.kind, folder.k, folder.n], ['stopped', 3, 5]);
  const inPart = finished([{ state: 'cancelled', unsent: { names: [], count: 2, total: 5 } }, { state: 'cancelled' }, { state: 'cancelled' }]);
  assert.equal(shareView(inPart, { machine: 'tower' }).sentence, 'What was already sent stays on tower.');
});

// ── Every string ────────────────────────────────────────────────────────────────────────────────

test('choose, reading, and empty states', () => {
  const choose = shareView({ kind: 'choose' }, { machine: 'tower' });
  assert.deepEqual(choose.bar, [{ action: 'send', label: 'Send to tower', primary: true, disabled: false }]);
  assert.equal(choose.back, 'cancel');
  assert.equal(choose.closeLabel, 'Cancel');
  assert.equal(shareView({ kind: 'choose' }, {}).bar[0].disabled, true);

  const reading = shareView({ kind: 'reading' });
  assert.deepEqual(reading.bar, []);
  assert.equal(reading.closeLabel, 'Cancel');

  const e1 = shareView({ kind: 'empty' });
  assert.equal(e1.title, 'Nothing to send');
  assert.equal(e1.sentence, "The app you shared from didn't give Legion access to that.");
  assert.deepEqual(e1.bar, [], 'the arrow closes it already');
  assert.equal(e1.back, 'close');
  assert.equal(shareView({ kind: 'empty', words: true }).sentence, 'Legion can send files, not text or links.');

  const e2 = shareView({ kind: 'no_machines' });
  assert.equal(e2.title, 'No machines yet');
  assert.equal(e2.sentence, 'Pair a machine, then share again.');
  assert.deepEqual(e2.bar.map((b) => b.label), ['Pair a machine']);

  const e3 = shareView({ kind: 'no_writable' }, { deviceNoun: 'tablet' });
  assert.equal(e3.title, 'No machine can take files from this tablet');
  assert.equal(e3.sentence, 'It may only look at your machines.');
});

test('sending strings: preparing, sending, waiting, notifications off', () => {
  const base = { n: 3, k: 1, totalBytes: 14_200_000, sentBytes: 6_100_000, sizeKnown: true };
  const preparing = shareView({ ...base, kind: 'sending', preparing: true, preparedBytes: 2_000_000, k: 0, sentBytes: 0 }, { machine: 'tower' });
  assert.equal(preparing.title, 'Preparing');
  assert.equal(preparing.sentence, '2 of 14 MB, checking before sending');
  assert.equal(preparing.progress.quiet, true);
  assert.equal(preparing.detail, 'You can leave. It keeps sending.');
  assert.deepEqual(preparing.bar.map((b) => b.label), ['Cancel']);
  assert.equal(preparing.back, 'hide');
  assert.equal(preparing.closeLabel, 'Hide');

  const sending = shareView({ ...base, kind: 'sending', preparing: false }, { machine: 'tower' });
  assert.equal(sending.title, 'Sending to tower');
  assert.equal(sending.sentence, '6.1 of 14 MB, 1 of 3 done');
  assert.equal(sending.progress.quiet, false);
  assert.equal(sending.progress.valueText, '6.1 of 14 megabytes');
  assert.equal(sending.announce, 'Sending to tower');
  assert.equal(sending.assertive, false);

  const one = shareView({ ...base, n: 1, k: 0, kind: 'sending' }, { machine: 'tower' });
  assert.equal(one.sentence, '6.1 of 14 MB');

  const unknown = shareView({ ...base, sizeKnown: false, kind: 'sending' }, { machine: 'tower' });
  assert.equal(unknown.sentence, '1 of 3 done');
  assert.equal(unknown.progress, null);

  const waiting = shareView({ ...base, kind: 'sending', waiting: true }, { machine: 'laptop' });
  assert.equal(waiting.title, 'Waiting for laptop');
  assert.equal(waiting.detail, 'Progress is in Activity.');

  const quiet = shareView({ ...base, kind: 'sending' }, { machine: 'tower', notifications: false });
  assert.equal(quiet.detail, 'You can leave. Progress is in Activity.');

  // Where nothing is sent without Legion, nobody is told to leave.
  for (const preparing of [true, false]) {
    const held = shareView({ ...base, kind: 'sending', preparing }, { machine: 'tower', mustStayOpen: true });
    assert.equal(held.detail, 'Keep Legion open until it is sent.');
  }

  const stopping = shareView({ ...base, kind: 'sending', stopping: true }, { machine: 'tower' });
  assert.deepEqual([stopping.title, stopping.detail, stopping.bar[0].disabled], ['Stopping', '', true]);
});

test('done strings: count, size, folder, one item, renamed', () => {
  const done = shareView({ kind: 'done', n: 3, k: 3, totalBytes: 14_200_000, sizeKnown: true, renamed: [] }, { machine: 'tower', dir: '~/Downloads' });
  assert.equal(done.title, 'Sent to tower');
  assert.equal(done.sentence, '3 items, 14 MB in Downloads');
  assert.deepEqual(done.bar.map((b) => b.label), ['Show in Files', 'Done']);
  assert.equal(done.back, 'done');

  const one = shareView({ kind: 'done', n: 1, k: 1, totalBytes: 1, sizeKnown: true, renamed: [] }, { machine: 'tower', dir: '~/Pictures', firstName: 'IMG_2041.jpg' });
  assert.equal(one.sentence, 'IMG_2041.jpg in Pictures');

  const noSize = shareView({ kind: 'done', n: 2, k: 2, sizeKnown: false, renamed: [] }, { machine: 'tower', dir: '~' });
  assert.equal(noSize.sentence, '2 items in Home');

  const renamedOne = shareView(
    { kind: 'done', n: 1, k: 1, sizeKnown: false, renamed: [{ original: 'IMG_2041.jpg', saved: 'IMG_2041 (2).jpg' }] },
    { machine: 'tower', firstName: 'IMG_2041.jpg' },
  );
  assert.match(renamedOne.sentence, /^IMG_2041 \(2\)\.jpg in /);
  assert.equal(renamedOne.detail, 'IMG_2041.jpg already existed there.');
  const renamedMany = shareView(
    { kind: 'done', n: 3, k: 3, sizeKnown: false, renamed: [{ original: 'a', saved: 'a (2)' }, { original: 'b', saved: 'b (2)' }] },
    { machine: 'tower' },
  );
  assert.equal(renamedMany.detail, '2 already existed there and were saved with a number in the name.');
});

test('a name the machine could not take is not said to have been taken', () => {
  const done = (names, saved, extra = {}) => {
    const s = summary(names, names.map(() => 1));
    const send = { ...SEND, ids: names.map((_, i) => `t${i}`) };
    const transfers = names.map((_, i) => transfer(`t${i}`, { state: 'done', name: saved[i], ...extra }));
    const screen = deriveSendState({ summary: s, send, transfers });
    const { sentence, detail } = shareView(screen, { machine: 'winbox', dir: '~/Downloads', firstName: names[0] });
    return [sentence, detail];
  };
  assert.deepEqual(done(['c\\d.txt'], ['c_d.txt']), ['c\\d.txt in Downloads', 'Saved as c_d.txt.']);
  assert.deepEqual(done(['a (1).txt'], ['a (1) (2).txt']), ['a (1) (2).txt in Downloads', 'a (1).txt already existed there.']);
  assert.equal(done(['abcdef.txt'], ['abc (2).txt'])[1], 'abcdef.txt already existed there.');
  assert.equal(done(['a', 'x?', '.env'], ['a (2)', 'x_', '.env'])[1], 'a already existed there and was saved as a (2). x? was saved as x_.');
  assert.equal(done(['a?', 'x?'], ['a_', 'x_'])[1], "2 names can't be used on winbox and were changed.");
  // What a folder holds is not the folder.
  const inside = { renamed: [{ original: 'aux.c', saved: '_aux.c' }] };
  assert.deepEqual(done(['trip'], ['trip'], inside), ['trip in Downloads', 'aux.c was saved as _aux.c.']);
});

test('a folder of which some files arrived says how many, and which did not', () => {
  const failed = (unsent, error = { code: 'failed', message: 'x could not be sent.' }) => transfer('t0', { state: 'failed', error, unsent });
  const view = (transfers, names = ['trip']) => {
    const send = { ...SEND, ids: names.map((_, i) => `t${i}`) };
    return shareView(deriveSendState({ summary: summary(names, names.map(() => 1)), send, transfers }), { machine: 'tower' });
  };
  const one = view([failed({ names: ['trip/a'], count: 1, total: 31 })]);
  assert.deepEqual([one.title, one.sentence], ['30 of 31 sent', "trip/a couldn't be sent."]);
  const many = view([failed({ names: ['trip/a', 'trip/b', 'trip/c', 'trip/d'], count: 40, total: 50 })]);
  assert.equal(many.sentence, "trip/a, trip/b, trip/c and 37 more couldn't be sent.");
  const gone = { code: 'failed', message: 'a can no longer be read.', named: true };
  assert.equal(view([failed({ names: ['trip/a'], count: 1, total: 2 }, gone)]).sentence, 'a can no longer be read.');
  const full = { code: 'failed', message: 'No space left.' };
  const stopped = view([failed({ names: [], count: 90, total: 100 }, full)]);
  assert.deepEqual([stopped.title, stopped.sentence], ['10 of 100 sent', 'No space left.']);
  const two = view([failed({ names: ['trip/a'], count: 1, total: 2 }), transfer('t1', { state: 'failed', error: { code: 'denied' } })], ['trip', 'b']);
  assert.deepEqual([two.title, two.sentence], ['Only partly sent to tower', "trip/a and b couldn't be sent."]);
});

test('what may have arrived without an answer is not said to be missing', () => {
  const view = (items, names = items.map((_, i) => `f${i}`)) => {
    const transfers = items.map((item, i) => transfer(`t${i}`, { unsure: true, ...item }));
    const { title, sentence } = shareView(
      deriveSendState({ summary: summary(names, names.map(() => 1)), send: { ...SEND, ids: transfers.map((t) => t.id) }, transfers }),
      { machine: 'tower' },
    );
    return `${title}. ${sentence}`;
  };
  const lost = { state: 'failed', error: { code: 'unreachable' } };
  const no = { state: 'failed', error: { code: 'denied' }, unsure: false };
  assert.equal(view([{ state: 'done', unsure: false }, lost]), 'At least 1 of 2 sent. f1 may not have arrived.');
  assert.match(view([lost, no]), /^Couldn't reach tower\./);
  assert.match(view([{ ...no, unsure: true }, no]), /^May not have arrived on tower\./);
  assert.match(view([{ ...lost, unsent: { names: [], count: 2, total: 3 } }]), /^At least 1 of 3 sent\./);
  assert.equal(view([{ state: 'cancelled' }]), 'Stopped. It may already be on tower.');
  assert.equal(view([{ state: 'cancelled' }, { state: 'cancelled', unsure: false }]), 'Stopped. What was already sent stays on tower.');
  assert.equal(view([{ state: 'done', unsure: false }, { state: 'cancelled' }]), 'Stopped. At least 1 of 2 were already sent and stay on tower.');
});

test('a button that could not do anything is left out', () => {
  const actions = (screen, ctx) => shareView(screen, { machine: 'tower', ...ctx }).bar.map((b) => b.action);
  assert.deepEqual(actions({ kind: 'done', n: 1, k: 1 }, { canList: false }), ['done']);
  assert.deepEqual(actions({ kind: 'denied' }, { onlyMachine: true }), ['cancel']);
});

test('problem strings and the one way forward each offers', () => {
  const ctx = { machine: 'tower', dir: '~/Downloads', role: 'observer', deviceNoun: 'phone' };
  const p1 = shareView({ kind: 'unreachable', n: 3, k: 0 }, ctx);
  assert.equal(p1.title, "Couldn't reach tower");
  assert.equal(p1.sentence, 'It may be off or away from the network. Nothing was lost.');
  assert.deepEqual(p1.bar.map((b) => b.label), ['Cancel', 'Try again']);
  assert.equal(p1.assertive, true);
  assert.equal(p1.back, 'hide');

  const p2 = shareView({ kind: 'denied' }, { ...ctx, role: 'editor' });
  assert.equal(p2.title, "This phone can't add files to Downloads on tower");
  assert.equal(p2.sentence, 'Its access there: Change files.');
  assert.deepEqual(p2.bar.map((b) => b.label), ['Cancel', 'Change machine']);

  const p3 = shareView({ kind: 'view_only' }, ctx);
  assert.equal(p3.title, 'This phone can only look at tower');
  assert.equal(p3.sentence, '');

  const p4 = shareView({ kind: 'failed', error: { code: 'failed', message: 'The disk is full.' } }, ctx);
  assert.equal(p4.title, "Couldn't send to tower");
  assert.equal(p4.sentence, 'The disk is full.');
  assert.deepEqual(p4.bar.map((b) => b.label), ['Cancel', 'Try again']);

  const p5 = shareView({ kind: 'gone' }, ctx);
  assert.equal(p5.title, 'These files can no longer be read');
  assert.equal(p5.sentence, 'Share them again from the app you were in.');
  assert.deepEqual(p5.bar, []);
  assert.equal(p5.back, 'close');
  const one = shareView({ kind: 'gone', n: 1 }, ctx);
  assert.equal(one.title, 'This file can no longer be read');
  assert.equal(one.sentence, 'Share it again from the app you were in.');

  const p6 = shareView({ kind: 'partial', n: 6, k: 1, failedNames: ['a.jpg', 'b.jpg', 'c.jpg', 'd.jpg', 'e.jpg'] }, ctx);
  assert.equal(p6.title, '1 of 6 sent');
  assert.equal(p6.sentence, "a.jpg, b.jpg, c.jpg and 2 more couldn't be sent.");
  assert.deepEqual(p6.bar.map((b) => b.label), ['Done', 'Try again']);
  assert.equal(
    shareView({ kind: 'partial', n: 3, k: 1, failedNames: ['a.jpg', 'b.jpg'] }, ctx).sentence,
    "a.jpg and b.jpg couldn't be sent.",
  );
  assert.equal(shareView({ kind: 'partial', n: 2, k: 1, failedNames: ['a.jpg'] }, ctx).sentence, "a.jpg couldn't be sent.");

  const p7 = shareView({ kind: 'wifi' }, ctx);
  assert.equal(p7.title, 'Waiting for Wi-Fi');
  assert.equal(p7.sentence, 'Large transfers wait for Wi-Fi. You can change this in Settings.');
  assert.deepEqual(p7.bar.map((b) => b.label), ['Cancel']);

  const p8 = shareView({ kind: 'paused_android' }, ctx);
  assert.equal(p8.title, 'Paused by Android');
  assert.equal(p8.sentence, 'It limits how long apps may send in the background.');
  assert.deepEqual(p8.bar.map((b) => b.label), ['Cancel', 'Resume']);
  assert.equal(p8.back, 'hide');

  const p9 = shareView({ kind: 'stopped', n: 3, k: 2 }, ctx);
  assert.equal(p9.title, 'Stopped');
  assert.equal(p9.sentence, '2 of 3 were already sent and stay on tower.');
  assert.deepEqual(p9.bar.map((b) => b.label), ['Done']);

  const p10 = shareView({ kind: 'no_space', name: 'clip.mp4' }, ctx);
  assert.equal(p10.title, 'Not enough space on this phone to prepare clip.mp4');
});

test('sealed-session and relay refusals keep the existing wording', () => {
  const sealed = { code: 'denied', message: 'x', details: { reason: 'sealed_required' } };
  const view = shareView({ kind: 'failed', error: sealed }, { machine: 'tower' });
  assert.equal(typeof view.sentence, 'string');
  assert.ok(view.sentence.length > 0);
});

test('technical details add the error code; byte pairs read in words', () => {
  const view = shareView({ kind: 'failed', error: { code: 'failed', message: 'Disk full.' } }, { machine: 'tower', technical: true });
  assert.equal(view.code, 'failed');
  assert.equal(bytePairInWords(6_100_000, 14_200_000), '6.1 of 14 megabytes');
  assert.equal(bytePairInWords(500, 900), '500 of 900 bytes');
});

test('kind groups', () => {
  assert.ok(isSendingKind('sending') && isSendingKind('wifi') && isSendingKind('paused_android') && isSendingKind('paused'));
  assert.ok(!isSendingKind('done'));
  for (const kind of ['unreachable', 'denied', 'view_only', 'failed', 'gone', 'partial', 'no_space']) assert.ok(isProblemKind(kind));
  assert.ok(!isProblemKind('stopped') && !isProblemKind('done'));
});

test('a computer names its own reason when dropped files cannot be sent', () => {
  const why = (ctx) => shareView({ kind: 'empty' }, { ownFiles: true, ...ctx }).sentence;
  assert.equal(why({ folders: 2 }), 'Legion can send files, not folders.');
  assert.equal(why({}), 'This could not be read. Try again.');
  assert.equal(why({ unread: ['trip/locked', 'b'] }), 'trip/locked and b could not be read. Try again.');
  assert.notDeepEqual(shareView({ kind: 'gone' }, { ownFiles: true }), shareView({ kind: 'gone' }, {}));
});
