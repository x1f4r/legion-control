// Unified device-local path-change and path-removal updates across Files stores, resume positions,
// live audio playback, and active routes.

import { baseFileName, isUnixPath, parentFilePath } from './files.js';
import {
  renamePathInRecents,
  removePathFromRecents,
  renamePathInRecentDestinations,
  removePathFromRecentDestinations,
  renamePathInViewModes,
  removePathFromViewModes,
} from './files-store.js';
import { callWithTimeout } from './fleet.js';
import { LOCAL_PIPE_CONNECTION, PENDING_LOCAL_MACHINE_NAME, isRealMachineName } from './local-machine.js';
import { createResumeStore } from './player.js';
import { routeHref } from './route.js';

function isWindowsDrivePath(p) {
  return typeof p === 'string' && /^[a-zA-Z]:[\\/]/.test(p);
}

function isWindowsUncPath(p) {
  return typeof p === 'string' && p.startsWith('\\\\') && p.slice(2).split(/[\\/]/).filter(Boolean).length >= 2;
}

function trimTrailingSeps(p) {
  if (!p || p === '/' || p === '~') return p;
  if (isWindowsDrivePath(p) && p.length === 3) return p;
  const trimmed = p.replace(isUnixPath(p) ? /\/+$/ : /[\\/]+$/, '');
  if (!trimmed) return '/';
  if (isWindowsDrivePath(p) && trimmed.length === 2) return p.slice(0, 3);
  return trimmed;
}

export function normalizePathForCompare(raw) {
  if (typeof raw !== 'string' || !raw) return '';
  const path = raw.trim();
  if (path === '~') return '~';
  if (isWindowsUncPath(path)) {
    const parts = path
      .slice(2)
      .split(/[\\/]/)
      .filter((s) => s && s !== '.')
      .map((s) => s.toLowerCase());
    if (parts.length < 2) return path.toLowerCase();
    return `//${parts.join('/')}`;
  }
  if (isWindowsDrivePath(path)) {
    const drive = path[0].toLowerCase();
    const segs = path
      .slice(3)
      .split(/[\\/]/)
      .filter((s) => s && s !== '.')
      .map((s) => s.toLowerCase());
    return segs.length ? `${drive}:/${segs.join('/')}` : `${drive}:/`;
  }
  if (path.startsWith('~/') || path.startsWith('~\\')) {
    const isWin = path.startsWith('~\\');
    const segs = path
      .slice(2)
      .split(isWin ? /[\\/]/ : '/')
      .filter((s) => s && s !== '.');
    return segs.length ? `~/${segs.join('/')}` : '~';
  }
  if (path.startsWith('/')) {
    const segs = path
      .slice(1)
      .split('/')
      .filter((s) => s && s !== '.');
    return segs.length ? `/${segs.join('/')}` : '/';
  }
  return path;
}

function segmentsAfterRoot(path) {
  if (!path || path === '~') return [];
  if (isWindowsUncPath(path)) {
    return path
      .slice(2)
      .split(/[\\/]/)
      .filter((s) => s && s !== '.')
      .slice(2);
  }
  if (isWindowsDrivePath(path)) {
    return path
      .slice(3)
      .split(/[\\/]/)
      .filter((s) => s && s !== '.');
  }
  if (path.startsWith('~\\')) {
    return path
      .slice(2)
      .split(/[\\/]/)
      .filter((s) => s && s !== '.');
  }
  if (path.startsWith('~/')) {
    return path
      .slice(2)
      .split('/')
      .filter((s) => s && s !== '.');
  }
  if (path.startsWith('/')) {
    return path
      .slice(1)
      .split('/')
      .filter((s) => s && s !== '.');
  }
  return [];
}

/**
 * Returns `true` when `candidate` equals `target` or (when `isDir` is true) lies strictly inside
 * `target` at a path separator boundary.
 */
export function pathMatchesTarget(candidate, target, isDir = false) {
  const cNorm = normalizePathForCompare(candidate);
  const tNorm = normalizePathForCompare(target);
  if (!cNorm || !tNorm) return false;
  if (cNorm === tNorm) return true;
  if (!isDir) return false;
  if (tNorm === '/' || tNorm.endsWith(':/')) {
    return cNorm.startsWith(tNorm) && cNorm.length > tNorm.length;
  }
  return cNorm.startsWith(`${tNorm}/`);
}

