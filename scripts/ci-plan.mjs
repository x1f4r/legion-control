// Works out which of the costly CI jobs a pull request can affect, so that the others need not run.
// Main runs every job of checks.yml, and those of legion-app.yml whose app or node changed at all.
// A run started by hand runs everything.
//
//   node scripts/ci-plan.mjs >> "$GITHUB_OUTPUT"      the jobs of checks.yml
//   node scripts/ci-plan.mjs app >> "$GITHUB_OUTPUT"  the jobs of legion-app.yml
//   node scripts/ci-plan.mjs legion-e2e cmd powershell >> "$GITHUB_OUTPUT"
//                                                     these jobs of a workflow with a list of paths
//
// It reads the merge commit GitHub makes for a pull request, so the checkout has to be two commits
// deep. Each line it prints is a job's name with true or false, or with what it concerns.
//
// A job that passed on an earlier push of the pull request is left out too, as long as every file
// that concerns it still has the contents it passed with. Such a job leaves a cache behind that is
// named after them (.github/actions/passed), and `keys` has the name each job is to use.
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

// A change to one of these can affect any job that builds something.
const EVERYTHING = /^(Cargo\.(toml|lock)|rust-toolchain\.toml|\.cargo\/config.*|\.github\/actions\/.*|crates\/[^/]+|scripts\/(ci-|retry-|check-rust-tests).*)$/;
// Nothing here is part of a crate that depends on the one it lies in.
const OWN = /^crates\/[^/]+\/(tests|benches|examples)\/|\.md$/;

/** Each crate with the workspace crates its manifest names, in any section. */
export function crateGraph(root = '.') {
  const dir = path.join(root, 'crates');
  return Object.fromEntries(fs.globSync('*/Cargo.toml', { cwd: dir }).map(path.dirname).sort().map(name => {
    const manifest = fs.readFileSync(path.join(dir, name, 'Cargo.toml'), 'utf8');
    const named = [...manifest.matchAll(/^(legion-[a-z]+)(?=\s*=|\.workspace)/gm)].map(match => match[1]);
    return [name, [...new Set(named)].filter(each => each !== name)];
  }));
}

/** The crates with everything they are built from. */
export function builtFrom(graph, crates) {
  const found = new Set();
  const visit = name => {
    if (found.has(name)) return;
    found.add(name);
    graph[name].forEach(visit);
  };
  crates.forEach(visit);
  return found;
}

