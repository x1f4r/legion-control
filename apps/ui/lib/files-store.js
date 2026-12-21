// Device-local Files preferences: recent opened files, recent Send-to destinations, view mode, and sort.

import { baseFileName, categoryFromName } from './files.js';
import { pathMatchesTarget, rewriteMatchedPath } from './path-change.js';

const RECENT_FILES_KEY = 'legion.files.recent.v1';
const RECENT_DIRS_KEY = 'legion.files.recentDirs.v1';
const VIEW_MODE_KEY = 'legion.files.viewMode.v1';
const SORT_PREF_KEY = 'legion.files.sort.v1';
const PROSE_WRAP_KEY = 'legion.files.proseWrap.v1';
const TEXT_WRAP_KEY = 'legion.files.textWrap.v1';

const MAX_RECENT_FILES = 40;
const MAX_RECENT_DIRS_PER_MACHINE = 8;
const MAX_VIEW_MODES = 200;

function readJson(storage, key, fallback) {
  if (!storage || typeof storage.getItem !== 'function') return fallback;
  try {
    const raw = storage.getItem(key);
    if (!raw) return fallback;
    const parsed = JSON.parse(raw);
    return parsed ?? fallback;
  } catch {
    return fallback;
  }
}

function writeJson(storage, key, value) {
  if (!storage || typeof storage.setItem !== 'function') return;
  try {
    storage.setItem(key, JSON.stringify(value));
  } catch {
    // Ignore storage quota or private-mode errors.
  }
}

export function readRecentFiles(storage) {
  const list = readJson(storage, RECENT_FILES_KEY, []);
  return Array.isArray(list) ? list : [];
}

export function recordRecentFile(storage, item, nowMs = Date.now()) {
  if (!item || !item.machine || !item.path) return readRecentFiles(storage);
  const existing = readRecentFiles(storage).filter(
    (x) => !(x.machine === item.machine && x.path === item.path),
  );
  const next = [
    {
      machine: item.machine,
      path: item.path,
      name: item.name || '',
      kind: item.kind || 'file',
      category: item.category || null,
      size: Number.isFinite(item.size) ? item.size : null,
      mtime: item.mtime || null,
      openedAt: nowMs,
    },
    ...existing,
  ].slice(0, MAX_RECENT_FILES);
  writeJson(storage, RECENT_FILES_KEY, next);
  return next;
}

export function readRecentDestinations(storage, machine) {
  const map = readJson(storage, RECENT_DIRS_KEY, {});
  if (!map || typeof map !== 'object') return [];
  const list = map[machine];
  return Array.isArray(list) ? list : [];
}

export function recordRecentDestination(storage, machine, dirPath) {
  if (!machine || !dirPath) return [];
  const map = readJson(storage, RECENT_DIRS_KEY, {});
  const safe = map && typeof map === 'object' ? { ...map } : {};
  const existing = Array.isArray(safe[machine]) ? safe[machine] : [];
  const next = [dirPath, ...existing.filter((p) => p !== dirPath)].slice(
    0,
    MAX_RECENT_DIRS_PER_MACHINE,
  );
  safe[machine] = next;
  writeJson(storage, RECENT_DIRS_KEY, safe);
  return next;
}

export function readFolderViewMode(storage, machine, dirPath) {
  if (!machine || !dirPath) return null;
  const map = readJson(storage, VIEW_MODE_KEY, {});
  const val = map?.[`${machine}\0${dirPath}`];
  return val === 'grid' || val === 'list' ? val : null;
}

export function writeFolderViewMode(storage, machine, dirPath, mode) {
  if (!machine || !dirPath || (mode !== 'grid' && mode !== 'list')) return;
  const raw = readJson(storage, VIEW_MODE_KEY, {});
  const map = raw && typeof raw === 'object' ? { ...raw } : {};
  const key = `${machine}\0${dirPath}`;
  delete map[key];
  map[key] = mode;
  const keys = Object.keys(map);
  if (keys.length > MAX_VIEW_MODES) {
    for (const oldKey of keys.slice(0, keys.length - MAX_VIEW_MODES)) {
      delete map[oldKey];
    }
  }
  writeJson(storage, VIEW_MODE_KEY, map);
}

export function readSortPreference(storage) {
  const pref = readJson(storage, SORT_PREF_KEY, null);
  const validSorts = new Set(['name', 'modified', 'size']);
  const validOrders = new Set(['asc', 'desc']);
  if (pref && validSorts.has(pref.sort) && validOrders.has(pref.order)) {
    return { sort: pref.sort, order: pref.order };
  }
  return { sort: 'name', order: 'asc' };
}

export function writeSortPreference(storage, pref) {
  if (!pref) return;
  writeJson(storage, SORT_PREF_KEY, {
    sort: pref.sort || 'name',
    order: pref.order || 'asc',
  });
}

export function readTextWrapPreference(storage, prose = false) {
  const val = readJson(storage, prose ? PROSE_WRAP_KEY : TEXT_WRAP_KEY, true);
  return val !== false;
}

export function writeTextWrapPreference(storage, wrap, prose = false) {
  writeJson(storage, prose ? PROSE_WRAP_KEY : TEXT_WRAP_KEY, Boolean(wrap));
}

function defaultMachineMatcher(machine) {
  return (candidate) => candidate === machine;
}

