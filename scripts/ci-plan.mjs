// Works out which of the costly CI jobs a pull request can affect, so that the others need not run.
// Main runs every job of checks.yml, and nearly all of legion-app.yml whenever the app or its node
// changed at all. The weekly run and one started by hand run everything.
//
//   node scripts/ci-plan.mjs >> "$GITHUB_OUTPUT"      the jobs of checks.yml
//   node scripts/ci-plan.mjs app >> "$GITHUB_OUTPUT"  the jobs of legion-app.yml
//   node scripts/ci-plan.mjs legion-packages amd64=build-amd64 >> "$GITHUB_OUTPUT"
//                                                     a job of a workflow with a list of paths, and
//                                                     what to call it
//
// It reads the merge commit GitHub makes for a pull request, so the checkout has to be two commits
// deep. Each line it prints is a job's name with true or false, or with what it concerns.
//
// A workflow counts by its jobs: `.github/workflows/checks.yml#browser` stands for all that settles
// how that job runs. Which scripts and actions a job uses is read from there and from those, so
// there is no list to keep, and a change to the Windows job leaves the Mac alone.
//
// A job that passed on an earlier push of the pull request is left out too, as long as every file
// that concerns it still has the contents it passed with. Such a job leaves a cache behind that is
// named after them (.github/actions/passed), and `keys` has the name each job is to use. A job that
// does several things at once is named after each of them.
//
// The log says of every job why it runs or not, and so does the summary of the run, once.
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

// A change to one of these can affect any job that builds something. Cargo, Clippy and rustfmt look
// for their settings in every directory above a crate.
const EVERYTHING = /^(Cargo\.(toml|lock)|rust-toolchain\.toml|\.?(clippy|rustfmt)\.toml|\.cargo\/config.*|crates\/[^/]+)$/;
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

/**
 * The jobs of a workflow, each with the text that settles how it runs: what the workflow sets for
 * all of them, its own lines, the steps it takes from another by an anchor, and the jobs it waits
 * for. When the workflow runs, and what comments say, is not part of that.
 */
