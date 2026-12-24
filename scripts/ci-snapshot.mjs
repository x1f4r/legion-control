// Lets a CI job build on what an earlier job on main compiled and tested.
//
// Cargo decides what to rebuild by file times, and a checkout stamps every file with the time it
// was cloned, so a restored target directory looks out of date throughout. `save` writes down the
// content of every tracked file beside the build outputs. `restore` gives each file whose content
// still matches a time in the past and every other one the present, so Cargo rebuilds what changed
// and nothing else.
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

/**
 * What a snapshot holds and which run made it, or null when there is none. One that another version
 * of this script wrote holds no file it can answer for, so all of them count as changed.
 */
export function readSnapshot(root = '.') {
  const file = path.join(root, MANIFEST);
  if (!fs.existsSync(file)) return null;
  const { from, files } = JSON.parse(fs.readFileSync(file, 'utf8'));
  return from && files ? { from, files } : { from: 'an older kind', files: {} };
}

/** What changed since a snapshot. */
export function changedSince(snapshot, root = '.') {
  const after = trackedFiles(root);
  // How git writes files out can make other bytes of the same content.
  const rules = Object.keys({ ...snapshot.files, ...after }).filter(file => path.posix.basename(file) === '.gitattributes');
  if (rules.some(file => snapshot.files[file] !== after[file])) return Object.keys({ ...snapshot.files, ...after }).sort();
  return changedFiles(snapshot.files, after);
}

export function save(root = '.', { GITHUB_REF: ref = 'here', GITHUB_SHA: commit = '' } = process.env) {
  const file = path.join(root, MANIFEST);
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, JSON.stringify({ from: `${ref.replace(/^refs\/(heads\/)?/, '')} ${commit.slice(0, 12)}`.trim(), files: trackedFiles(root) }));
}

/** Dates unchanged files, and the directories nothing changed in, back. Returns what changed. */
export function restore(root = '.') {
  const snapshot = readSnapshot(root);
  if (!snapshot) return null;
  const after = trackedFiles(root);
  const changed = changedSince(snapshot, root);
  const unchanged = new Set(Object.keys(after));
  // A build script that watches a directory sees the directory's own time too.
  const directories = new Set();
  const touched = new Set();
  const above = file => {
    const found = [];
    for (let dir = path.posix.dirname(file); dir !== '.'; dir = path.posix.dirname(dir)) found.push(dir);
    return found;
  };
  for (const file of unchanged) for (const dir of above(file)) directories.add(dir);
  for (const file of changed) {
    unchanged.delete(file);
    for (const each of [file, ...above(file)]) {
      directories.delete(each);
      touched.add(each);
    }
  }
  // The checkout can be older than what the snapshot was built with, when main was still at it.
  for (const [when, each] of [[PAST, unchanged], [PAST, directories], [new Date(), touched]]) {
    for (const name of each) {
      const at = path.join(root, name);
      const found = fs.lstatSync(at, { throwIfNoEntry: false });
      if (found?.isSymbolicLink()) fs.lutimesSync(at, when, when);
      else if (found) fs.utimesSync(at, when, when);
    }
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
    else console.log(`${changed.length} files changed since the snapshot of ${readSnapshot().from}:\n${changed.slice(0, 50).join('\n')}`);
  } else {
    console.error('Usage: node scripts/ci-snapshot.mjs save|restore');
    process.exitCode = 2;
  }
}
