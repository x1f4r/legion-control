import test from 'node:test';
import assert from 'node:assert/strict';

import {
  applyPathChange,
  applyPathRemoved,
  buildFindItHref,
  createMachineMatcher,
  isFileNotFoundError,
  pathMatchesTarget,
  rewriteMatchedPath,
} from '../path-change.js';
import {
  readFolderViewMode,
  readRecentDestinations,
  readRecentFiles,
  recordRecentDestination,
  recordRecentFile,
  writeFolderViewMode,
} from '../files-store.js';
import { createMusicController } from '../music-controller.js';
import { createResumeStore } from '../player.js';
import { parseRoute } from '../route.js';

function makeMemoryStorage() {
  const map = new Map();
  return {
    getItem(k) {
      return map.has(k) ? map.get(k) : null;
    },
    setItem(k, v) {
      map.set(k, String(v));
    },
    removeItem(k) {
      map.delete(k);
    },
    get length() {
      return map.size;
    },
    key(i) {
      return [...map.keys()][i] ?? null;
    },
  };
}

test('pathMatchesTarget and rewriteMatchedPath enforce separator boundaries and Windows case rules', () => {
  assert.equal(pathMatchesTarget('/home/me/a/plan.md', '/home/me/a', true), true);
  assert.equal(pathMatchesTarget('/home/me/a/plan.md', '/home/me/a', false), false);
  assert.equal(pathMatchesTarget('/home/me/ab/plan.md', '/home/me/a', true), false);

  assert.equal(
    rewriteMatchedPath('/home/me/notes/sub/plan.md', '/home/me/notes', '/home/me/writing', true),
    '/home/me/writing/sub/plan.md',
  );
  assert.equal(
    rewriteMatchedPath('/home/me/notes-extra/plan.md', '/home/me/notes', '/home/me/writing', true),
    null,
  );
  assert.equal(
    rewriteMatchedPath('c:/users/me/NOTES/Sub/Plan.md', 'C:\\Users\\me\\Notes', 'C:\\Users\\me\\Writing', true),
    'C:\\Users\\me\\Writing\\Sub\\Plan.md',
  );
});

test('a backslash at the end of a Unix name stays', () => {
  assert.equal(rewriteMatchedPath('/home/me/a', '/home/me/a', '/home/me/odd\\'), '/home/me/odd\\');
  assert.equal(rewriteMatchedPath('/home/me/a/b', '/home/me/a', '/home/me/odd\\', true), '/home/me/odd\\/b');
  assert.equal(rewriteMatchedPath('~\\a\\b', '~\\a', '~\\c\\', true), '~\\c\\b');
});

