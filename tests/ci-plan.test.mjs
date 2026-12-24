import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { appJobs, appPlan, builtFrom, changedFiles, crateGraph, jobUses, listedPlan, passedBefore, plan, workflowJobs } from '../scripts/ci-plan.mjs';

const repository = path.resolve(import.meta.dirname, '..');
const graph = crateGraph(repository);
const read = file => fs.readFileSync(path.join(repository, file), 'utf8').replaceAll('\r\n', '\n');
const CHECKS = '.github/workflows/checks.yml', APP = '.github/workflows/legion-app.yml';
const needed = files => Object.entries(plan(files, graph)).filter(([, value]) => value === true).map(([job]) => job);

test('every job runs on main and when a change can reach all of them', () => {
  const all = plan(null, graph);
  const { alone, keys, ...jobs } = all;
  assert.ok(Object.values(jobs).every(value => value === true), JSON.stringify(jobs));
  assert.equal(alone, Object.keys(graph).join(' '));
  assert.equal(keys, '{}', 'nobody asks main what passed');
  assert.equal(changedFiles('.', { GITHUB_EVENT_NAME: 'push' }), null);
  for (const file of ['Cargo.lock', 'Cargo.toml', 'rust-toolchain.toml', 'clippy.toml', '.rustfmt.toml', 'crates/clippy.toml', 'scripts/ci-plan.mjs']) {
    assert.deepEqual(plan([file], graph), all, file);
  }
});

test('a pull request runs what its files are part of', () => {
  assert.ok(builtFrom(graph, ['legion-cli']).has('legion-proto'), 'dependencies of dependencies count');
  assert.deepEqual(needed(['docs/legion/files.md', 'crates/legion-sync/README.md']), []);
  assert.deepEqual(needed(['crates/legion-sync/src/engine.rs']), ['clippy']);
  assert.deepEqual(needed(['crates/legion-sync/tests/simulator.rs']), ['clippy']);
  assert.deepEqual(needed(['crates/legion-net/tests/stream.rs']), ['clippy', 'features']);
  assert.deepEqual(needed(['crates/legion-proto/src/lib.rs']), ['clippy', 'features', 'e2e', 'browser']);
  assert.deepEqual(needed(['apps/ui/app.js']), ['scripts', 'browser']);
  assert.deepEqual(needed(['crates/legion-tools/tests/fixtures/pictures/one.heic']), ['clippy', 'browser'], 'its pictures come from there');
  assert.deepEqual(needed(['install/legion.sh']), ['scripts', 'e2e']);
  assert.deepEqual(needed([`${CHECKS}#ui-browser`]), ['browser']);
  assert.deepEqual(needed([`${CHECKS}#rust`]), ['scripts', 'e2e']);
  assert.deepEqual(needed(['.github/actions/rust/action.yml']), ['scripts', 'features', 'e2e', 'browser'], 'the other one does without it');
  assert.deepEqual(needed(['scripts/legion-e2e.mjs']), ['scripts', 'e2e']);
  assert.deepEqual(needed([`${APP}#ios`]), []);
});