const shared = file => EVERYTHING.test(file);
const any = (...tests) => file => tests.some(test => test(file));
const under = (...places) => file => places.some(place => file.startsWith(place)) && !file.endsWith('.md');
/** Whether a file reaches a program built from these crates. */
const builtWith = (graph, ...crates) => {
  const inputs = builtFrom(graph, crates);
  return file => inputs.has(/^crates\/([^/]+)\//.exec(file)?.[1]) && !OWN.test(file);
};

/** For each job of checks.yml, or part of one, whether a changed file concerns it. */
export function checksJobs(graph) {
  const here = under('.github/workflows/checks.yml');
  return {
    // Reads the code and compiles it, for every system.
    clippy: any(shared, here, under('crates/', 'scripts/check-clippy.sh', 'scripts/check.sh', 'scripts/no-cc.sh')),
    // The script and UI unit tests on macOS and Windows. Linux always runs them.
    scripts: any(shared, file => !/^(crates|docs|\.github)\/|\.md$/.test(file)),
    // Transfers and streams with the feature that is still off by default.
    features: any(shared, here, under('crates/legion-net/', 'crates/legion-cli/'), builtWith(graph, 'legion-net', 'legion-cli')),
    // The real-disk benchmark of the sync engine.
    throughput: any(shared, here, under('crates/legion-sync/tests/perf_scale.rs'), builtWith(graph, 'legion-sync')),
    // Two nodes over real ssh, on Linux and macOS. legion-e2e.yml does the same on Windows.
    e2e: any(shared, here, under('install/', 'scripts/legion-e2e'), builtWith(graph, 'legion-cli')),
    // The UI in a real browser against a real node.
    browser: any(shared, here, under('apps/ui/', 'crates/legion-tools/tests/fixtures/'), builtWith(graph, 'legion-cli')),
  };
}

/** Outside a pull request nothing is left out for having passed before. */
const NOTHING = { files: null, passed: new Set() };

/**
 * Names what a job passed with: the contents of every file that concerns it. `files` has each file
 * of the checkout with its blob, or is null outside a pull request, where every job runs anyway.
 */
export function keyOf(job, concerns, files) {
  if (!files) return undefined;
  const hash = createHash('sha256');
  for (const [file, blob] of files) if (concerns(file)) hash.update(`${blob} ${file}\n`);
  return `passed-${job}-${hash.digest('hex').slice(0, 40)}`;
}

/** What each job needs, given the files a pull request changes, or null for all of them. */
export function plan(changed, graph, { files, passed } = NOTHING, system = process.env.RUNNER_OS) {
  const jobs = checksJobs(graph);
  const needs = concerns => !changed || changed.some(concerns);
  // With the crates that use one, since the features they ask it for may no longer be enough.
  const alone = Object.keys(graph).filter(name => needs(any(shared, under(`crates/${name}/`), builtWith(graph, name))));
  const keys = {
    clippy: keyOf('clippy', jobs.clippy, files),
    // Each crate on its own is compiled by the job that tries the features, so all of them count.
    variants: keyOf('variants', any(jobs.features, under('crates/')), files),
    throughput: keyOf('throughput', jobs.throughput, files),
    e2e: keyOf(`e2e-${system}`, jobs.e2e, files),
    browser: keyOf('browser', jobs.browser, files),
  };
  const again = (job, key = keys[job]) => needs(jobs[job]) && !passed.has(key);
  return {
    clippy: again('clippy'),
    scripts: needs(jobs.scripts),
    features: again('features', keys.variants),
    // Crates to build without the rest of the workspace.
    alone: passed.has(keys.variants) ? '' : alone.join(' '),
    throughput: again('throughput'),
    e2e: again('e2e'),
    browser: again('browser'),
    keys: JSON.stringify(keys),
  };
}

/**
 * Those of the `jobs` of a workflow that have not passed yet with the files its pull_request trigger
 * lists, the last pattern that matches a file deciding as it does for GitHub.
 */
export function listedPlan(name, workflow, jobs, { files, passed } = NOTHING) {
  const list = /^ {2}pull_request:\n {4}paths:\n((?: {6}.*\n)+)/m.exec(workflow)[1];
  const patterns = [...list.matchAll(/^ {6}- '?(!?)([^'\n]+)'?$/gm)].map(([, not, pattern]) => [pattern, not === '']);
  const concerns = file => patterns.findLast(([pattern]) => path.matchesGlob(file, pattern))?.[1] ?? false;
  const keys = Object.fromEntries(jobs.map(job => [job, keyOf(`${name}-${job}`, concerns, files)]));
  return { jobs: JSON.stringify(jobs.filter(job => !passed.has(keys[job]))), keys: JSON.stringify(keys) };
}

/**
 * For each job of the app workflow, whether a changed file concerns it: `from` is everything it is
 * made from and decides on main, `when` is what makes a pull request run it before the merge.
 */
export function appJobs(graph) {
  const crates = (...names) => builtWith(graph, ...names);
  const paths = pattern => file => pattern.test(file) && !file.endsWith('.md');
  const common = any(shared, paths(/^(\.github\/(workflows\/legion-app\.yml|actions\/)|scripts\/(make-update-set|check-binary-paths)\.mjs)/));
  const node = crates('legion-cli');
  const app = any(crates('legion-link', 'legion-content', 'legion-update', 'legion-os'),
    paths(/^apps\/legion-app\/src-tauri\/(?!gen\/|linux\/|Info\.ios|tauri\.(android|linux)|deny\.toml)/));
  const own = file => file.startsWith('apps/legion-app/') && !/\.md$|\/deny\.toml$/.test(file);
  // The app carries neither the tests nor the design notes, see its build.rs.
  const ui = paths(/^apps\/ui\/(?!test\/|design\/)/);
  const linux = paths(/^(apps\/legion-app\/src-tauri\/(linux\/|tauri\.linux)|scripts\/(build-linux-app-bundles|legion-app-distro-test))/);
  const apple = paths(/^(apps\/legion-app\/src-tauri\/(gen\/apple\/|Info\.ios)|scripts\/ios-sim-)/);
  const android = paths(/^(apps\/legion-app\/(src-tauri\/(gen\/android\/|tauri\.android)|[^/]+$)|scripts\/retry-gradle)/);
  // What the bundler reads, and with the updater, how an installed app replaces itself.
  const bundler = paths(/^apps\/legion-app\/src-tauri\/(build\.rs|tauri\.conf|icons\/|capabilities\/)/);
  const updater = any(crates('legion-update'), paths(/^apps\/legion-app\/src-tauri\/(src\/updater\/|build\.rs|tauri\.conf)/));
  // A node hands the app its updates.
  const publisher = paths(/^crates\/legion-net\/src\/updates\b/);
  const lock = paths(/^apps\/legion-app\/src-tauri\/Cargo\./);
  // The app has a lock file of its own, so the root manifests hardly change it. Linux tries them.
  const settings = file => common(file) && !/^Cargo\./.test(file);
  const job = (from, when) => ({ from: any(common, ui, node, from), when: any(settings, when) });
  return {
    // The tests compare the lists and settings of every system, so they concern all of the app's
    // files. The job also starts the app on Linux, with the interface in a system web view
    // (Chromium has a job in checks.yml), and has it play what the node serves.
    rust: { from: any(common, own, node, ui), when: any(common, own, node, ui) },
    'linux-bundle': job(any(app, linux), any(app, linux)),
    'linux-update': job(any(app, linux), any(updater, publisher, linux)),
    // The packages on every system they are for, rather than on the oldest and the newest.
    distros: job(any(app, linux), any(bundler, linux, lock)),
    android: job(any(app, android), any(app, android)),
    // The build for real phones besides the one the emulator runs.
    phone: job(any(app, android), any(android, lock)),
    // The second device runs the same program and shows little more than how the project is set up.
    'ios-iphone': job(any(app, apple), any(app, apple)),
    'ios-ipad': job(any(app, apple), apple),
    ipa: job(any(app, apple), any(apple, bundler, lock)),
    // The tests and the app itself. What only a release build does is alike on every system, and
    // Linux makes one for each change to the app.
    'macos-app': job(app, app),
    'macos-bundle': job(app, bundler),
    'macos-update': job(app, updater),
    'windows-app': job(app, app),
    'windows-bundle': job(app, bundler),
    'windows-update': job(app, updater),
  };
}

/**
 * The jobs of the app workflow to run: those a pull request or a push to main concerns, or all. A
 * preview is packed only by a job that has seen both the bundle and the update work. A pull request
 * asks for one macOS runner rather than two, since it often waits longer for those than they work.
 */
export function appPlan(changed, graph, { main = false, preview = false, files, passed } = {}) {
  const all = appJobs(graph);
  const jobs = Object.keys(all).filter(job => !changed || changed.some(all[job][main ? 'from' : 'when']));
  const parts = group => jobs.filter(job => job.startsWith(`${group}-`)).map(job => job.slice(group.length + 1));
  // The job that makes the release bundle also does what the one for the app alone does.
  const phases = group => {
    const own = parts(group).filter((part, _, all) => part !== 'app' || !all.includes('bundle'));
    const together = preview || (group === 'macos' && changed && !main);
    return together && own.length ? [own.join('+')] : own;
  };
  // Whether a job has not passed yet with what concerns any part of it.
  const keys = {};
  const again = (name, ...parts) => {
    keys[name] = keyOf(`app-${name}`, any(...parts.map(part => all[part].when)), files);
    return !passed?.has(keys[name]);
  };
  const phasesAgain = group => JSON.stringify(phases(group).filter(phase => again(`${group}-${phase}`,
    ...phase.split('+').map(part => `${group}-${part}`),
    ...phase.includes('bundle') ? [{ linux: 'distros' }[group] ?? `${group}-app`] : [])));
  return {
    rust: jobs.includes('rust') && again('rust', 'rust'),
    android: jobs.includes('android') && again('android', 'android', 'phone'), phone: jobs.includes('phone'),
    ipa: jobs.includes('ipa') && again('ipa', 'ipa'),
    linux: phasesAgain('linux'), ios: JSON.stringify(again('ios', 'ios-iphone', 'ios-ipad') ? parts('ios') : []), macos: phasesAgain('macos'), windows: phasesAgain('windows'),
    distros: ['ubuntu:22.04', 'ubuntu:26.04', ...jobs.includes('distros') ? ['debian:12', 'debian:13', 'ubuntu:24.04'] : []].join(' '),
    keys: JSON.stringify(keys),
  };
}

/** The files a pull request changes, or a push when it is given the commit before, or null. */
export function changedFiles(root = '.', env = process.env) {
  const pullRequest = env.GITHUB_EVENT_NAME === 'pull_request';
  if (!pullRequest && !env.BEFORE) return null;
  return execFileSync('git', ['diff', '--name-only', '--no-renames', '-z', pullRequest ? 'HEAD^1' : env.BEFORE, 'HEAD'], { cwd: root, encoding: 'utf8' })
    .split('\0').filter(Boolean);
}

/**
 * Which jobs passed on earlier pushes of this pull request, and the files to know them by. GitHub
 * keeps the caches of one pull request from any other. Without an answer every job runs.
 */
export function passedBefore(root = '.', env = process.env, run = execFileSync) {
  if (env.GITHUB_EVENT_NAME !== 'pull_request') return NOTHING;
  const files = run('git', ['ls-tree', '-r', '-z', 'HEAD'], { cwd: root, encoding: 'utf8', maxBuffer: 1 << 26 })
    .split('\0').filter(Boolean).map(line => line.split('\t')).map(([blob, file]) => [file, blob]);
  let passed = [];
  try {
    const query = `repos/${env.GITHUB_REPOSITORY}/actions/caches?key=passed-&ref=${env.GITHUB_REF}&sort=created_at&direction=desc&per_page=100`;
    passed = run('gh', ['api', query, '--jq', '.actions_caches[].key'], { encoding: 'utf8' }).split('\n').filter(Boolean);
  } catch (error) {
    console.error(`Could not ask which jobs passed before, so none is left out for that: ${error.message}`);
  }
  return { files, passed: new Set(passed) };
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [changed, graph, before] = [changedFiles(), crateGraph(), passedBefore()];
  const [workflow, ...jobs] = process.argv.slice(2);
  const outputs = !workflow ? plan(changed, graph, before)
    : workflow === 'app' ? appPlan(changed, graph, { main: process.env.GITHUB_EVENT_NAME === 'push', preview: process.env.PREVIEW === 'true', ...before })
      : listedPlan(workflow, fs.readFileSync(`.github/workflows/${workflow}.yml`, 'utf8'), jobs, before);
  for (const [name, value] of Object.entries(outputs)) console.log(`${name}=${value}`);
}
