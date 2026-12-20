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
const queue = [['--lib', '--bins'], ['--doc']];
for (const [name, active] of targets) {
  const args = ['--test', name];
  for (const pkg of packages) {
    if (!active.has(pkg.id) && pkg.targets.some(t => t.kind.includes('test') && t.name === name)) {
      args.push('--exclude', pkg.name);
    }
  }
  if (longTests.has(name)) queue.unshift(args);
  else queue.push(args);
}

async function worker() {
  while (queue.length) {
    const selection = queue.shift();
    const child = spawn('cargo', ['test', '--workspace', '--locked', '--no-fail-fast', ...selection], { stdio: 'inherit' });
    const status = await new Promise((resolve, reject) => {
      child.once('error', reject);
      child.once('exit', resolve);
    });
    if (status !== 0) {
      console.error(`Failed: cargo test --workspace ${selection.join(' ')}`);
      process.exitCode = 1;
    }
  }
}

await Promise.all(Array.from({ length: Math.min(jobs, queue.length) }, worker));