test('a job of a workflow is all that settles how it runs', () => {
  const workflow = `name: Two
on:
  push:
    paths: [docs/**]
env:
  LEVEL: 1
jobs:
  first:
    steps:
      - &checkout
        uses: actions/checkout
        with:
          depth: 2
      - run: echo "*glob"
  # Waits for the first.
  second:
    needs: first
    steps:
      # The same.
      - *checkout
      - run: |
          # kept, since it may be a script of its own
          sh scripts/two.sh
  third:
    steps:
      - *checkout
`;
  const jobs = workflowJobs(workflow);
  assert.deepEqual([...jobs.keys()], ['first', 'second', 'third']);
  assert.deepEqual(workflowJobs(workflow.replaceAll('\n', '\r\n')), jobs, 'as Git checks it out on Windows');
  const changes = (from, to) => {
    assert.ok(workflow.includes(from), from);
    const now = workflowJobs(workflow.replace(from, to));
    return [...jobs.keys()].filter(job => jobs.get(job) !== now.get(job));
  };
  assert.deepEqual(changes('LEVEL: 1', 'LEVEL: 2'), ['first', 'second', 'third']);
  assert.deepEqual(changes('depth: 2', 'depth: 3'), ['first', 'second', 'third'], 'a step others take by its anchor');
  assert.deepEqual(changes('"*glob"', '"other"'), ['first', 'second'], 'a job another one waits for');
  assert.deepEqual(changes('two.sh', 'three.sh'), ['second']);
  assert.deepEqual(changes('# kept', '# gone'), ['second']);
  for (const [from, to] of [['# The same.', '# Another.'], ['# Waits', '# Still waits'], ['docs/**', 'crates/**']]) assert.deepEqual(changes(from, to), [], from);
  const waits = needs => workflowJobs(workflow.replace('needs: first', needs)).get('second').includes('*glob');
  for (const needs of ['needs: "first"', 'needs: first # why', 'needs: [ third, first ]', "needs: ['first']", 'needs:\n      - third\n      - first # why']) assert.ok(waits(needs), needs);
  assert.throws(() => waits('needs: fist'), /needs fist, which/);
});

test('the crate graph has every crate a manifest names, whatever it is called', t => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'legion-graph-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const crate = (name, manifest) => (fs.mkdirSync(path.join(dir, 'crates', name), { recursive: true }), fs.writeFileSync(path.join(dir, 'crates', name, 'Cargo.toml'), manifest));
  crate('legion-net', '[package]\nname = "legion-net"\n');
  crate('legion-net-v2', '[package]\nname = "legion-net-v2"\n# Not legion-tls.\n[dependencies]\nlegion-net.workspace = true\n');
  crate('legion-tls', '[package]\nname = "legion-tls"\n[dev-dependencies.legion-net-v2]\npath = "../legion-net-v2"\n');
  crate('legion-app', '[package]\nname = "legion-app"\n[dependencies]\n"legion-tls" = "1"\nnet = { package = "legion-net", version = "1" }\n');
  assert.deepEqual(crateGraph(dir), { 'legion-app': ['legion-net', 'legion-tls'], 'legion-net': [], 'legion-net-v2': ['legion-net'], 'legion-tls': ['legion-net-v2'] });
});

test('a job uses the scripts and actions it names, and what those name', () => {
  const files = {
    'ci.yml': 'jobs:\n  one:\n    steps:\n      - uses: ./.github/actions/tool\n      - run: sh ../../scripts/build.sh gone.sh\n  two:\n    steps:\n      - run: sh scripts/rebuild.sh\n',
    '.github/actions/tool/action.yml': 'runs:\n  # Not notes.sh.\n  - run: node scripts/tool.mjs\n',
    '.github/actions/tool/data.toml': '',
    'scripts/build.sh': '#!/bin/sh\n# See notes.sh.\n. "$dir/lib/common.sh"\n',
    'scripts/lib/common.sh': 'sh build.sh\n', 'scripts/tool.mjs': "// Like notes.sh.\nimport './part.mjs';\n", 'scripts/part.mjs': '', 'scripts/notes.sh': '', 'scripts/rebuild.sh': '',
  };
  const uses = jobUses('.', file => files[file], Object.keys(files).slice(1));
  const used = job => [...Object.keys(files), 'scripts/gone.sh', 'ci.yml#one', 'ci.yml#two', 'crates/build.sh'].filter(uses('ci.yml', job));
  assert.deepEqual(used('one'), ['.github/actions/tool/action.yml', '.github/actions/tool/data.toml', 'scripts/build.sh', 'scripts/lib/common.sh', 'scripts/tool.mjs', 'scripts/part.mjs', 'scripts/gone.sh', 'ci.yml#one'],
    'also one that is there no longer');
  assert.deepEqual(used('two'), ['scripts/rebuild.sh', 'ci.yml#two']);
});