test('applyPathChange updates recents, recent destinations, view modes, resume positions, music, and route', () => {
  const storage = makeMemoryStorage();
  recordRecentFile(storage, {
    machine: 'tower',
    path: '/home/me/notes/plan.md',
    name: 'plan.md',
    kind: 'file',
    category: 'text',
  });
  recordRecentFile(storage, {
    machine: 'tower',
    path: '/home/me/notes-other/keep.md',
    name: 'keep.md',
    kind: 'file',
    category: 'text',
  });
  recordRecentFile(storage, {
    machine: 'pi',
    path: '/home/me/notes/plan.md',
    name: 'plan.md',
    kind: 'file',
    category: 'text',
  });
  recordRecentDestination(storage, 'tower', '/home/me/notes/sub');
  writeFolderViewMode(storage, 'tower', '/home/me/notes', 'grid');
  writeFolderViewMode(storage, 'tower', '/home/me/notes/sub', 'grid');
  writeFolderViewMode(storage, 'tower', '/home/me/notes-other', 'grid');

  const resume = createResumeStore(storage);
  resume.save(
    { machine: 'tower', path: '/home/me/notes/clip.mp4', size: 1234, mtime: '2026-01-01T00:00:00Z' },
    142.5,
    1800,
  );

  let replacedHref = null;
  const musicCalls = [];
  const musicController = {
    applyPathChange(...args) {
      musicCalls.push(args);
      return true;
    },
  };

  // 1. Rename a file directly: recent name updates too.
  const r1 = applyPathChange('tower', '/home/me/notes/plan.md', '/home/me/notes/roadmap.md', 'file', {
    storage,
    musicController,
    route: {
      section: 'files',
      view: 'folder',
      machine: 'tower',
      path: '/home/me/notes',
      viewer: { machine: 'tower', path: '/home/me/notes/plan.md' },
    },
    replaceHref: (href) => {
      replacedHref = href;
    },
  });
  assert.equal(r1.recentsChanged, true);
  const recents1 = readRecentFiles(storage);
  const towerMoved = recents1.find((x) => x.machine === 'tower' && x.path === '/home/me/notes/roadmap.md');
  assert.ok(towerMoved);
  assert.equal(towerMoved.name, 'roadmap.md');
  // Boundary and other machine untouched.
  assert.ok(recents1.some((x) => x.machine === 'tower' && x.path === '/home/me/notes-other/keep.md'));
  assert.ok(recents1.some((x) => x.machine === 'pi' && x.path === '/home/me/notes/plan.md'));
  assert.equal(parseRoute(replacedHref).viewer.path, '/home/me/notes/roadmap.md');
  assert.equal(musicCalls.length, 1);

  // 2. Rename the folder: recents, recentDirs, viewModes, resume, and folder/viewer route all move.
  replacedHref = null;
  const r2 = applyPathChange('tower', '/home/me/notes', '/home/me/writing', 'dir', {
    storage,
    musicController,
    route: {
      section: 'files',
      view: 'folder',
      machine: 'tower',
      path: '/home/me/notes',
      viewer: { machine: 'tower', path: '/home/me/notes/roadmap.md' },
    },
    replaceHref: (href) => {
      replacedHref = href;
    },
  });
  assert.equal(r2.recentsChanged, true);
  assert.equal(r2.recentDirsChanged, true);
  assert.equal(r2.viewModesChanged, true);
  assert.equal(r2.resumeChanged, true);

  const recents2 = readRecentFiles(storage);
  assert.ok(recents2.some((x) => x.machine === 'tower' && x.path === '/home/me/writing/roadmap.md'));
  assert.deepEqual(readRecentDestinations(storage, 'tower'), ['/home/me/writing/sub']);
  assert.equal(readFolderViewMode(storage, 'tower', '/home/me/writing'), 'grid');
  assert.equal(readFolderViewMode(storage, 'tower', '/home/me/writing/sub'), 'grid');
  assert.equal(readFolderViewMode(storage, 'tower', '/home/me/notes'), null);
  assert.equal(readFolderViewMode(storage, 'tower', '/home/me/notes-other'), 'grid');

  // Resume position survived under the new path with exact same size+mtime!
  const resumedPos = createResumeStore(storage).load(
    { machine: 'tower', path: '/home/me/writing/clip.mp4', size: 1234, mtime: '2026-01-01T00:00:00Z' },
    1800,
  );
  assert.equal(resumedPos, 142.5);
  const parsedRoute = parseRoute(replacedHref);
  assert.equal(parsedRoute.path, '/home/me/writing');
  assert.equal(parsedRoute.viewer.path, '/home/me/writing/roadmap.md');
});

test('applyPathChange and applyPathRemoved treat local aliases as the same machine', () => {
  const storage = makeMemoryStorage();
  recordRecentFile(storage, {
    machine: 'local',
    path: '/home/me/docs/a.md',
    name: 'a.md',
    kind: 'file',
  });
  recordRecentFile(storage, {
    machine: 'This computer',
    path: '/home/me/docs/b.md',
    name: 'b.md',
    kind: 'file',
  });
  const matcher = createMachineMatcher('studio', { localNode: 'studio' });
  assert.equal(matcher('local'), true);
  assert.equal(matcher('This computer'), true);
  assert.equal(matcher('studio'), true);
  assert.equal(matcher('tower'), false);

  applyPathChange('studio', '/home/me/docs', '/home/me/papers', 'dir', {
    storage,
    localNode: 'studio',
  });
  const recents = readRecentFiles(storage);
  assert.deepEqual(
    recents.map((x) => x.path).sort(),
    ['/home/me/papers/a.md', '/home/me/papers/b.md'],
  );

  let closed = false;
  applyPathRemoved('studio', '/home/me/papers', 'dir', {
    storage,
    localNode: 'studio',
    route: {
      section: 'files',
      view: 'folder',
      machine: 'local',
      path: '/home/me/papers',
      viewer: { machine: 'local', path: '/home/me/papers/a.md' },
    },
    closeViewer: () => {
      closed = true;
    },
  });
  assert.equal(readRecentFiles(storage).length, 0);
  assert.equal(closed, true);
});

test('buildFindItHref builds the existing search route with machine, parent, and file name', () => {
  const href = buildFindItHref('tower', '/home/me/notes/plan.md');
  const parsed = parseRoute(href);
  assert.equal(parsed.section, 'files');
  assert.equal(parsed.view, 'search');
  assert.equal(parsed.machine, 'tower');
  assert.equal(parsed.path, '/home/me/notes');
  assert.equal(parsed.query.q, 'plan.md');

  const customRoot = buildFindItHref('tower', '/home/me/notes/sub/plan.md', {
    searchRoot: '/home/me',
  });
  const parsedCustom = parseRoute(customRoot);
  assert.equal(parsedCustom.path, '/home/me');
  assert.equal(parsedCustom.query.q, 'plan.md');
});

