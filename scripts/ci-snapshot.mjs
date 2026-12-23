// Lets a CI job build on what an earlier job on main compiled and tested.
//
// Cargo decides what to rebuild by file times, and a checkout stamps every file with the time it
// was cloned, so a restored target directory looks out of date throughout. `save` writes down the
// content of every tracked file beside the build outputs. `restore` gives each file whose content
// still matches a time in the past, so Cargo rebuilds what changed and nothing else.
//
//   node scripts/ci-snapshot.mjs save|restore
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

// Inside the cached directories, so that it is stored and dropped together with the outputs.
export const MANIFEST = 'target/debug/build/legion-snapshot/files.json';
const PAST = new Date('2001-01-01T00:00:00Z');

/** Every tracked file with its content, as git names both. Submodules and symlinks included. */
export function trackedFiles(root = '.') {
  const listed = execFileSync('git', ['ls-files', '-s', '-z'], { cwd: root, encoding: 'utf8', maxBuffer: 1 << 28 });
  return Object.fromEntries(listed.split('\0').filter(Boolean).map(line => {
    const [, mode, blob, file] = /^(\d+) ([0-9a-f]+) \d\t([^]*)$/.exec(line);
    return [file, `${mode} ${blob}`];
  }));
}

/** The files added, changed or removed between two listings. */
export function changedFiles(before, after) {
  return [...new Set([...Object.keys(before), ...Object.keys(after)])]
    .filter(file => before[file] !== after[file]).sort();
}

/** The snapshot's listing, or null when there is none. */
export function readSnapshot(root = '.') {
  const file = path.join(root, MANIFEST);
  return fs.existsSync(file) ? JSON.parse(fs.readFileSync(file, 'utf8')) : null;
}

export function save(root = '.') {
  const file = path.join(root, MANIFEST);
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, JSON.stringify(trackedFiles(root)));
}

/** Dates unchanged files, and the directories nothing changed in, back. Returns what changed. */
export function restore(root = '.') {
  const before = readSnapshot(root);
  if (!before) return null;
  const after = trackedFiles(root);
  const changed = changedFiles(before, after);
  const unchanged = new Set(Object.keys(after));
  // A build script that watches a directory sees the directory's own time too.
  const directories = new Set();
  const above = file => {
    const found = [];
    for (let dir = path.posix.dirname(file); dir !== '.'; dir = path.posix.dirname(dir)) found.push(dir);
    return found;
  };
  for (const file of unchanged) for (const dir of above(file)) directories.add(dir);
  for (const file of changed) {
    unchanged.delete(file);
    for (const dir of above(file)) directories.delete(dir);
  }
  for (const each of [...unchanged, ...directories]) {
    const at = path.join(root, each);
    if (fs.lstatSync(at).isSymbolicLink()) fs.lutimesSync(at, PAST, PAST);
    else fs.utimesSync(at, PAST, PAST);
  }
  return changed;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [action] = process.argv.slice(2);
  if (action === 'save') {
    save();
    console.log('Wrote down the content of every tracked file.');
  } else if (action === 'restore') {
    const changed = restore();
    if (!changed) console.log('No snapshot: everything is built and tested.');
    else console.log(`${changed.length} files changed since the snapshot:\n${changed.slice(0, 50).join('\n')}`);
  } else {
    console.error('Usage: node scripts/ci-snapshot.mjs save|restore');
    process.exitCode = 2;
  }
}