test('GitHub starts a workflow for every script that only its jobs use', () => {
  // checks.yml runs for every change, and so tries the scripts it has in common with the others.
  const uses = jobUses(repository);
  const helpers = fs.globSync(['scripts/**/*.*', '.github/actions/*/*'], { cwd: repository }).map(file => file.replaceAll('\\', '/'));
  const used = (file, text) => helpers.filter(each => [...workflowJobs(text).keys()].some(job => uses(file, job)(each)));
  const tried = used(CHECKS, read(CHECKS));
  assert.ok(tried.includes('scripts/ci-plan.mjs'));
  for (const name of ['legion-app', 'legion-e2e', 'legion-packages']) {
    const file = `.github/workflows/${name}.yml`;
    const text = read(file);
    const lists = [...text.matchAll(/^ {4}paths:\n((?: {6}.*\n)+)/gm)].map(([, list]) => [...list.matchAll(/^ {6}- '?([^'\n]+)'?$/gm)].map(match => match[1]));
    assert.ok(lists.length > 0, name);
    const own = used(file, text).filter(each => !tried.includes(each));
    for (const list of lists) assert.deepEqual(own.filter(each => !list.some(pattern => path.matchesGlob(each, pattern))), [], name);
  }
});

test('a changed workflow is there by the jobs that changed', t => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'legion-plan-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const git = (...args) => execFileSync('git', ['-c', 'user.name=t', '-c', 'user.email=t@example.com', '-c', 'commit.gpgsign=false', ...args], { cwd: dir, encoding: 'utf8' }).trim();
  const write = (name, text) => (fs.mkdirSync(path.dirname(path.join(dir, name)), { recursive: true }), fs.writeFileSync(path.join(dir, name), text));
  const two = (one, other) => `on: push\njobs:\n  one:\n    run: ${one}\n  other:\n    run: ${other}\n`;
  git('init', '-q');
  write('.github/workflows/two.yml', two(1, 1));
  write('.github/workflows/old.yml', two(1, 1));
  write('a file', '1');
  git('add', '.'); git('commit', '-qm', 'before');
  const BEFORE = git('rev-parse', 'HEAD');
  write('.github/workflows/two.yml', two(1, 2));
  write('.github/workflows/new.yml', 'on: push\njobs:\n  only:\n    run: 1\n');
  write('a file', '2');
  fs.rmSync(path.join(dir, '.github/workflows/old.yml'));
  git('add', '-A'); git('commit', '-qm', 'after');
  const expected = ['.github/workflows/new.yml#only', '.github/workflows/old.yml#one', '.github/workflows/old.yml#other', '.github/workflows/two.yml#other', 'a file'];
  assert.deepEqual(changedFiles(dir, { GITHUB_EVENT_NAME: 'push', BEFORE }), expected);
  assert.deepEqual(changedFiles(dir, { GITHUB_EVENT_NAME: 'pull_request' }), expected);
});

test('a crate is built alone when it or one below it changes', () => {
  const alone = file => plan([file], graph).alone.split(' ').filter(Boolean);
  assert.deepEqual(alone('docs/legion/files.md'), []);
  assert.deepEqual(alone('crates/legion-net/tests/stream.rs'), ['legion-net']);
  const dependents = Object.keys(graph).filter(name => builtFrom(graph, [name]).has('legion-xfer'));
  for (const file of ['Cargo.toml', 'src/lib.rs']) assert.deepEqual(alone(`crates/legion-xfer/${file}`), dependents, file);
  assert.ok(dependents.length > 2);
});

