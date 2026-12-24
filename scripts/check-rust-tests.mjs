// Builds the Rust tests once and runs the test programs side by side, each as Cargo would: in its
// package's directory, with its own harness. Cargo itself runs them one after another, although
// most of them spend their time waiting for the programs they start.
//
//   node scripts/check-rust-tests.mjs [--clippy] [cargo test arguments, --workspace unless given]
//
// With --clippy, Clippy goes over the same selection meanwhile. It runs at the lowest priority, so
// it gets the processor time the waiting tests leave and takes none from them.
//
// With LEGION_TEST_SINCE_SNAPSHOT=1 and a snapshot from main (scripts/ci-snapshot.mjs), a program
// is left out when it is the very one that already passed there: Cargo did not have to rebuild it,
// and neither what it reads while it runs nor how it is run has changed. Main itself always runs
// every one.
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { createInterface } from 'node:readline';
import { pathToFileURL } from 'node:url';
import { changedSince, readSnapshot } from './ci-snapshot.mjs';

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
};

// How the tests are run and with which settings. Everything passed under the old one only.
const HARNESS = [
  '.cargo/config', '.github/actions/rust/', '.github/workflows/checks.yml', 'rust-toolchain.toml',
  'scripts/check-rust-tests.mjs', 'scripts/check.sh', 'scripts/ci-snapshot.mjs',
];

// The slowest programs, first in the queue so that none of them is left running alone at the end.
const FIRST = ['thumb_worker', 'thumb_mem', 'sync', 'transfer', 'pairing', 'legion_tools', 'exec', 'power', 'stream_relay'];

const REPORT_AFTER_MS = 60_000;

/** The test programs and changed binaries named by Cargo's build messages, one JSON per line. */
export async function builtTests(lines, root) {
  const tests = [];
  const rebuilt = new Set();
  let success = false;
  for await (const line of lines) {
    if (!line.startsWith('{')) continue;
    const { reason, profile, target, executable, manifest_path, fresh, success: ok } = JSON.parse(line);
    if (reason === 'build-finished') success = ok;
    if (reason !== 'compiler-artifact' || !executable) continue;
    const directory = path.dirname(manifest_path);
    const pkg = path.basename(directory);
    if (profile.test) {
      tests.push({ pkg, name: target.name, kind: target.kind[0], executable, directory, fresh });
    } else if (!fresh) rebuilt.add(pkg);
  }
  if (!success) throw new Error('The test build did not finish');
  if (!tests.length) throw new Error('No tests found');
  for (const test of tests) test.inside = `${path.relative(root, test.directory).split(path.sep).join('/')}/`;
  return { tests, rebuilt };
}

/** The tests something changed for since the snapshot the build started from. */
export function affected({ tests, rebuilt }, changed) {
  if (changed.some(file => HARNESS.some(each => file.startsWith(each)))) return tests;
  return tests.filter(test => {
    if (!test.fresh || rebuilt.has(test.pkg)) return true;
    const reads = [test.inside, ...(READS[test.pkg] ?? [])];
    return changed.some(file => reads.some(each => file.startsWith(each)));
  });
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
  let selection = args.filter(arg => arg !== '--clippy');
  if (!selection.some(arg => arg === '--workspace' || arg === '-p')) selection = ['--workspace', ...selection];
  const jobs = Number(process.env.LEGION_TEST_JOBS || os.availableParallelism() + 1);
  if (!Number.isSafeInteger(jobs) || jobs < 1) throw new Error('LEGION_TEST_JOBS must be a positive number');

  const began = Date.now();
  const { child, done } = start('cargo',
    ['test', ...selection, '--locked', '--no-run', '--message-format=json-render-diagnostics'],
    { stdio: ['ignore', 'pipe', 'inherit'] });
  const built = await builtTests(createInterface({ input: child.stdout }), root);
  const problem = await done;
  if (problem) throw new Error(`The test build failed: ${problem}`);
  console.log(`Built ${built.tests.length} test programs in ${((Date.now() - began) / 1000).toFixed(1)} s`);
  // CI keeps the third-party crates once they are all compiled, whatever the tests say then.
  if (process.env.GITHUB_OUTPUT) fs.appendFileSync(process.env.GITHUB_OUTPUT, 'built=true\n');

  let chosen = built.tests;
  const snapshot = process.env.LEGION_TEST_SINCE_SNAPSHOT === '1' ? readSnapshot(root) : null;
  if (snapshot) {
    chosen = affected(built, changedSince(snapshot, root));
    const left = built.tests.filter(test => !chosen.includes(test)).map(({ pkg, name }) => `${pkg}/${name}`);
    if (left.length) console.log(`Unchanged since they passed in the run of ${snapshot.from}, not run again (${left.length}): ${left.join(', ')}`);
  }

  const queue = longestFirst(chosen).map(({ pkg, name, executable, directory }) => ({
    label: `${pkg}/${name}`, command: executable, cwd: directory, env: { CARGO_MANIFEST_DIR: directory },
  }));
  queue.push({ label: 'doc tests', command: 'cargo', args: ['test', ...selection, '--locked', '--doc'], cwd: root });
  const results = [];
  const testing = Date.now();
  const lint = clippy && run({
    label: 'clippy', command: 'cargo', cwd: root, idle: true,
    args: ['clippy', ...selection, '--all-targets', '--locked', '--', '-D', 'warnings'],
  });
  await Promise.all(Array.from({ length: Math.min(jobs, queue.length) }, async () => {
    while (queue.length) results.push(await run(queue.shift()));
  }));
  if (lint) results.push(await lint);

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