/**
 * Rewrites `candidate` when it matches `from` (or lies inside `from` when `isDir` is true),
 * preserving original-case descendant segments and separator style. Returns `null` if unaffected.
 */
export function rewriteMatchedPath(candidate, from, to, isDir = false) {
  if (!pathMatchesTarget(candidate, from, isDir)) return null;
  const cNorm = normalizePathForCompare(candidate);
  const fNorm = normalizePathForCompare(from);
  const cleanTo = trimTrailingSeps(to);
  if (cNorm === fNorm) {
    return cleanTo;
  }
  const cSegs = segmentsAfterRoot(candidate);
  const fSegs = segmentsAfterRoot(from);
  const remaining = cSegs.slice(Math.min(fSegs.length, cSegs.length));
  if (remaining.length === 0) return cleanTo;
  const useBackslash =
    (isWindowsDrivePath(cleanTo) || isWindowsUncPath(cleanTo) || cleanTo.startsWith('~\\')) &&
    (cleanTo.includes('\\') || String(candidate).includes('\\'));
  const sep = useBackslash ? '\\' : '/';
  const base = (isUnixPath(cleanTo) ? /\/$/ : /[\\/]$/).test(cleanTo) ? cleanTo : `${cleanTo}${sep}`;
  return `${base}${remaining.join(sep)}`;
}

/**
 * Returns a predicate matching `machine`, treating `"local"`, `"This computer"`, and the real
 * local node name as aliases for the same computer.
 */
export function createMachineMatcher(machine, { localNode = null, isLocalMachine = null } = {}) {
  const target = String(machine || '').trim();
  if (!target) return () => false;
  const localAliases = new Set();
  const targetIsLocal =
    target === LOCAL_PIPE_CONNECTION ||
    target === PENDING_LOCAL_MACHINE_NAME ||
    (typeof isLocalMachine === 'function' && Boolean(isLocalMachine(target))) ||
    (isRealMachineName(localNode) && target === localNode);
  if (targetIsLocal) {
    localAliases.add(LOCAL_PIPE_CONNECTION);
    localAliases.add(PENDING_LOCAL_MACHINE_NAME);
    if (isRealMachineName(localNode)) localAliases.add(localNode);
    localAliases.add(target);
  }
  return (candidate) => {
    const c = String(candidate || '').trim();
    if (!c) return false;
    if (c === target) return true;
    if (localAliases.size > 0) {
      if (localAliases.has(c)) return true;
      if (typeof isLocalMachine === 'function' && Boolean(isLocalMachine(c))) return true;
    }
    return false;
  };
}

/** The closest folder above `path` that is still there, or `~`. */
export async function findNearestExistingParent(link, machine, path) {
  let cur = parentFilePath(path);
  for (let step = 0; step < 6 && cur; step += 1) {
    try {
      await callWithTimeout(link, 'fs.stat', { path: cur }, { on: machine }, 5000);
      return cur;
    } catch (err) {
      // A missing or closed folder leads further up. A machine that does not answer leads nowhere.
      if (err?.code === 'unreachable' || err?.code === 'timeout') break;
    }
    const up = parentFilePath(cur);
    if (!up || up === cur) break;
    cur = up;
  }
  return '~';
}

/**
 * Builds the existing `#/files/@search` href to locate a moved or renamed file or folder.
 */
export function buildFindItHref(machine, missingPath, { searchRoot = null } = {}) {
  const name = baseFileName(missingPath) || '';
  const root = searchRoot || parentFilePath(missingPath) || '~';
  return routeHref({
    section: 'files',
    view: 'search',
    machine: machine || null,
    path: root,
    query: { q: name, kinds: [], size: '', changed: '' },
  });
}

/**
 * Computes an updated route object when `from` moved to `to` on `machine`, or `null` if the
 * current route is unaffected.
 */
export function rewriteRouteForPathChange(route, machine, from, to, kind, matchMachine) {
  if (!route || route.section !== 'files') return null;
  const isDir = kind === 'dir';
  let changed = false;
  let nextRoute = { ...route };

  if (route.view === 'folder' && route.machine && route.path && matchMachine(route.machine)) {
    const rewrittenFolder = rewriteMatchedPath(route.path, from, to, isDir);
    if (rewrittenFolder && rewrittenFolder !== route.path) {
      nextRoute.path = rewrittenFolder;
      changed = true;
    }
  }
  if (route.viewer && route.viewer.path && matchMachine(route.viewer.machine || route.machine)) {
    const rewrittenViewer = rewriteMatchedPath(route.viewer.path, from, to, isDir);
    if (rewrittenViewer && rewrittenViewer !== route.viewer.path) {
      nextRoute.viewer = {
        ...route.viewer,
        path: rewrittenViewer,
      };
      changed = true;
    }
  }
  return changed ? nextRoute : null;
}