test('the app is tried where a change can break it, and packed and updated where that is at stake', () => {
  const app = (...files) => Object.entries(appPlan(files, graph)).filter(([, value]) => value !== false && value !== '[]')
    .filter(([job, value]) => job !== 'keys' && (job !== 'distros' || value.includes('debian')))
    .map(([job, value]) => value === true || job === 'distros' ? job : `${job} ${JSON.parse(value).join('+')}`);
  const src = 'apps/legion-app/src-tauri';
  assert.deepEqual(app('docs/legion/files.md', 'crates/legion-link/tests/link.rs', 'apps/ui/test/browser.test.mjs', 'apps/ui/design/index.html', `${src}/deny.toml`), []);
  assert.deepEqual(app('crates/legion-tools/src/lib.rs', 'Cargo.lock'), ['rust']);
  assert.deepEqual(app('crates/legion-net/src/updates.rs'), ['rust', 'linux update']);
  assert.deepEqual(app('apps/ui/app.js'), ['rust']);
  const everywhere = ['rust', 'android', 'linux bundle', 'ios iphone', 'macos app', 'windows app'];
  assert.deepEqual(app('crates/legion-link/src/link.rs'), everywhere);
  assert.deepEqual(app(`${src}/src/content.rs`), everywhere);
  assert.deepEqual(app(`${src}/gen/android/app/build.gradle.kts`), ['rust', 'android', 'phone']);
  assert.deepEqual(app(`${src}/gen/apple/project.yml`), ['rust', 'ipa', 'ios iphone+ipad']);
  // The app's crates take their versions and features from the workspace.
  assert.deepEqual(app('Cargo.toml'), ['rust', 'android', 'linux bundle+update', 'ios iphone+ipad', 'macos bundle+update', 'windows bundle+update'].toSpliced(2, 0, 'phone', 'ipa').concat('distros'));
  assert.deepEqual(app(`${src}/tauri.windows.conf.json`), ['rust', 'windows bundle+update']);
  assert.deepEqual(app(`${src}/tauri.macos.conf.json`), ['rust', 'macos bundle+update']);
  assert.deepEqual(app('scripts/legion-app-distro-test.sh'), ['linux bundle+update', 'distros']);
  // Another version of a crate can ask for more than the app's own code does.
  assert.deepEqual(app(`${src}/Cargo.lock`), ['rust', 'android', 'phone', 'ipa', ...everywhere.slice(2), 'distros']);
  for (const file of ['crates/legion-update/src/trust.rs', `${src}/src/updater/desktop.rs`]) {
    assert.deepEqual(app(file), ['rust', 'android', 'linux bundle+update', 'ios iphone', 'macos app+update', 'windows app+update'], file);
  }
  const all = ['rust', 'android', 'phone', 'ipa', 'linux bundle+update', 'ios iphone+ipad', 'macos bundle+update', 'windows bundle+update', 'distros'];
  assert.deepEqual(app(`${APP}#plan`, ...[...workflowJobs(read(APP)).keys()].map(job => `${APP}#${job}`)), all);
  assert.deepEqual(app('scripts/ci-plan.mjs'), all, 'it may leave out what it should not');
  assert.deepEqual(app(`${APP}#windows-desktop`), ['windows bundle+update']);
  assert.deepEqual(app('scripts/ios-sim-check.sh'), ['ios iphone+ipad']);
  assert.deepEqual(app('scripts/check-rust-tests.mjs'), []);
});

