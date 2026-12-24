// Works out which of the costly CI jobs a pull request can affect, so that the others need not run.
// Main runs every job of checks.yml, and those of legion-app.yml whose app or node changed at all.
// A run started by hand runs everything.
//
//   node scripts/ci-plan.mjs >> "$GITHUB_OUTPUT"      the jobs of checks.yml
//   node scripts/ci-plan.mjs app >> "$GITHUB_OUTPUT"  the jobs of legion-app.yml
//
// It reads the merge commit GitHub makes for a pull request, so the checkout has to be two commits
// deep. Each line it prints is a job's name with true or false, or with what it concerns.
import { execFileSync } from 'node:child_process';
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

/** What each job needs, given the files a pull request changes, or null for all of them. */
export function plan(changed, graph) {
  const every = !changed || changed.some(file => EVERYTHING.test(file));
  const crateOf = file => /^crates\/([^/]+)\//.exec(file)?.[1];
  // Whether a change reaches a program built from these crates.
  const built = (...crates) => {
    const inputs = builtFrom(graph, crates);
    return changed.some(file => inputs.has(crateOf(file)) && !OWN.test(file));
  };
  const under = (...places) => changed.some(file => places.some(place => file.startsWith(place)) && !file.endsWith('.md'));
  const needs = condition => every || condition();

  // With the crates that use one, since the features they ask it for may no longer be enough.
  const alone = Object.keys(graph).filter(name => needs(() => under(`crates/${name}/`) || built(name)));

  return {
    // The script and UI unit tests on macOS and Windows. Linux always runs them.
    scripts: needs(() => changed.some(file => !/^(crates|docs|\.github)\/|\.md$/.test(file))),
    // Transfers and streams with the feature that is still off by default.
    features: needs(() => under('.github/workflows/checks.yml', 'crates/legion-net/', 'crates/legion-cli/')
      || built('legion-net', 'legion-cli')),
    // Crates to build without the rest of the workspace.
    alone: alone.join(' '),
    // The real-disk benchmark of the sync engine.
    throughput: needs(() => under('.github/workflows/checks.yml', 'crates/legion-sync/tests/perf_scale.rs') || built('legion-sync')),
    // Two nodes over real ssh, on Linux and macOS. legion-e2e.yml does the same on Windows.
    e2e: needs(() => under('.github/workflows/checks.yml', 'install/', 'scripts/legion-e2e') || built('legion-cli')),
    // The UI in a real browser against a real node.
    browser: needs(() => under('.github/workflows/checks.yml', 'apps/ui/', 'crates/legion-tools/tests/fixtures/') || built('legion-cli')),
  };
}

/**
 * For each job of the app workflow, whether a changed file concerns it: `from` is everything it is
 * made from and decides on main, `when` is what makes a pull request run it before the merge.
 */
export function appJobs(graph) {
  const crates = (...names) => {
    const inputs = builtFrom(graph, names);
    return file => inputs.has(/^crates\/([^/]+)\//.exec(file)?.[1]) && !OWN.test(file);
  };
  const paths = pattern => file => pattern.test(file) && !file.endsWith('.md');
  const any = (...tests) => file => tests.some(test => test(file));
  const shared = any(file => EVERYTHING.test(file), paths(/^(\.github\/(workflows\/legion-app\.yml|actions\/)|scripts\/(make-update-set|check-binary-paths)\.mjs)/));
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
  const settings = file => shared(file) && !/^Cargo\./.test(file);
  const job = (from, when) => ({ from: any(shared, ui, node, from), when: any(settings, when) });
  return {
    // The tests compare the lists and settings of every system, so they concern all of the app's
    // files. The job also starts the app on Linux, with the interface in a system web view
    // (Chromium has a job in checks.yml), and has it play what the node serves.
    rust: { from: any(shared, own, node, ui), when: any(shared, own, node, ui) },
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
export function appPlan(changed, graph, { main = false, preview = false } = {}) {
  const all = appJobs(graph);
  const jobs = Object.keys(all).filter(job => !changed || changed.some(all[job][main ? 'from' : 'when']));
  const parts = group => jobs.filter(job => job.startsWith(`${group}-`)).map(job => job.slice(group.length + 1));
  // The job that makes the release bundle also does what the one for the app alone does.
  const phases = group => {
    const all = parts(group).filter((part, _, all) => part !== 'app' || !all.includes('bundle'));
    const together = preview || (group === 'macos' && changed && !main);
    return JSON.stringify(together && all.length ? [all.join('+')] : all);
  };
  return {
    rust: jobs.includes('rust'), android: jobs.includes('android'), phone: jobs.includes('phone'), ipa: jobs.includes('ipa'),
    linux: phases('linux'), ios: JSON.stringify(parts('ios')), macos: phases('macos'), windows: phases('windows'),
    distros: ['ubuntu:22.04', 'ubuntu:26.04', ...jobs.includes('distros') ? ['debian:12', 'debian:13', 'ubuntu:24.04'] : []].join(' '),
  };
}

/** The files a pull request changes, or a push when it is given the commit before, or null. */
export function changedFiles(root = '.', env = process.env) {
  const pullRequest = env.GITHUB_EVENT_NAME === 'pull_request';
  if (!pullRequest && !env.BEFORE) return null;
  return execFileSync('git', ['diff', '--name-only', '--no-renames', '-z', pullRequest ? 'HEAD^1' : env.BEFORE, 'HEAD'], { cwd: root, encoding: 'utf8' })
    .split('\0').filter(Boolean);
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [changed, graph] = [changedFiles(), crateGraph()];
  const outputs = process.argv[2] === 'app' ? appPlan(changed, graph, { main: process.env.GITHUB_EVENT_NAME === 'push', preview: process.env.PREVIEW === 'true' }) : plan(changed, graph);
  for (const [name, value] of Object.entries(outputs)) console.log(`${name}=${value}`);
}
