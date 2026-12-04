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