/**
 * Applies a Legion-initiated rename or move across every device-local store and live UI state:
 * recent files, recent Send-to folders, per-folder view modes, media resume positions, live
 * music playback/queue, and the active viewer/folder route.
 */
export function applyPathChange(
  machine,
  from,
  to,
  kind,
  {
    storage = null,
    localNode = null,
    isLocalMachine = null,
    musicController = null,
    route = null,
    replaceHref = null,
  } = {},
) {
  const isDir = kind === 'dir';
  const matchMachine = createMachineMatcher(machine, { localNode, isLocalMachine });
  const matcherOpts = { matchMachine };

  const recentsChanged = storage
    ? renamePathInRecents(storage, machine, from, to, isDir, matcherOpts)
    : false;
  const recentDirsChanged = storage
    ? renamePathInRecentDestinations(storage, machine, from, to, isDir, matcherOpts)
    : false;
  const viewModesChanged = storage
    ? renamePathInViewModes(storage, machine, from, to, isDir, matcherOpts)
    : false;
  const resumeChanged = storage
    ? createResumeStore(storage).renamePath(machine, from, to, isDir, matcherOpts)
    : false;

  const musicChanged = Boolean(
    musicController?.applyPathChange?.(machine, from, to, isDir, matcherOpts),
  );

  let nextHref = null;
  const rewrittenRoute = rewriteRouteForPathChange(route, machine, from, to, kind, matchMachine);
  if (rewrittenRoute) {
    nextHref = routeHref(rewrittenRoute);
    if (typeof replaceHref === 'function') {
      replaceHref(nextHref);
    }
  }

  return {
    recentsChanged,
    recentDirsChanged,
    viewModesChanged,
    resumeChanged,
    musicChanged,
    nextHref,
  };
}

/**
 * Applies a Legion-initiated permanent delete across every device-local store and live UI state:
 * recent files, recent Send-to folders, per-folder view modes, media resume positions, live
 * music playback/queue, and an open viewer pointing at the removed entry.
 */
export function applyPathRemoved(
  machine,
  path,
  kind,
  {
    storage = null,
    localNode = null,
    isLocalMachine = null,
    musicController = null,
    route = null,
    closeViewer = null,
  } = {},
) {
  const isDir = kind === 'dir';
  const matchMachine = createMachineMatcher(machine, { localNode, isLocalMachine });
  const matcherOpts = { matchMachine };

  const recentsChanged = storage
    ? removePathFromRecents(storage, machine, path, isDir, matcherOpts)
    : false;
  const recentDirsChanged = storage
    ? removePathFromRecentDestinations(storage, machine, path, isDir, matcherOpts)
    : false;
  const viewModesChanged = storage
    ? removePathFromViewModes(storage, machine, path, isDir, matcherOpts)
    : false;
  const resumeChanged = storage
    ? createResumeStore(storage).removePath(machine, path, isDir, matcherOpts)
    : false;

  const musicChanged = Boolean(
    musicController?.applyPathRemoved?.(machine, path, isDir, matcherOpts),
  );

  let closedViewer = false;
  if (
    route?.viewer?.path &&
    matchMachine(route.viewer.machine || route.machine) &&
    pathMatchesTarget(route.viewer.path, path, isDir)
  ) {
    closedViewer = true;
    if (typeof closeViewer === 'function') {
      closeViewer();
    }
  }

  return {
    recentsChanged,
    recentDirsChanged,
    viewModesChanged,
    resumeChanged,
    musicChanged,
    closedViewer,
  };
}

/**
 * Returns true only when `err` reports a missing file or folder, not an unknown or
 * unpaired machine route (which also uses `code: "not_found"` in older protocol paths).
 */
export function isFileNotFoundError(err) {
  if (!err || err.code !== 'not_found') return false;
  if (err.details?.reason === 'unknown_machine') return false;
  const msg = typeof err.message === 'string' ? err.message : '';
  if (/^Machine .+ is not paired\b/i.test(msg) || /\bunknown machine\b/i.test(msg)) {
    return false;
  }
  return true;
}