test('isFileNotFoundError distinguishes missing files from unknown or unpaired machines', () => {
  assert.equal(isFileNotFoundError({ code: 'not_found', message: 'No such file or directory' }), true);
  assert.equal(isFileNotFoundError({ code: 'not_found', details: { reason: 'unknown_machine' } }), false);
  assert.equal(
    isFileNotFoundError({ code: 'not_found', message: 'Machine tower is not paired on this device.' }),
    false,
  );
  assert.equal(isFileNotFoundError({ code: 'denied', message: 'Permission denied' }), false);
  assert.equal(isFileNotFoundError({ code: 'unreachable', message: 'Offline' }), false);
});

test('music controller updates native Android Media3 queue with loadQueue + seek on playing or sibling rename', async () => {
  const storage = makeMemoryStorage();
  const loadCalls = [];
  const commands = [];
  let dismissed = 0;
  let stateCb = null;

  const nativeAudio = {
    async loadQueue(payload) {
      loadCalls.push(payload);
    },
    async command(name, payload) {
      commands.push({ name, payload });
    },
    async setModes() {},
    async dismiss() {
      dismissed += 1;
    },
    async getState() {
      return { loaded: false };
    },
    onState(fn) {
      stateCb = fn;
      return () => {
        stateCb = null;
      };
    },
  };

  const link = {
    nativeAudio,
    async call() {
      return {};
    },
  };

  const controller = createMusicController({ link, storage });
  const track1 = { path: '/home/me/Music/01.mp3', name: '01.mp3', kind: 'file' };
  const track2 = { path: '/home/me/Music/02.mp3', name: '02.mp3', kind: 'file' };
  controller.openTrack({
    machine: 'tower',
    path: track1.path,
    entry: track1,
    siblings: [track1, track2],
    autoPlay: true,
  });
  // Simulate native player reporting position 42.5s while playing.
  stateCb?.({
    loaded: true,
    machine: 'tower',
    path: track1.path,
    name: '01.mp3',
    playing: true,
    positionMs: 42_500,
    durationMs: 180_000,
  });

  // 1. Renaming a sibling track updates queue metadata without reloading/restarting the active
  //    native track; advancing with next() flushes loadQueue onto the renamed sibling.
  loadCalls.length = 0;
  commands.length = 0;
  const changedSibling = controller.applyPathChange(
    'tower',
    '/home/me/Music/02.mp3',
    '/home/me/Music/02-renamed.mp3',
    false,
  );
  assert.equal(changedSibling, true);
  await Promise.resolve();
  assert.equal(dismissed, 0);
  assert.equal(loadCalls.length, 0, 'sibling rename must not restart the active Android Media3 track');
  assert.equal(controller.getState().queue.next?.path, '/home/me/Music/02-renamed.mp3');

  // Advancing to next() flushes the deferred queue directly onto the renamed track.
  controller.next();
  await Promise.resolve();
  assert.equal(loadCalls.length, 1);
  assert.deepEqual(
    loadCalls[0].tracks.map((t) => t.path),
    ['/home/me/Music/01.mp3', '/home/me/Music/02-renamed.mp3'],
  );
  assert.equal(loadCalls[0].startIndex, 1);
  assert.equal(loadCalls[0].autoPlay, true);

  // Restore position on track 2 at 42.5s and rename the active playing track itself.
  stateCb?.({
    loaded: true,
    machine: 'tower',
    path: '/home/me/Music/02-renamed.mp3',
    name: '02-renamed.mp3',
    playing: true,
    positionMs: 42_500,
    durationMs: 180_000,
  });

  // 2. Renaming the active playing track reloads the native queue in place + seeks without dismissing.
  loadCalls.length = 0;
  commands.length = 0;
  const changedCurrent = controller.applyPathChange(
    'tower',
    '/home/me/Music/02-renamed.mp3',
    '/home/me/Music/02-final.mp3',
    false,
  );
  assert.equal(changedCurrent, true);
  await Promise.resolve();
  assert.equal(dismissed, 0);
  assert.equal(controller.getState().path, '/home/me/Music/02-final.mp3');
  assert.equal(loadCalls.length, 1);
  assert.deepEqual(
    loadCalls[0].tracks.map((t) => t.path),
    ['/home/me/Music/01.mp3', '/home/me/Music/02-final.mp3'],
  );
  assert.equal(loadCalls[0].startIndex, 1);
  assert.equal(loadCalls[0].autoPlay, true);
  assert.deepEqual(commands, [{ name: 'seek', payload: { positionMs: 42_500 } }]);

  // 3. Renaming the previous sibling while near start of track 2 + tapping prev() flushes loadQueue
  //    onto the renamed previous track (kills UA4).
  stateCb?.({
    loaded: true,
    machine: 'tower',
    path: '/home/me/Music/02-final.mp3',
    name: '02-final.mp3',
    playing: true,
    positionMs: 1_000,
    durationMs: 180_000,
  });
  loadCalls.length = 0;
  commands.length = 0;
  controller.applyPathChange('tower', '/home/me/Music/01.mp3', '/home/me/Music/01-intro.mp3', false);
  assert.equal(loadCalls.length, 0);
  controller.prev();
  await Promise.resolve();
  assert.equal(loadCalls.length, 1);
  assert.equal(loadCalls[0].startIndex, 0);
  assert.equal(loadCalls[0].tracks[0].path, '/home/me/Music/01-intro.mp3');

  // 4. Deleting the last sibling while track 1 plays (repeat off): if Media3 auto-advances onto
  //    the deleted path, playback stops instead of restarting from track 1 (N-b & kills UA3).
  stateCb?.({
    loaded: true,
    machine: 'tower',
    path: '/home/me/Music/01-intro.mp3',
    name: '01-intro.mp3',
    playing: true,
    positionMs: 175_000,
    durationMs: 180_000,
  });
  loadCalls.length = 0;
  commands.length = 0;
  controller.applyPathRemoved('tower', '/home/me/Music/02-final.mp3', false);
  assert.equal(loadCalls.length, 0);
  stateCb?.({
    loaded: true,
    machine: 'tower',
    path: '/home/me/Music/02-final.mp3',
    name: '02-final.mp3',
    playing: true,
    positionMs: 0,
    durationMs: 180_000,
  });
  await Promise.resolve();
  assert.equal(loadCalls.length, 0, 'deleting last sibling with repeat off must not restart track 1');
  assert.equal(controller.getState().playing, false);
  assert.ok(commands.some((c) => c.name === 'pause'));

  // Follow-up paused callback from Media3 still pointing at the deleted track must not adopt it,
  // and tapping Play must reload the cleaned queue onto the current track rather than sending a
  // bare 'play' command onto the deleted item (A1).
  stateCb?.({
    loaded: true,
    machine: 'tower',
    path: '/home/me/Music/02-final.mp3',
    name: '02-final.mp3',
    playing: false,
    positionMs: 0,
    durationMs: 180_000,
  });
  assert.equal(controller.getState().path, '/home/me/Music/01-intro.mp3');
  loadCalls.length = 0;
  commands.length = 0;
  controller.play();
  await Promise.resolve();
  assert.equal(loadCalls.length, 1, 'Play after dirty stop must flush cleaned native queue');
  assert.deepEqual(
    loadCalls[0].tracks.map((t) => t.path),
    ['/home/me/Music/01-intro.mp3'],
  );
  assert.equal(loadCalls[0].startIndex, 0);
  assert.equal(loadCalls[0].autoPlay, true);
  assert.equal(
    commands.some((c) => c.name === 'play'),
    false,
    'Play after dirty stop must not send bare play onto the deleted track',
  );

  // 5. With repeat='folder' and only one track left after deleting the last sibling, auto-advance
  //    onto the deleted path repeats the sole remaining track (A2).
  controller.openTrack({
    machine: 'tower',
    path: track1.path,
    entry: track1,
    siblings: [track1, track2],
    autoPlay: true,
  });
  controller.cycleRepeat(); // off -> folder
  stateCb?.({
    loaded: true,
    machine: 'tower',
    path: track1.path,
    name: '01.mp3',
    playing: true,
    positionMs: 175_000,
    durationMs: 180_000,
    repeat: 'folder',
  });
  loadCalls.length = 0;
  commands.length = 0;
  controller.applyPathRemoved('tower', track2.path, false);
  stateCb?.({
    loaded: true,
    machine: 'tower',
    path: track2.path,
    name: '02.mp3',
    playing: true,
    positionMs: 0,
    durationMs: 180_000,
    repeat: 'folder',
  });
  await Promise.resolve();
  assert.equal(loadCalls.length, 1, 'repeat=folder with one remaining track must reload it');
  assert.deepEqual(
    loadCalls[0].tracks.map((t) => t.path),
    [track1.path],
  );
  assert.equal(loadCalls[0].autoPlay, true);

  controller.dispose();
});
