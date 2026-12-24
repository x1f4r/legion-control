// Lets a CI job build on what an earlier job compiled, on main or on the same pull request.
//
// Cargo decides what to rebuild by file times, and a checkout stamps every file with the time it
// was cloned, so a restored target directory looks out of date throughout. `save` writes down the
// content of every tracked file beside the build outputs. `restore` gives each file whose content
// still matches a time in the past and every other one the present, so Cargo rebuilds what changed
// and nothing else.
//
// A snapshot made from another one can hold outputs that its own run had no use for, and which are
// older than a change since. So a file keeps the time it was given from one snapshot to the next.
//
// `restore` tells the workflow whether the snapshot still holds the crates as they are (`stale`),
// and `save` whether third-party ones were compiled as well (`crates`).
//
//   node scripts/ci-snapshot.mjs save|restore
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

// Inside the cached directories, so that it is stored and dropped together with the outputs.
export const MANIFEST = 'target/debug/build/legion-snapshot/files.json';
const OUTPUTS = 'target/debug/build';
// How many third-party crates came with the restored caches. Not kept with them.
const BEFORE = 'target/crates-restored';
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
 * What a snapshot holds, which run made it and when a file or directory changed since the first one
 * it goes back to, or null when there is none. One that another version of this script wrote holds
 * no file it can answer for, so all of them count as changed.
 */
export function readSnapshot(root = '.') {
  const file = path.join(root, MANIFEST);
  if (!fs.existsSync(file)) return null;
  const { from, files, dates = {} } = JSON.parse(fs.readFileSync(file, 'utf8'));
  return from && files ? { from, files, dates } : { from: 'an older kind', files: {}, dates: {} };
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
  const from = `${ref.replace(/^refs\/(heads\/)?/, '')} ${commit.slice(0, 12)}`.trim();
  write(root, { from, files: trackedFiles(root), dates: readSnapshot(root)?.dates ?? {} });
}

function write(root, snapshot) {
  const file = path.join(root, MANIFEST);
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, JSON.stringify(snapshot));
}

/** Whether what is built from the crates can differ after these changes. */
export const touchesCrates = files => files.some(file => /^(?:crates\/|\.cargo\/|Cargo\.(?:toml|lock)$|rust-toolchain\.toml$)/.test(file));

/** How many builds of third-party crates there are. Cargo adds one for each version and set of features. */
export function thirdPartyBuilds(root = '.') {
  const at = path.join(root, OUTPUTS);
  if (!fs.existsSync(at)) return 0;
  return fs.readdirSync(at).filter(name => !name.startsWith('legion-'))
    .reduce((sum, name) => sum + fs.readdirSync(path.join(at, name)).length, 0);
}

/** Dates files, and directories by what is in them, by their last change. Returns what changed. */
export function restore(root = '.', now = Date.now()) {
  const snapshot = readSnapshot(root);
  if (!snapshot) return null;
  const changed = changedSince(snapshot, root);
  // A build script that watches a directory sees the directory's own time too.
  const above = file => {
    const found = [];
    for (let dir = path.posix.dirname(file); dir !== '.'; dir = path.posix.dirname(dir)) found.push(dir);
    return found;
  };
  const { dates } = snapshot;
  // In whole seconds, since an archive may drop the rest from the time of what is built right after.
  const second = Math.floor(now / 1000) * 1000;
  for (const file of changed) for (const each of [file, ...above(file)]) dates[each] = second;
  // For `save`, which may follow in this job. The rest still says what the outputs were built from.
  write(root, snapshot);
  const files = Object.keys(trackedFiles(root));
  for (const each of new Set([...files, ...files.flatMap(above), ...changed.flatMap(above)])) {
    const at = path.join(root, each);
    const when = dates[each] ? new Date(dates[each]) : PAST;
    const found = fs.lstatSync(at, { throwIfNoEntry: false });
    if (found?.isSymbolicLink()) fs.lutimesSync(at, when, when);
    else if (found) fs.utimesSync(at, when, when);
  }
  return changed;
}

const tell = (name, value) => {
  if (process.env.GITHUB_OUTPUT) fs.appendFileSync(process.env.GITHUB_OUTPUT, `${name}=${value}\n`);
};

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [action] = process.argv.slice(2);
  if (action === 'save') {
    save();
    const before = fs.existsSync(BEFORE) ? Number(fs.readFileSync(BEFORE, 'utf8')) : 0;
    const compiled = thirdPartyBuilds() - before;
    tell('crates', compiled > 0);
    console.log(`Wrote down the content of every tracked file. Third-party crates compiled: ${compiled}.`);
  } else if (action === 'restore') {
    const changed = restore();
    fs.mkdirSync(path.dirname(BEFORE), { recursive: true });
    fs.writeFileSync(BEFORE, String(thirdPartyBuilds()));
    tell('stale', !changed || touchesCrates(changed));
    if (!changed) console.log('No snapshot: everything is built.');
    else console.log(`${changed.length} files changed since the snapshot of ${readSnapshot().from}:\n${changed.slice(0, 50).join('\n')}`);
  } else {
    console.error('Usage: node scripts/ci-snapshot.mjs save|restore');
    process.exitCode = 2;
  }
}