test('main packs and updates the app for every change to it or to its node, and a run started by hand does everything', () => {
  const everything = appPlan(null, graph);
  assert.equal(everything.rust && everything.android, true);
  assert.deepEqual(JSON.parse(everything.macos), ['bundle+update'], 'one runner for each system');
  assert.deepEqual(appPlan(['rust-toolchain.toml'], graph).macos, everything.macos);
  assert.deepEqual([everything.ios, everything.ipa], ['["iphone","ipad"]', true]);
  // One device, and not the one the pull request tried, if it tried any. The package for a device
  // has the same program.
  for (const files of [['crates/legion-link/src/link.rs'], ['apps/ui/app.js'], ['crates/legion-doors/src/lib.rs'], ['apps/ui/app.js', 'crates/legion-link/src/link.rs']]) {
    const before = JSON.parse(appPlan(files, graph).ios);
    const ios = JSON.stringify(before.length ? ['ipad'] : ['iphone']);
    assert.deepEqual(appPlan(files, graph, { main: true }), { ...everything, ios, ipa: false }, files.join());
  }
  assert.deepEqual(['apps/ui/app.js', 'crates/legion-link/src/link.rs'].map(file => appPlan([file], graph).ios), ['[]', '["iphone"]']);
  for (const file of ['rust-toolchain.toml', 'apps/legion-app/src-tauri/gen/apple/project.yml', `${APP}#ios`, 'scripts/ios-sim-check.sh']) {
    assert.equal(appPlan([file], graph, { main: true }).ios, everything.ios, file);
  }
  for (const file of ['Cargo.toml', 'apps/legion-app/src-tauri/Cargo.lock', 'apps/legion-app/src-tauri/tauri.conf.json', `${APP}#ios-ipa`]) {
    assert.equal(appPlan([file], graph, { main: true }).ipa, true, file);
  }
  assert.equal(appPlan(['crates/legion-sync/src/engine.rs'], graph, { main: true }).macos, '[]', 'not part of the program yet');
  // Also for a preview, which people install, so the job that packs it must have done all of it.
  for (const system of ['linux', 'macos', 'windows']) assert.deepEqual(JSON.parse(everything[system]), ['bundle+update'], system);
  assert.deepEqual(JSON.parse(everything.ios), ['iphone', 'ipad']);
});

const HEAD = [['Cargo.lock', '1'], ['apps/ui/app.js', '2'], ['apps/legion-app/src-tauri/src/content.rs', '3'], ['apps/legion-app/src-tauri/tauri.conf.json', '4'],
  ['apps/legion-app/src-tauri/gen/apple/project.yml', '5'], ['apps/legion-app/src-tauri/gen/android/app/build.gradle.kts', '6'], ['crates/legion-net/src/lib.rs', '7'],
  ['crates/legion-sync/tests/simulator.rs', '8'], ['crates/legion-sync/src/engine.rs', '9'], ['docs/legion/files.md', '10'], ['install/legion.sh', '11']];
const ALL = HEAD.map(([file]) => file);
const now = (...changed) => HEAD.map(([file, blob]) => [file, changed.includes(file) ? `${blob} changed` : blob]);

test('a job that passed on an earlier push runs again only when a file that concerns it changed since', () => {
  const passed = new Set(Object.values(JSON.parse(plan(ALL, graph, { files: now(), passed: new Set() }, { system: 'Linux' }).keys)));
  assert.equal(passed.size, 4);
  const again = (...changed) => Object.entries(plan(ALL, graph, { files: now(...changed), passed }, { system: 'Linux' })).filter(([, value]) => value === true).map(([job]) => job);
  assert.deepEqual(again(), ['scripts'], 'it runs beside the Rust tests and has no record');
  assert.deepEqual(again('docs/legion/files.md'), ['scripts']);
  assert.deepEqual(again('apps/ui/app.js'), ['scripts', 'browser']);
  assert.deepEqual(again('crates/legion-sync/tests/simulator.rs'), ['clippy', 'scripts', 'features']);
  assert.deepEqual(again('crates/legion-net/src/lib.rs'), ['clippy', 'scripts', 'features', 'e2e', 'browser']);
  assert.deepEqual(again('install/legion.sh'), ['scripts', 'e2e']);
  assert.deepEqual(again('Cargo.lock'), ['clippy', 'scripts', 'features', 'e2e', 'browser']);
  const crates = (...changed) => plan(ALL, graph, { files: now(...changed), passed }, { system: 'Linux' }).alone;
  assert.equal(crates('apps/ui/app.js'), '');
  assert.match(crates('crates/legion-sync/tests/simulator.rs'), /legion-net/, 'all crates the pull request changes, not those of the last push');
  assert.equal(plan(ALL, graph, { files: now(), passed }, { system: 'macOS' }).e2e, true, 'what passed on Linux says nothing about macOS');
});

