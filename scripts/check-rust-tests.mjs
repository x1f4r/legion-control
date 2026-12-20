// Cargo runs whole test binaries serially, even when they spend most of their time
// waiting on subprocesses. Let Cargo build the workspace once, then have Cargo run
// independent targets concurrently, preserving crate cwd, environment and custom harnesses.
import { execFileSync, spawn } from 'node:child_process';
import { createInterface } from 'node:readline';

const jobs = Number(process.env.LEGION_TEST_JOBS);
if (!Number.isSafeInteger(jobs) || jobs < 1) throw new Error('Expected a positive LEGION_TEST_JOBS');

const targets = new Map();
let complete = false;
for await (const line of createInterface({ input: process.stdin })) {
  const { reason, profile, target, executable, package_id, success } = JSON.parse(line);
  complete = reason === 'build-finished' && success;
  if (reason !== 'compiler-artifact' || !profile.test || !executable) continue;
  const [kind] = target.kind;
  if (kind === 'lib' || kind === 'bin') continue;
  if (kind !== 'test') throw new Error(`Unhandled test target: ${kind} ${target.name}`);
  // --workspace --test NAME selects *all* crates with this test name.
  if (!targets.has(target.name)) targets.set(target.name, new Set());
  targets.get(target.name).add(package_id);
}
if (!complete) throw new Error('Incomplete Cargo test build');
if (!targets.size) throw new Error('No integration tests found');

// Explicit --test also matches disabled targets (e.g. legion-link's ssh-only
// pairing test). Only omit a package if Cargo didn't build that named test.
const { packages } = JSON.parse(execFileSync('cargo', ['metadata', '--no-deps', '--locked', '--format-version=1']));
// These binaries each take roughly a minute or more on hosted Windows runners.
// Start them early instead of letting one run alone after the queue drains.
const longTests = new Set(['thumb_worker', 'review3_resilience', 'review4_resilience']);
// Each job must see its full selection. Native excludes both disk groups.
const group = process.env.LEGION_TEST_GROUP || 'all';
const diskOnly = group === 'disk' || group === 'resilience';
const disk = new Set(process.argv.slice(2));
if ((group === 'all') !== (disk.size === 0)) throw new Error('Invalid disk selection');
for (const name of disk) {
  if (!targets.has(name)) throw new Error(`Missing disk test: ${name}`);
}
const queue = diskOnly ? [] : [['--lib', '--bins'], ['--doc']];
for (const [name, active] of targets) {
  if (group === 'native' && disk.has(name)) continue;
  if (diskOnly && !disk.has(name)) throw new Error(`Unexpected disk test: ${name}`);
  const args = ['--test', name];
  for (const pkg of packages) {
    if (!active.has(pkg.id) && pkg.targets.some(t => t.kind.includes('test') && t.name === name)) {
      args.push('--exclude', pkg.name);
    }
  }
  if (longTests.has(name)) queue.unshift(args);
  else queue.push(args);
}

async function run(selection) {
  const child = spawn('cargo', ['test', '--workspace', '--locked', '--no-fail-fast', ...selection], {
    stdio: ['inherit', 'pipe', 'pipe'],
  });
  // Concurrent harnesses can otherwise splice partial test results into one line.
  createInterface({ input: child.stdout }).on('line', line => console.log(line));
  createInterface({ input: child.stderr }).on('line', line => console.error(line));
  const status = await new Promise((resolve, reject) => {
    child.once('error', reject);
    child.once('close', resolve);
  });
  if (status !== 0) {
    console.error(`Failed: cargo test --workspace ${selection.join(' ')}`);
    process.exitCode = 1;
  }
}

// Sync deadlines and the one-second watchdog check are sensitive to disk load.
// Run each alone before starting the parallel workers, including when a previous suite failed.
if (!diskOnly) {
  for (const name of ['transfer', 'pairing', 'keep_open']) {
    const index = queue.findIndex(args => args[1] === name);
    if (index < 0) throw new Error(`Missing ${name} suite`);
    await run(queue.splice(index, 1)[0]);
  }
}
// These Windows cases check RPC ordering against a 400 ms sleep and relay startup within 250 ms.
// Isolate only those cases, keeping the rest of both binaries in the parallel queue.
if (group === 'native') {
  for (const [suite, name] of [
    ['fleet', 'multiplexes_concurrent_calls_and_reuses_one_session'],
    ['stream_relay', 'relayed_tunnel_idle_survives_short_timeout_revocation_and_teardown'],
  ]) {
    const selection = queue.find(args => args[0] === '--test' && args[1] === suite);
    if (!selection) throw new Error(`Missing ${suite} suite`);
    await run([...selection, '--', '--exact', name]);
    selection.push('--', '--skip', name);
  }
}

async function worker() {
  while (queue.length) await run(queue.shift());
}

await Promise.all(Array.from({ length: Math.min(jobs, queue.length) }, worker));
