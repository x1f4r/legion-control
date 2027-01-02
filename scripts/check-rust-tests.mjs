// Builds the Rust tests once and runs the test programs side by side, each as Cargo would: in its
// package's directory, with its own harness. Cargo itself runs them one after another, although
// most of them spend their time waiting for the programs they start.
//
//   node scripts/check-rust-tests.mjs [--scripts] [--clippy] [cargo test arguments, --workspace unless given]
//
// With --scripts, scripts/check.sh checks the scripts and the UI meanwhile, from the start: a build
// leaves processors idle whenever everything waits for one crate.
//
// With --clippy, Clippy goes over the same selection meanwhile. It runs at the lowest priority, so
// it gets the processor time the waiting tests leave and takes none from them.
//
// With LEGION_TEST_RECORD=<name> the programs that pass are written down in target/passed/, whatever
// becomes of the others, by the content of everything that could change the outcome. As `pull`, a
// program with an entry there, from main or from an earlier push, is left out. Main runs every one.
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { createInterface } from 'node:readline';
import { pathToFileURL } from 'node:url';
import { trackedFiles } from './ci-snapshot.mjs';

// What a package's tests read outside its own directory while they run. What they compile in needs
// no entry: Cargo tracks that. tests/check-rust-tests.test.mjs holds this list to the sources.
export const READS = {
  'legion-core': [
    'crates/legion-content/src/media.rs',
    'apps/',
  ],
  'legion-cli': ['examples/legion/'],
  // Its interop tests start the legion program, and any crate can be part of that.
  'legion-link': ['crates/', 'Cargo.toml', 'Cargo.lock'],
  // One of its tests looks through the sources of all crates.
  'legion-os': ['crates/'],
};

// How the tests are run and with which settings. Everything passed under the old one only.
const HARNESS = [
  '.cargo/config', '.github/actions/', '.github/workflows/checks.yml', 'rust-toolchain.toml',
  'scripts/check-rust-tests.mjs', 'scripts/check.sh', 'scripts/ci-apt.sh', 'scripts/ci-sshd.sh', 'scripts/ci-snapshot.mjs',
];
// The system they run on, by the names GitHub has for the image and its version.
const SYSTEM = ['ImageOS', 'ImageVersion'];

// The slowest programs, first in the queue so that none of them is left running alone at the end.
const FIRST = ['thumb_worker', 'thumb_mem', 'sync', 'transfer', 'pairing', 'legion_tools', 'exec', 'power', 'stream_relay'];

// What CI measures after all other tests, as an ignored test of a program, and the least it accepts.
// Even unoptimised the sync engine waits for the disk: GitHub's Linux manages about 2300 files/s,
// Windows 570 to 1100 and macOS 520. A slow disk must not fail this, a much slower engine has to.
export const MEASURED = [
  {
    pkg: 'legion-sync', name: 'sync', test: 'perf_scale::apply_throughput_1k_small_files_real_disk',
    env: { LEGION_SYNC_BENCH_FLOOR: process.platform === 'linux' ? '200' : '100' },
  },
];

const REPORT_AFTER_MS = 60_000;

/** Where the records are, and how many entries one keeps. */
const RECORDS = 'target/passed';
const ENTRIES = 3000;

/** The test programs named by Cargo's build messages, one JSON per line, each with the programs its tests start. */
export async function builtTests(lines, root) {
  const tests = [];
  const programs = {};
  let success = false;
  for await (const line of lines) {
    if (!line.startsWith('{')) continue;
    const { reason, profile, target, executable, manifest_path, success: ok } = JSON.parse(line);
    if (reason === 'build-finished') success = ok;
    if (reason !== 'compiler-artifact' || !executable) continue;
    const directory = path.dirname(manifest_path);
    const pkg = path.basename(directory);
    if (profile.test) {
      tests.push({ pkg, name: target.name, kind: target.kind[0], executable, directory });
    } else (programs[pkg] ??= []).push(executable);
  }
  if (!success) throw new Error('The test build did not finish');
  if (!tests.length) throw new Error('No tests found');
  for (const test of tests) {
    test.inside = `${path.relative(root, test.directory).split(path.sep).join('/')}/`;
    test.starts = (programs[test.pkg] ?? []).sort();
  }
  return tests;
}

/**
 * One value for everything that decides how a test program ends: its own bytes and those of the
 * programs it starts, the files it can read, how it is run and on what. `files` is what git tracks.
 */