test('the jobs of the app are left out the same way, each with all of its parts', () => {
  const app = (passed, ...changed) => appPlan(ALL, graph, { files: now(...changed), passed });
  const first = app(new Set());
  const keys = JSON.parse(first.keys);
  assert.deepEqual(Object.keys(keys).sort(), ['android', 'ios', 'ipa', 'linux-bundle+update', 'macos-bundle+update', 'rust', 'windows-bundle+update']);
  // What a job leaves behind is named after each of its parts.
  const passed = new Set(Object.values(keys).flatMap(key => key.split('+')));
  assert.deepEqual([...passed].map(name => /^passed-app-(.*)-[0-9a-f]{40}$/.exec(name)[1]).sort(), Object.keys(appJobs(graph)).sort());
  for (const key of Object.values(keys)) assert.ok(key.length <= 512 && !key.includes(','), 'GitHub takes no other cache names');
  const again = (...changed) => Object.entries(app(passed, ...changed)).filter(([job, value]) => !['keys', 'distros', 'phone'].includes(job) && value !== false && value !== '[]')
    .map(([job, value]) => value === true ? job : `${job} ${JSON.parse(value).join(' ')}`);
  assert.deepEqual(again(), []);
  assert.deepEqual(again('docs/legion/files.md', 'crates/legion-sync/tests/simulator.rs'), []);
  assert.deepEqual(again('apps/ui/app.js'), ['rust']);
  const src = 'apps/legion-app/src-tauri';
  assert.deepEqual(again(`${src}/gen/apple/project.yml`), ['rust', 'ipa', 'ios iphone ipad']);
  assert.deepEqual(again(`${src}/gen/android/app/build.gradle.kts`), ['rust', 'android'], 'also where only the build for phones asks for it');
  assert.deepEqual(again(`${src}/src/content.rs`), ['rust', 'android', 'linux bundle', 'ios iphone', 'macos app', 'windows app'], 'the package, its update and the second device passed already');
  // One that failed left nothing behind.
  passed.delete([...passed].find(name => name.startsWith('passed-app-linux-update-')));
  assert.deepEqual(again(), ['linux update']);
});

test('a workflow with a list of paths goes by that list', () => {
  const workflow = "on:\n  push:\n    paths:\n      - docs/**\n  pull_request:\n    paths:\n      - Cargo.lock\n      - scripts/**\n      - .github/workflows/**\n      - crates/**\n      # Not in the program.\n      - '!crates/*/tests/**'\n      - install/**\n  workflow_dispatch:\n";
  const uses = (file, job) => each => each === `${file}#${job}` || each === 'scripts/two.sh';
  const files = [...now(), ...['two.yml#windows', 'two.yml#linux', 'three.yml#windows'].map(each => [`.github/workflows/${each}`, '12']), ['scripts/two.sh', '13'], ['scripts/three.sh', '14']];
  const jobs = (passed, ...changed) => listedPlan('two', workflow, { cmd: 'windows', powershell: 'windows' }, { files: files.map(([file, blob]) => [file, changed.includes(file) ? `${blob} changed` : blob]), passed: new Set(passed) }, { uses });
  const { cmd, powershell } = JSON.parse(jobs([]).keys);
  assert.notEqual(cmd, powershell);
  assert.equal(jobs([]).jobs, '["cmd","powershell"]');
  assert.equal(jobs([cmd]).jobs, '["powershell"]');
  const others = ['.github/workflows/two.yml#linux', '.github/workflows/three.yml#windows', 'scripts/three.sh'];
  assert.equal(jobs([cmd, powershell], 'apps/ui/app.js', 'docs/legion/files.md', 'crates/legion-sync/tests/simulator.rs', ...others).jobs, '[]');
  for (const file of ['Cargo.lock', 'crates/legion-net/src/lib.rs', 'install/legion.sh', '.github/workflows/two.yml#windows', 'scripts/two.sh']) assert.equal(jobs([cmd, powershell], file).jobs, '["cmd","powershell"]', file);
  assert.deepEqual(listedPlan('two', workflow, { cmd: 'windows' }, undefined, { uses }), { jobs: '["cmd"]', keys: '{}' }, 'outside a pull request');
});