export function renamePathInRecents(storage, machine, from, to, isDir = false, { matchMachine = null } = {}) {
  const matches = typeof matchMachine === 'function' ? matchMachine : defaultMachineMatcher(machine);
  const list = readRecentFiles(storage);
  if (list.length === 0) return false;
  let changed = false;
  const seen = new Set();
  const next = [];
  for (const item of list) {
    if (!item || typeof item !== 'object') continue;
    let updated = item;
    if (matches(item.machine)) {
      const nextPath = rewriteMatchedPath(item.path, from, to, isDir);
      if (nextPath && nextPath !== item.path) {
        changed = true;
        const isDirect = pathMatchesTarget(item.path, from, false);
        const nextName = isDirect ? baseFileName(nextPath) || item.name : item.name;
        const nextCategory = isDirect && item.kind !== 'dir' ? categoryFromName(nextPath) : item.category;
        updated = {
          ...item,
          path: nextPath,
          name: nextName,
          category: nextCategory,
        };
      }
    }
    const dedupKey = `${updated.machine}\0${updated.path}`;
    if (!seen.has(dedupKey)) {
      seen.add(dedupKey);
      next.push(updated);
    } else {
      changed = true;
    }
  }
  if (changed) {
    writeJson(storage, RECENT_FILES_KEY, next.slice(0, MAX_RECENT_FILES));
  }
  return changed;
}

export function removePathFromRecents(storage, machine, path, isDir = false, { matchMachine = null } = {}) {
  const matches = typeof matchMachine === 'function' ? matchMachine : defaultMachineMatcher(machine);
  const list = readRecentFiles(storage);
  if (list.length === 0) return false;
  const next = list.filter((item) => !(item && matches(item.machine) && pathMatchesTarget(item.path, path, isDir)));
  if (next.length === list.length) return false;
  writeJson(storage, RECENT_FILES_KEY, next);
  return true;
}

export function renamePathInRecentDestinations(storage, machine, from, to, isDir = false, { matchMachine = null } = {}) {
  const matches = typeof matchMachine === 'function' ? matchMachine : defaultMachineMatcher(machine);
  const raw = readJson(storage, RECENT_DIRS_KEY, {});
  if (!raw || typeof raw !== 'object') return false;
  let changed = false;
  const nextMap = { ...raw };
  for (const key of Object.keys(raw)) {
    if (!matches(key) || !Array.isArray(raw[key])) continue;
    const seen = new Set();
    const updatedList = [];
    for (const dirPath of raw[key]) {
      const rewritten = rewriteMatchedPath(dirPath, from, to, isDir);
      const val = rewritten || dirPath;
      if (rewritten && rewritten !== dirPath) changed = true;
      if (!seen.has(val)) {
        seen.add(val);
        updatedList.push(val);
      } else {
        changed = true;
      }
    }
    nextMap[key] = updatedList.slice(0, MAX_RECENT_DIRS_PER_MACHINE);
  }
  if (changed) {
    writeJson(storage, RECENT_DIRS_KEY, nextMap);
  }
  return changed;
}

export function removePathFromRecentDestinations(storage, machine, path, isDir = false, { matchMachine = null } = {}) {
  const matches = typeof matchMachine === 'function' ? matchMachine : defaultMachineMatcher(machine);
  const raw = readJson(storage, RECENT_DIRS_KEY, {});
  if (!raw || typeof raw !== 'object') return false;
  let changed = false;
  const nextMap = { ...raw };
  for (const key of Object.keys(raw)) {
    if (!matches(key) || !Array.isArray(raw[key])) continue;
    const filtered = raw[key].filter((dirPath) => !pathMatchesTarget(dirPath, path, isDir));
    if (filtered.length !== raw[key].length) {
      changed = true;
      nextMap[key] = filtered;
    }
  }
  if (changed) {
    writeJson(storage, RECENT_DIRS_KEY, nextMap);
  }
  return changed;
}

export function renamePathInViewModes(storage, machine, from, to, isDir = false, { matchMachine = null } = {}) {
  const matches = typeof matchMachine === 'function' ? matchMachine : defaultMachineMatcher(machine);
  const raw = readJson(storage, VIEW_MODE_KEY, {});
  if (!raw || typeof raw !== 'object') return false;
  let changed = false;
  const next = {};
  for (const key of Object.keys(raw)) {
    const sep = key.indexOf('\0');
    if (sep === -1) {
      next[key] = raw[key];
      continue;
    }
    const keyMachine = key.slice(0, sep);
    const keyPath = key.slice(sep + 1);
    if (matches(keyMachine)) {
      const rewritten = rewriteMatchedPath(keyPath, from, to, isDir);
      if (rewritten && rewritten !== keyPath) {
        changed = true;
        const destKey = `${keyMachine}\0${rewritten}`;
        if (!Object.prototype.hasOwnProperty.call(next, destKey)) {
          next[destKey] = raw[key];
        }
        continue;
      }
    }
    next[key] = raw[key];
  }
  if (changed) {
    writeJson(storage, VIEW_MODE_KEY, next);
  }
  return changed;
}

export function removePathFromViewModes(storage, machine, path, isDir = false, { matchMachine = null } = {}) {
  const matches = typeof matchMachine === 'function' ? matchMachine : defaultMachineMatcher(machine);
  const raw = readJson(storage, VIEW_MODE_KEY, {});
  if (!raw || typeof raw !== 'object') return false;
  let changed = false;
  const next = {};
  for (const key of Object.keys(raw)) {
    const sep = key.indexOf('\0');
    if (sep !== -1) {
      const keyMachine = key.slice(0, sep);
      const keyPath = key.slice(sep + 1);
      if (matches(keyMachine) && pathMatchesTarget(keyPath, path, isDir)) {
        changed = true;
        continue;
      }
    }
    next[key] = raw[key];
  }
  if (changed) {
    writeJson(storage, VIEW_MODE_KEY, next);
  }
  return changed;
}