export function fingerprints(tests, files, contentOf = contentHash, env = process.env) {
  const known = new Map();
  const content = file => known.get(file) ?? known.set(file, contentOf(file)).get(file);
  const tracked = Object.entries(files);
  const how = ([file]) => HARNESS.some(each => file.startsWith(each))
    // How git writes files out can make other bytes of the same content.
    || path.posix.basename(file) === '.gitattributes';
  return new Map(tests.map(test => {
    const reads = [test.inside, ...(READS[test.pkg] ?? [])];
    const read = tracked.filter(each => how(each) || reads.some(place => each[0].startsWith(place)));
    const all = [[test.executable, ...test.starts].map(content), read, `${test.pkg}/${test.name}`, SYSTEM.map(name => env[name])];
    return [test, createHash('sha256').update(JSON.stringify(all)).digest('hex')];
  }));
}

function contentHash(file) {
  const hash = createHash('sha256');
  const from = fs.openSync(file);
  const part = Buffer.allocUnsafe(1 << 22);
  try {
    for (let n; (n = fs.readSync(from, part)) > 0;) hash.update(part.subarray(0, n));
  } finally {
    fs.closeSync(from);
  }
  return hash.digest('hex');
}

/** What passed, as `{ fingerprint: run }`, the latest last. */
function readRecord(root, name) {
  const file = path.join(root, RECORDS, `${name}.json`);
  return fs.existsSync(file) ? JSON.parse(fs.readFileSync(file, 'utf8')) : {};
}

function writeRecord(root, name, record) {
  const file = path.join(root, RECORDS, `${name}.json`);
  fs.mkdirSync(path.dirname(file), { recursive: true });
  // In one step, since a newer push can end this one at any time.
  fs.writeFileSync(`${file}.new`, JSON.stringify(Object.fromEntries(Object.entries(record).slice(-ENTRIES))));
  fs.renameSync(`${file}.new`, file);
}

export function longestFirst(tests) {
  const rank = ({ name }) => (FIRST.includes(name) ? FIRST.indexOf(name) : FIRST.length);
  return [...tests].sort((a, b) => rank(a) - rank(b));
}

function start(command, args, options) {
  const child = spawn(command, args, options);
  return { child, done: new Promise(resolve => {
    child.once('error', error => resolve(`could not start: ${error.message}`));
    child.once('close', (code, signal) => resolve(code === 0 ? null : signal ? `ended by ${signal}` : `exit code ${code}`));
  }) };
}

const grouped = process.env.GITHUB_ACTIONS === 'true';
// How CI has Cargo build, see .github/actions/rust.
const HOW = process.env.LEGION_CARGO_CONFIG ? ['--config', process.env.LEGION_CARGO_CONFIG] : [];

/** Runs one program and prints its output in one piece when it is over. */
async function run({ label, command, args = [], cwd, env, idle = false }) {
  const began = Date.now();
  const output = [];
  const { child, done } = start(command, args, { cwd, env: { ...process.env, ...env }, stdio: ['ignore', 'pipe', 'pipe'] });
  // The programs it starts inherit this on every system.
  if (idle && child.pid) try { os.setPriority(child.pid, os.constants.priority.PRIORITY_LOW); } catch { /* it already ended */ }
  child.stdout.on('data', data => output.push(data));
  child.stderr.on('data', data => output.push(data));
  const report = setInterval(() => {
    console.log(`${label} is still running after ${Math.round((Date.now() - began) / 1000)} s`);
  }, REPORT_AFTER_MS);
  const problem = await done;
  clearInterval(report);
  const seconds = (Date.now() - began) / 1000;
  const text = Buffer.concat(output).toString('utf8').trimEnd();
  const title = `${problem ? 'FAILED' : 'ok'} ${label} (${seconds.toFixed(1)} s)`;
  if (problem) console.log(`${title}: ${problem}\n${text}\n`);
  else console.log(grouped ? `::group::${title}\n${text}\n::endgroup::` : title);
  return { label, seconds, problem };
}