export function workflowJobs(workflow) {
  // Git writes the line ends of Windows there.
  const text = workflow.replaceAll('\r\n', '\n').replace(/^ {0,6}#.*\n/gm, '');
  const start = text.search(/^jobs:\n/m);
  const settings = text.slice(0, start).replace(/^on:\n(?: .*\n|\n)*/m, '');
  const jobs = new Map(text.slice(start).split(/^ {2}(?=[\w-]+:\n)/m).slice(1).map(job => [/^[\w-]+/.exec(job)[0], job]));
  const lines = text.split('\n');
  const indent = line => line.trim() ? line.search(/\S/) : Infinity;
  const anchored = name => {
    const first = lines.findIndex(line => new RegExp(`&${name}(?![\\w-])`).test(line));
    if (first < 0) return '';
    const end = lines.findIndex((line, at) => at > first && indent(line) <= indent(lines[first]));
    return lines.slice(first, end < 0 ? undefined : end).join('\n');
  };
  const complete = job => {
    const parts = new Set([settings, job]);
    for (const part of parts) {
      for (const [, name] of part.matchAll(/(?:- |: )\*([\w-]+)$/gm)) parts.add(anchored(name));
      for (const [, names] of part.matchAll(/^ {4}needs: \[?([^\]\n]+)/gm)) names.split(/, */).forEach(name => parts.add(jobs.get(name)));
    }
    return [...parts].join('\n');
  };
  return new Map([...jobs].map(([name, job]) => [name, complete(job)]));
}

/** What a script or action is called by those that use it, or null for any other file. */
const helper = file => /^\.github\/actions\/[^/]+/.exec(file)?.[0] ?? (file.startsWith('scripts/') ? path.basename(file) : null);

/**
 * Tells for a job of a workflow whether a file settles how it runs: the job itself, a script or an
 * action it names, or one that those name.
 */
export function jobUses(root = '.', read = file => fs.readFileSync(path.join(root, file), 'utf8'),
  helpers = fs.globSync(['scripts/**/*.*', '.github/actions/*/*'], { cwd: root }).map(file => file.replaceAll('\\', '/'))) {
  const code = text => text.replace(/^\s*(#|\/\/|\/?\*).*$/gm, '');
  const calls = (text, name) => new RegExp(`(?<![\\w-])${name.replaceAll('.', '\\.')}(?![\\w-])`).test(text);
  const texts = new Map(helpers.map(file => [file, code(read(file))]));
  return (workflow, job) => {
    let named = code(workflowJobs(read(workflow)).get(job));
    const left = new Set(helpers);
    for (let found = true; found;) {
      found = [...left].filter(file => calls(named, helper(file)));
      for (const file of found) named += `\n${texts.get(file)}`, left.delete(file);
      found = found.length > 0;
    }
    return file => file === `${workflow}#${job}` || (helper(file) !== null && calls(named, helper(file)));
  };
}

const CHECKS = '.github/workflows/checks.yml', APP = '.github/workflows/legion-app.yml';

/** For each job of checks.yml, or part of one, whether a changed file concerns it. */
export function checksJobs(graph, uses = jobUses()) {
  const job = (name, ...tests) => any(shared, uses(CHECKS, name), ...tests);
  return {
    // Reads the code and compiles it, for every system. The rest of its job always runs.
    clippy: job('lint', under('crates/')),
    // The script and UI unit tests on macOS and Windows. Linux always runs them.
    scripts: job('rust', file => !/^(crates|docs|\.github)\/|\.md$/.test(file)),
    // Transfers and streams with the feature that is still off by default.
    features: job('rust-variants', under('crates/legion-net/', 'crates/legion-cli/'), builtWith(graph, 'legion-net', 'legion-cli')),
    // Two nodes over real ssh, on Linux and macOS. legion-e2e.yml does the same on Windows.
    e2e: job('rust', under('install/'), builtWith(graph, 'legion-cli')),
    // The UI in a real browser against a real node.
    browser: job('ui-browser', under('apps/ui/', 'crates/legion-tools/tests/fixtures/'), builtWith(graph, 'legion-cli')),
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

/** One name for the records of all that a job did. passedBefore takes it apart again. */
const joined = records => records.filter(Boolean).join('+') || undefined;

/** Whether a job is to run and why, given the first file that asks for it, or true, and its key. */
function verdict(cause, passed, otherwise = 'nothing that concerns it changed') {
  if (!cause) return [false, otherwise];
  if (passed) return [false, 'passed on an earlier push with the same files'];
  return [true, cause === true ? 'everything runs' : `for ${cause}`];
}

/**
 * What each job needs, given the files a pull request changes, or null for all of them. `tell` hears
 * of each whether it runs and why.
 */
export function plan(changed, graph, { files, passed } = NOTHING, { system = process.env.RUNNER_OS, uses = jobUses(), tell = () => {} } = {}) {
  const jobs = checksJobs(graph, uses);
  const needs = concerns => !changed || changed.some(concerns);
  // With the crates that use one, since the features they ask it for may no longer be enough.
  const alone = Object.keys(graph).filter(name => needs(any(shared, uses(CHECKS, 'rust-variants'), under(`crates/${name}/`), builtWith(graph, name))));
  const keys = {
    clippy: keyOf('clippy', jobs.clippy, files),
    // Each crate on its own is compiled by the job that tries the features, so all of them count.
    variants: keyOf('variants', any(jobs.features, under('crates/')), files),
    e2e: keyOf(`e2e-${system}`, jobs.e2e, files),
    browser: keyOf('browser', jobs.browser, files),
  };
  const again = (job, key = keys[job]) => {
    const [runs, why] = verdict(changed ? changed.find(jobs[job]) : true, passed.has(key));
    tell(job, runs, why);
    return runs;
  };
  tell('each crate alone', ...verdict(alone.join(' '), passed.has(keys.variants)));
  return {
    clippy: again('clippy'),
    scripts: again('scripts'),
    features: again('features', keys.variants),
    // Crates to build without the rest of the workspace.
    alone: passed.has(keys.variants) ? '' : alone.join(' '),
    e2e: again('e2e'),
    browser: again('browser'),
    keys: JSON.stringify(keys),
  };
}

/**
 * Those of the `jobs` of a workflow that have not passed yet with the files its pull_request trigger
 * lists, the last pattern that matches a file deciding as it does for GitHub. Of the workflow and
 * the scripts among those, only what a job uses counts.
 */
export function listedPlan(name, workflow, jobs, { files, passed } = NOTHING, { uses = jobUses(), tell = () => {} } = {}) {
  const list = /^ {2}pull_request:\n {4}paths:\n((?: {6}.*\n)+)/m.exec(workflow)[1];
  const patterns = [...list.matchAll(/^ {6}- '?(!?)([^'\n]+)'?$/gm)].map(([, not, pattern]) => [pattern, not === '']);
  const listed = file => patterns.findLast(([pattern]) => path.matchesGlob(file, pattern))?.[1] ?? false;
  const keys = Object.fromEntries(Object.entries(jobs).map(([called, job]) => {
    const used = uses(`.github/workflows/${name}.yml`, job);
    return [called, keyOf(`${name}-${called}`, file => used(file) || (!file.startsWith('.github/') && helper(file) === null && listed(file)), files)];
  }));
  const run = Object.keys(jobs).filter(called => {
    const [runs, why] = verdict('a file that starts this workflow', passed.has(keys[called]));
    tell(called, runs, why);
    return runs;
  });
  return { jobs: JSON.stringify(run), keys: JSON.stringify(keys) };
}

/**
 * For each job of the app workflow, whether a changed file concerns it: `from` is everything it is
 * made from, `when` is what makes a pull request run it before the merge, and `main` is what makes a
 * push to main run it, which is `from` unless it says otherwise. The weekly run does everything.
 */
export function appJobs(graph, uses = jobUses()) {
  const crates = (...names) => builtWith(graph, ...names);
  const paths = pattern => file => pattern.test(file) && !file.endsWith('.md');
  const node = crates('legion-cli');
  const app = any(crates('legion-link', 'legion-content', 'legion-update', 'legion-os'),
    paths(/^apps\/legion-app\/src-tauri\/(?!gen\/|linux\/|Info\.ios|tauri\.(android|ios|linux|macos|windows)\.|deny\.toml)/));
  const own = file => file.startsWith('apps/legion-app/') && !/\.md$|\/deny\.toml$/.test(file);
  // The app carries neither the tests nor the design notes, see its build.rs.
  const ui = paths(/^apps\/ui\/(?!test\/|design\/)/);
  const linux = paths(/^apps\/legion-app\/src-tauri\/(linux\/|tauri\.linux)/);
  const apple = paths(/^apps\/legion-app\/src-tauri\/(gen\/apple\/|Info\.ios|tauri\.ios)/);
  const android = paths(/^apps\/legion-app\/(src-tauri\/(gen\/android\/|tauri\.android)|[^/]+$)/);
  const mac = paths(/^apps\/legion-app\/src-tauri\/tauri\.macos/);
  const windows = paths(/^apps\/legion-app\/src-tauri\/tauri\.windows/);
  // What the bundler reads, and with the updater, how an installed app replaces itself.
  const bundler = paths(/^apps\/legion-app\/src-tauri\/(build\.rs|tauri\.conf|icons\/|capabilities\/)/);
  const updater = any(crates('legion-update'), paths(/^apps\/legion-app\/src-tauri\/(src\/updater\/|build\.rs|tauri\.conf)/));
  // A node hands the app its updates.
  const publisher = paths(/^crates\/legion-net\/src\/updates\b/);
  const lock = paths(/^apps\/legion-app\/src-tauri\/Cargo\./);
  // The app has a lock file of its own. The other one is that of the node Linux tries it with.
  const settings = file => shared(file) && file !== 'Cargo.lock';
  const job = (name, from, when, main) => {
    const used = uses(APP, name);
    return { from: any(shared, used, ui, node, from), when: any(settings, used, when), ...main && { main: any(settings, used, main) } };
  };
  const tests = any(shared, uses(APP, 'rust-check'), own, node, ui);
  return {
    // The tests compare the lists and settings of every system, so they concern all of the app's
    // files. The job also starts the app on Linux, with the interface in a system web view
    // (Chromium has a job in checks.yml), and has it play what the node serves.
    rust: { from: tests, when: tests },
    'linux-bundle': job('linux-desktop', any(app, linux), any(app, linux)),
    'linux-update': job('linux-desktop', any(app, linux), any(updater, publisher, linux)),
    // The packages on every system they are for, rather than on the oldest and the newest.
    distros: job('linux-desktop', any(app, linux), any(bundler, linux, lock)),
    android: job('android', any(app, android), any(app, android)),
    // The build for real phones besides the one the emulator runs.
    phone: job('android', any(app, android), any(android, lock)),
    // Both devices run the same program, and a second one shows little more than how the project is
    // set up. So unless that changes, a pull request tries it on an iPhone and main on an iPad, or on
    // the iPhone if the pull request had no reason to.
    'ios-iphone': job('ios', any(app, apple), any(app, apple), apple),
    'ios-ipad': job('ios', any(app, apple), apple, any(app, apple)),
    // The program of the simulator, for a device and packed.
    ipa: job('ios-ipa', any(app, apple), any(apple, bundler, lock), any(apple, bundler, lock)),
    // The tests and the app itself. What only a release build does is alike on every system, and
    // Linux makes one for each change to the app.
    'macos-app': job('macos-desktop', any(app, mac), any(app, mac)),
    'macos-bundle': job('macos-desktop', any(app, mac), any(bundler, mac)),
    'macos-update': job('macos-desktop', any(app, mac), any(updater, mac)),
    'windows-app': job('windows-desktop', any(app, windows), any(app, windows)),
    'windows-bundle': job('windows-desktop', any(app, windows), any(bundler, windows)),
    'windows-update': job('windows-desktop', any(app, windows), any(updater, windows)),
  };
}

/**
 * The jobs of the app workflow to run: those a pull request or a push to main concerns, or all. Each
 * system has one job, which builds the app once for all of its parts. Only where the bundle is built
 * as it ships does the update, which is not, get a job of its own. A preview is packed by a job that
 * has seen both work.
 */
export function appPlan(changed, graph, { main = false, shipped = false, preview = false, files, passed, uses, tell = () => {} } = {}) {
  const all = appJobs(graph, uses);
  // Each part has a record of its own, so that a later push repeats only what its changes concern.
  const records = Object.fromEntries(Object.entries(all).map(([part, { when }]) => [part, keyOf(`app-${part}`, when, files)]));
  const needed = new Set();
  const untried = !changed?.some(all['ios-iphone'].when);
  for (const [part, { from, when, main: own = from }] of Object.entries(all)) {
    const merged = part === 'ios-iphone' && untried ? from : own;
    const cause = changed ? changed.find(main ? merged : when) : true;
    const otherwise = !changed?.some(from) ? undefined
      : `${!main && changed.some(merged) ? 'main runs it after the merge' : 'the weekly run does it'}, or start this workflow by hand`;
    const [runs, why] = verdict(cause, passed?.has(records[part]), otherwise);
    if (runs) needed.add(part);
    tell(part, runs, why);
  }
  const keys = {};
  // The parts of a system in the jobs they are done by. `beside` are done with a part, by its job.
  const phases = (group, beside = {}) => {
    let own = [...needed].filter(part => part.startsWith(`${group}-`)).map(part => part.slice(group.length + 1));
    // The job that makes the release bundle also does what the one for the app alone does.
    if (own.includes('bundle')) own = own.filter(part => part !== 'app');
    if (own.length && (preview || !shipped)) own = [own.join('+')];
    for (const phase of own) {
      const parts = phase.split('+').flatMap(part => [`${group}-${part}`, ...(beside[part] ?? []).filter(other => needed.has(other))]);
      keys[`${group}-${phase}`] = joined(parts.map(part => records[part]));
    }
    return JSON.stringify(own);
  };
  const devices = ['iphone', 'ipad'].filter(device => needed.has(`ios-${device}`));
  const [android, phone, rust, ipa] = ['android', 'phone', 'rust', 'ipa'].map(part => needed.has(part));
  keys.rust = records.rust;
  keys.ipa = records.ipa;
  keys.android = joined([records.android, ...phone ? [records.phone] : []]);
  keys.ios = joined(devices.map(device => records[`ios-${device}`]));
  return {
    rust, android: android || phone, phone, ipa,
    linux: phases('linux', { bundle: ['distros'] }), ios: JSON.stringify(devices),
    macos: phases('macos', { bundle: ['macos-app'] }), windows: phases('windows', { bundle: ['windows-app'] }),
    distros: ['ubuntu:22.04', 'ubuntu:26.04', ...needed.has('distros') ? ['debian:12', 'debian:13', 'ubuntu:24.04'] : []].join(' '),
    keys: JSON.stringify(keys),
  };
}

const isWorkflow = file => /^\.github\/workflows\/[^/]+\.ya?ml$/.test(file);

/**
 * The files a pull request changes, or a push when it is given the commit before, or null. A changed
 * workflow is there by those of its jobs that run in another way now.
 */
export function changedFiles(root = '.', env = process.env) {
  const pullRequest = env.GITHUB_EVENT_NAME === 'pull_request';
  if (!pullRequest && !env.BEFORE) return null;
  const git = (...args) => execFileSync('git', args, { cwd: root, encoding: 'utf8', maxBuffer: 1 << 26 });
  const before = pullRequest ? 'HEAD^1' : env.BEFORE;
  const jobs = (commit, file) => git('ls-tree', '--name-only', commit, '--', file) ? workflowJobs(git('show', `${commit}:${file}`)) : new Map();
  return git('diff', '--name-only', '--no-renames', '-z', before, 'HEAD').split('\0').filter(Boolean).flatMap(file => {
    if (!isWorkflow(file)) return [file];
    const [then, now] = [jobs(before, file), jobs('HEAD', file)];
    return [...new Set([...then.keys(), ...now.keys()])].filter(job => then.get(job) !== now.get(job)).map(job => `${file}#${job}`);
  });
}

/**
 * Which jobs passed on earlier pushes of this pull request, and the files to know them by. GitHub
 * keeps the caches of one pull request from any other. Without an answer every job runs, and so it
 * does for a fork, whose earlier push could have changed the workflow to say of any job that it passed.
 */
export function passedBefore(root = '.', env = process.env, run = execFileSync) {
  if (env.GITHUB_EVENT_NAME !== 'pull_request') return NOTHING;
  const files = run('git', ['ls-tree', '-r', '-z', 'HEAD'], { cwd: root, encoding: 'utf8', maxBuffer: 1 << 26 })
    .split('\0').filter(Boolean).map(line => line.split('\t')).flatMap(([blob, file]) => !isWorkflow(file) ? [[file, blob]]
      : [...workflowJobs(fs.readFileSync(path.join(root, file), 'utf8'))].map(([job, text]) => [`${file}#${job}`, createHash('sha256').update(text).digest('hex')]));
  const { pull_request: { head } } = JSON.parse(fs.readFileSync(env.GITHUB_EVENT_PATH, 'utf8'));
  if (head.repo?.full_name !== env.GITHUB_REPOSITORY) return { files, passed: new Set() };
  let passed = [];
  try {
    const query = `repos/${env.GITHUB_REPOSITORY}/actions/caches?key=passed-&ref=${env.GITHUB_REF}&sort=created_at&direction=desc&per_page=100`;
    passed = run('gh', ['api', query, '--jq', '.actions_caches[].key'], { encoding: 'utf8' }).split('\n').filter(Boolean);
  } catch (error) {
    console.error(`Could not ask which jobs passed before, so none is left out for that: ${error.message}`);
  }
  return { files, passed: new Set(passed.flatMap(name => name.split('+'))) };
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [changed, graph, before] = [changedFiles(), crateGraph(), passedBefore()];
  const [workflow, ...jobs] = process.argv.slice(2);
  const reasons = [];
  const tell = (job, runs, why) => reasons.push(`- ${job} ${runs ? 'runs' : 'is left out'}: ${why.replaceAll(/[\r\n`<]/g, ' ')}`);
  const outputs = !workflow ? plan(changed, graph, before, { tell })
    : workflow === 'app' ? appPlan(changed, graph, { main: process.env.GITHUB_EVENT_NAME === 'push', shipped: process.env.SHIPPED === 'true', preview: process.env.PREVIEW === 'true', ...before, tell })
      : listedPlan(workflow, fs.readFileSync(`.github/workflows/${workflow}.yml`, 'utf8'), Object.fromEntries(jobs.map(job => job.split('='))), before, { tell });
  for (const [name, value] of Object.entries(outputs)) console.log(`${name}=${value}`);
  console.error(reasons.join('\n'));
  // The Rust job asks on every system, for what differs between them.
  if (process.env.GITHUB_STEP_SUMMARY && process.env.GITHUB_JOB !== 'rust') fs.appendFileSync(process.env.GITHUB_STEP_SUMMARY, `${reasons.join('\n')}\n`);
}