test('only a pull request asks what passed before, and only for itself', (t) => {
  assert.deepEqual(passedBefore('.', { GITHUB_EVENT_NAME: 'push' }, () => assert.fail('asked')), { files: null, passed: new Set() });
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'legion-ci-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const from = (repo) => {
    const file = path.join(dir, 'event.json');
    fs.writeFileSync(file, JSON.stringify({ pull_request: { head: { repo } } }));
    return { GITHUB_EVENT_NAME: 'pull_request', GITHUB_REPOSITORY: 'owner/name', GITHUB_REF: 'refs/pull/7/merge', GITHUB_EVENT_PATH: file };
  };
  const env = from({ full_name: 'owner/name' });
  const tree = ['100644 blob abc\tCargo.lock', '100755 blob def\ta file', ''].join('\0');
  const answer = ask => (command, args) => command === 'git' ? tree : ask(args[1]);
  const before = passedBefore('.', env, answer(query => {
    assert.match(query, /^repos\/owner\/name\/actions\/caches\?key=passed-&ref=refs\/pull\/7\/merge&/);
    return 'passed-one-1\npassed-two-2+passed-three-3\n';
  }));
  assert.deepEqual(before, { files: [['Cargo.lock', '100644 blob abc'], ['a file', '100755 blob def']], passed: new Set(['passed-one-1', 'passed-two-2', 'passed-three-3']) });
  const refused = passedBefore('.', env, answer(() => { throw new Error('HTTP 403'); }));
  assert.equal(refused.passed.size, 0, 'without an answer everything runs');
  assert.equal(refused.files.length, 2);
  for (const repo of [{ full_name: 'fork/name' }, null]) {
    const fork = passedBefore('.', from(repo), answer(() => assert.fail('a fork could have written the answer itself')));
    assert.deepEqual([fork.passed.size, fork.files.length], [0, 2]);
  }
});

test('of every job it says why it runs or not', () => {
  const heard = run => {
    const said = {};
    run({ tell: (job, runs, why) => (said[job] = `${runs} ${why}`) });
    return said;
  };
  const before = { files: now(), passed: new Set() };
  before.passed.add(JSON.parse(plan(ALL, graph, before).keys).clippy);
  const checks = heard(options => plan(['crates/legion-sync/src/engine.rs'], graph, before, options));
  assert.deepEqual(checks, {
    'each crate alone': 'true for legion-sync', clippy: 'false passed on an earlier push with the same files', scripts: 'false nothing that concerns it changed', features: 'false nothing that concerns it changed',
    e2e: 'false nothing that concerns it changed', browser: 'false nothing that concerns it changed',
  });
  const app = heard(options => appPlan(['crates/legion-link/src/link.rs'], graph, options));
  assert.deepEqual(Object.keys(app), Object.keys(appJobs(graph)));
  assert.equal(app.android, 'true for crates/legion-link/src/link.rs');
  assert.match(app['windows-bundle'], /^false main runs it after the merge/);
  assert.match(app['ios-ipad'], /^false main runs it after the merge/);
  assert.match(app.ipa, /^false the weekly run does it/);
  assert.match(heard(options => appPlan(['crates/legion-link/src/link.rs'], graph, { main: true, ...options }))['ios-iphone'], /^false the weekly run does it/);
  assert.match(heard(options => appPlan(['docs/legion/files.md'], graph, options))['windows-bundle'], /^false nothing/);
  assert.ok(Object.values(heard(options => appPlan(null, graph, options))).every(each => each === 'true everything runs'));
  const all = appPlan(ALL, graph, { files: now(), passed: new Set() });
  const passed = new Set(JSON.parse(all.keys).ios.split('+'));
  const again = heard(options => appPlan(ALL, graph, { files: now(), passed, ...options }));
  for (const job of ['ios-iphone', 'ios-ipad']) assert.match(again[job], /^false passed on an earlier push/);
  assert.match(again.ipa, /^true/);
});