async function main(args) {
  const root = process.cwd();
  const clippy = args.includes('--clippy');
  let selection = args.filter(arg => arg !== '--clippy' && arg !== '--scripts');
  if (!selection.some(arg => arg === '--workspace' || arg === '-p')) selection = ['--workspace', ...selection];
  const jobs = Number(process.env.LEGION_TEST_JOBS || os.availableParallelism() + 1);
  if (!Number.isSafeInteger(jobs) || jobs < 1) throw new Error('LEGION_TEST_JOBS must be a positive number');

  const scripts = args.includes('--scripts')
    && run({ label: 'scripts', command: 'bash', args: ['scripts/check.sh', 'scripts'], cwd: root });
  const began = Date.now();
  const { child, done } = start('cargo',
    [...HOW, 'test', ...selection, '--locked', '--no-run', '--message-format=json-render-diagnostics'],
    { stdio: ['ignore', 'pipe', 'inherit'] });
  let tests;
  try {
    tests = await builtTests(createInterface({ input: child.stdout }), root);
    const problem = await done;
    if (problem) throw new Error(`The test build failed: ${problem}`);
  } catch (error) {
    await scripts;
    throw error;
  }
  if (grouped) {
    const measured = MEASURED.flatMap(({ pkg, name, test, env }) => tests.filter(each => each.pkg === pkg && each.name === name)
      .map(each => ({ ...each, name: `${name} ${test}`, measures: { args: ['--ignored', '--exact', '--nocapture', test], env } })));
    if (selection.includes('--workspace') && measured.length !== MEASURED.length) throw new Error('A program named in MEASURED is no longer built');
    tests.push(...measured);
  }
  console.log(`Built ${tests.length} test programs in ${((Date.now() - began) / 1000).toFixed(1)} s`);
  // CI keeps the third-party crates once they are all compiled, whatever the tests say then.
  if (process.env.GITHUB_OUTPUT) fs.appendFileSync(process.env.GITHUB_OUTPUT, 'built=true\n');

  const recording = process.env.LEGION_TEST_RECORD;
  const marks = recording ? fingerprints(tests, trackedFiles(root)) : new Map();
  // On main it holds at most what an earlier step of the same job wrote.
  const passed = recording ? readRecord(root, recording) : {};
  const before = recording === 'pull' ? { ...readRecord(root, 'main'), ...passed } : {};
  const chosen = tests.filter(test => !Object.hasOwn(before, marks.get(test) ?? ''));
  const left = tests.filter(test => !chosen.includes(test));
  if (left.length) {
    console.log(`Passed before, the same program with the same files, and not run again (${left.length}):`);
    for (const [run, those] of Map.groupBy(left, test => before[marks.get(test)])) {
      console.log(`  in ${run}: ${those.map(({ pkg, name }) => `${pkg}/${name}`).join(', ')}`);
    }
  }
  const { GITHUB_REF: ref = 'here', GITHUB_RUN_NUMBER: number = '' } = process.env;
  const here = `${ref.replace(/^refs\/(heads\/)?/, '')}${number && ` run ${number}`}`;

  let queue = longestFirst(chosen).map(test => ({
    label: `${test.pkg}/${test.name}`, command: test.executable, cwd: test.directory,
    ...test.measures, env: { CARGO_MANIFEST_DIR: test.directory, ...test.measures?.env }, mark: marks.get(test), alone: Boolean(test.measures),
  }));
  const measurements = queue.filter(({ alone }) => alone);
  queue = queue.filter(({ alone }) => !alone);
  queue.push({ label: 'doc tests', command: 'cargo', args: [...HOW, 'test', ...selection, '--locked', '--doc'], cwd: root });
  const results = [];
  const testing = Date.now();
  const lint = clippy && run({
    label: 'clippy', command: 'cargo', cwd: root, idle: true,
    args: [...HOW, 'clippy', ...selection, '--all-targets', '--locked', '--', '-D', 'warnings'],
  });
  const work = async (programs) => {
    while (programs.length) {
      const { mark, ...program } = programs.shift();
      const result = await run(program);
      results.push(result);
      if (!mark || result.problem) continue;
      passed[mark] = here;
      writeRecord(root, recording, passed);
    }
  };
  await Promise.all(Array.from({ length: Math.min(jobs, queue.length) }, () => work(queue)));
  if (lint) results.push(await lint);
  if (scripts) results.push(await scripts);
  await work(measurements);

  const slowest = [...results].sort((a, b) => b.seconds - a.seconds).slice(0, 8);
  console.log(`\nRan ${results.length} programs in ${((Date.now() - testing) / 1000).toFixed(1)} s. Slowest:`);
  for (const { label, seconds } of slowest) console.log(`  ${seconds.toFixed(1).padStart(6)} s  ${label}`);
  const failed = results.filter(result => result.problem);
  if (failed.length) {
    console.error(`\nFailed: ${failed.map(result => result.label).join(', ')}`);
    process.exitCode = 1;
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) await main(process.argv.slice(2));
