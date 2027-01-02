import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { appPlan, builtFrom, crateGraph, listedPlan, plan } from '../scripts/ci-plan.mjs';

// What CI does cannot run here, but what it is told to do can be read. These hold the workflow to
// the rules its comments state, so a change that breaks one fails on the desk and not in the run.
const repository = path.resolve(import.meta.dirname, '..');
// A Windows checkout may give the workflow CRLF line endings; every rule below is read per line.
const read = (file) => fs.readFileSync(path.join(repository, file), 'utf8').replaceAll('\r\n', '\n');
const workflows = fs.readdirSync(path.join(repository, '.github', 'workflows')).filter(name => /\.ya?ml$/.test(name)).map(name => `.github/workflows/${name}`);
const actions = fs.globSync('.github/actions/*/action.yml', { cwd: repository });
const checks = read('.github/workflows/checks.yml');
const rustAction = read('.github/actions/rust/action.yml');

// The jobs of a workflow by id, each as its lines, read by indentation: a job is a key two spaces
// in under `jobs:`, and every line after it that is indented further, or blank, is the job's.
function jobs(text) {
  const lines = text.split('\n');
  const found = new Map();
  let current = null;
  for (const line of lines.slice(lines.indexOf('jobs:') + 1)) {
    const key = /^ {2}([A-Za-z0-9_-]+):\s*$/.exec(line);
    if (key) found.set(current = key[1], []);
    else if (/^\S/.test(line)) break;
    else if (current && !/^\s*#/.test(line)) found.get(current).push(line);
  }
  return found;
}
const all = jobs(checks);
const job = (id) => {
  assert.ok(all.has(id), `checks.yml has no job ${id}`);
  return all.get(id).join('\n');
};

test('every action is pinned to the full commit of the release named beside it', () => {
  const pins = new Map();
  for (const file of [...workflows, ...actions]) {
    for (const line of read(file).split('\n').filter(each => /^\s*-?\s*uses:/.test(each))) {
      // One of our own comes with the checkout.
      const own = /uses: \.\/(\.github\/actions\/[\w-]+)$/.exec(line)?.[1];
      if (own) {
        assert.ok(fs.existsSync(path.join(repository, own, 'action.yml')), `${file}: ${own} does not exist`);
        continue;
      }
      const pin = /^\s*-?\s*uses: ([\w.-]+\/[\w.-]+(?:\/[\w.-]+)*)@([0-9a-f]{40}) # (v\d+\.\d+\.\d+)$/.exec(line);
      assert.ok(pin, `${file}: ${line.trim()} is not pinned to a commit with its version beside it`);
      // An action of one repository at two commits is a pin that was only half updated.
      const repo = pin[1].split('/').slice(0, 2).join('/');
      const seen = pins.get(repo) ?? `${pin[2]} ${pin[3]}`;
      assert.equal(`${pin[2]} ${pin[3]}`, seen, `${repo} is pinned to two different commits`);
      pins.set(repo, seen);
    }
  }
  assert.ok(pins.size >= 6, [...pins.keys()].join(', '));
});

test('every job has a time limit, and every checkout leaves no credentials behind', () => {
  assert.ok(all.size >= 6, [...all.keys()].join(', '));
  for (const [id, lines] of all) {
    assert.ok(lines.some(line => /^ {4}timeout-minutes: \d+$/.test(line)), `${id} has no timeout-minutes`);
    lines.forEach((line, at) => {
      if (/uses: actions\/checkout@/.test(line)) assert.match(lines.slice(at + 1, at + 3).join('\n'), /persist-credentials: false/, `${id} keeps the checkout's token`);
    });
  }
});

test('a newer push cancels the older run of a pull request, and a push to main is never cancelled', () => {
  const concurrency = /^concurrency:\n((?: {2}.*\n)+)/m.exec(checks)?.[1] ?? '';
  // A run of main in a group of its own, which nothing else joins to cancel it or keep it waiting.
  assert.match(concurrency, /group: checks-\$\{\{ github\.event_name == 'pull_request' && github\.ref \|\| github\.run_id \}\}/);
  assert.match(concurrency, /cancel-in-progress: \$\{\{ github\.event_name == 'pull_request' \}\}/);
});

test('scripts, formatting, lints and Rust tests run on every system, and UI browser tests on Linux', () => {
  assert.match(job('lint'), /bash scripts\/check\.sh scripts/);
  const rust = job('rust');
  assert.match(rust, /os: \[ubuntu-latest, macos-latest, windows-latest\]\n/);
  // Only a pull request that touches nothing they read leaves the scripts out on macOS and Windows.
  assert.ok(rust.includes("run: bash scripts/check.sh rust-tests ${{ runner.os != 'Linux' && steps.plan.outputs.scripts == 'true' && '--scripts' || '' }}\n"));
  const check = read('scripts/check.sh');
  assert.match(check, /cargo fmt --all --check/);
  // One runner lints what all three systems compile, for the targets that ship.
  assert.match(job('lint'), /if: \$\{\{ !cancelled\(\) && env\.LINT_RUST == 'true' \}\}\n +run: bash scripts\/check\.sh clippy$/m);
  const script = read('scripts/check-clippy.sh');
  const targets = what => new RegExp(`^  lint ${what} ([\\w -]+)$`, 'm').exec(script)[1].split(' ');
  const tested = targets("'--workspace --all-targets --features legion-cli/relay'");
  assert.deepEqual(tested, ['x86_64-unknown-linux-gnu', 'aarch64-apple-darwin', 'x86_64-pc-windows-msvc']);
  // Together with the program without debug assertions, for what no runner here compiles by itself.
  const shipped = targets('"\\$release"');
  assert.ok(script.includes(`  release='--package legion-cli'
  for crate in crates/*/; do
    release+=" --config profile.dev.package.$(basename "$crate").debug-assertions=false"
  done
`));
  const released = [...read('.github/workflows/legion-release.yml').matchAll(/- target: (\S+)/g)].map(match => match[1]);
  assert.deepEqual(released.filter(target => !shipped.includes(target)).sort(), ['aarch64-apple-darwin', 'x86_64-unknown-linux-musl']);
  // And what the phone apps take from this workspace, with the features they take it with.
  const phones = targets("'--package legion-link --package legion-content --package legion-update --package legion-wire --package legion-mesh --package legion-os --lib --features legion-link/ssh,legion-link/mesh'");
  assert.deepEqual(phones, ['aarch64-apple-ios', 'aarch64-linux-android']);
  const installed = /rustup target add (.+)\n/.exec(job('lint'))[1].split(' ');
  assert.deepEqual([...new Set([...tested, ...shipped, ...phones])].filter(target => !installed.includes(target)), []);
  assert.match(check, /beside=\(--clippy\)\n +if \[\[ "\$component" == all \]\]; then beside\+=\(--scripts\); fi\n +node scripts\/check-rust-tests\.mjs "\$\{beside\[@\]\}" --workspace/);
  assert.match(check, /node scripts\/legion-tools-doc\.mjs --bin target\/debug\/legion --check/);

  assert.match(job('ui-browser'), /node --test apps\/ui\/test\/browser-ci\.mjs/);
  assert.match(read('apps/ui/test/browser-ci.mjs'), /await import\('\.\/browser\.test\.mjs'\)/);
});

test('main builds from nothing and tests everything, and pull requests start from what it left', () => {
  // Not for a fork, whose earlier push could have left behind anything.
  const own = "github.event_name == 'pull_request' && github.event.pull_request.head.repo.full_name == github.repository";
  const event = `\${{ ${own} && 'pull' || github.event_name == 'push' && 'main' || '' }}`;
  const steps = (text, indent) => text.split(new RegExp(`^ {${indent}}- `, 'm'));
  const step = (text) => steps(rustAction, 4).find(each => each.includes(text)) ?? '';
  // Main must never start from an earlier run: it is what vouches for all that pull requests leave out.
  assert.ok(step('path: target/debug/build/legion-*/').includes(`if: ${own}\n`));
  assert.match(step('ci-snapshot.mjs restore'), /^id: snapshot\n +if: github\.event_name == 'pull_request'\n/);
  assert.match(step('id: deps'), /restore-keys: \$\{\{ github\.event_name == 'pull_request' && format\(/);
  const rust = job('rust');
  const restored = steps(rustAction, 4).filter(each => each.includes('target/passed/'));
  assert.deepEqual(restored.map(each => /path: target\/passed\/(\w+)\.json\n/.exec(each)[1]), ['main', 'pull']);
  for (const each of restored) assert.match(each, /if: env\.LEGION_TEST_RECORD == 'pull'\n/);
  // Each job that writes a record keeps it whatever happens, under a name the action looks for.
  for (const [id, lines] of all) {
    const text = lines.join('\n');
    if (!text.includes('LEGION_TEST_RECORD')) continue;
    assert.ok(text.includes(`LEGION_TEST_RECORD: ${event}\n`), id);
    const record = steps(text, 6).find(each => each.includes('path: target/passed/'));
    assert.match(record, /if: \$\{\{ always\(\) && env\.LEGION_TEST_RECORD != '' \}\}\n/, id);
    const [, key] = /key: (.+)$/m.exec(record);
    for (const name of ['main', 'pull']) {
      assert.ok(restored.some(each => each.includes(`key: ${key.replace('${{ env.LEGION_TEST_RECORD }}', name)}\n`)), `${id}: ${name}`);
    }
  }
  assert.ok(rust.includes(`LEGION_TEST_RECORD: ${event}\n`));
  // The snapshot of a build that broke off would leave more to compile for everyone after it.
  const save = steps(rust, 6).find(each => each.includes('ci-snapshot.mjs save'));
  const built = /if: \$\{\{ !cancelled\(\) && steps\.program\.outcome == 'success' && steps\.tests\.outputs\.built == 'true' && /;
  assert.match(save, built);
  assert.match(save, /&& \(github\.event_name == 'push' \|\| \(steps\.restored\.outputs\.workspace-stale == 'true' && github\.event\.pull_request\.head\.repo\.full_name == github\.repository\)\) \}\}\n/);
  assert.match(steps(rust, 6).find(each => each.includes('ci-node.sh')), /steps\.restored\.outputs\.workspace-stale == 'true'/);
  // The third-party crates survive a failed test, but only a complete set may take their key.
  const deps = steps(rust, 6).find(each => each.includes('key: ${{ steps.restored.outputs.deps-key }}'));
  assert.match(deps, /if: \$\{\{ !cancelled\(\) && steps\.keep\.outputs\.crates == 'true' && steps\.restored\.outputs\.deps-exact != 'true' \}\}\n/);
  // The snapshot fits only a build with the same revision, and with the settings the action makes.
  const revision = /^ {2}LEGION_BUILD_REV: ([0-9a-f]{12})$/m.exec(checks)[1];
  const node = read('scripts/ci-node.sh');
  assert.ok(node.includes(`\nLEGION_BUILD_REV=${revision} CARGO_INCREMENTAL=0 cargo \${LEGION_CARGO_CONFIG:+--config "$LEGION_CARGO_CONFIG"} build --locked --bin legion\n`));
  // The tests' own program only records what it should do to the machine, so no other job may get it.
  assert.doesNotMatch(node, /cargo test/);
  assert.ok(rust.indexOf('ci-node.sh') < rust.indexOf('actions/cache/save@'));
  assert.match(rustAction, /CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 LEGION_CARGO_CONFIG=\.github\/actions\/rust\/throwaway\.toml /);
  // Whoever only needs the program builds it that way too, rather than most of the workspace again.
  for (const file of workflows.filter(each => /\/(checks|legion-app|legion-e2e)\.yml$/.test(each))) {
    assert.doesNotMatch(read(file), /cargo build --locked --bin legion/, file);
  }
  const old = job('old-caches');
  // Main's and a pull request's own, and never those of another branch.
  assert.match(old, /\?ref=\$GITHUB_REF&/);
});

test('a closed pull request takes its own caches with it and never those of main', { skip: process.platform === 'win32' && 'the job runs on Linux' }, t => {
  const drop = read('.github/workflows/drop-caches.yml');
  assert.match(drop, /^ {4}types: \[closed\]$/m);
  const script = drop.slice(drop.indexOf('run: |\n') + 'run: |\n'.length);
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'legion-drop-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  // Lists the files of a directory named after the ref, and removes the one it is to delete.
  fs.writeFileSync(path.join(dir, 'gh'), `#!/bin/bash
case "$*" in
  "api -X GET repos/owner/name/actions/caches -f ref="*) cd "$CACHES/\${6#ref=}" 2>/dev/null && ls || true ;;
  "api -X DELETE repos/owner/name/actions/caches/"*) find "$CACHES" -type f -name "\${4##*/}" -delete ;;
  *) exit 1 ;;
esac
`, { mode: 0o755 });
  const left = head => {
    const caches = fs.mkdtempSync(path.join(dir, 'caches-'));
    ['refs/heads/main', 'refs/pull/7/merge', 'refs/pull/7/merge', 'refs/pull/70/merge', 'refs/heads/some/fix'].forEach((ref, id) => {
      fs.mkdirSync(path.join(caches, ref), { recursive: true });
      fs.writeFileSync(path.join(caches, ref, `${id}`), '');
    });
    // As GitHub fills them in for a pull request that was merged.
    const event = { 'github.token': 'none', 'github.event.number': 7, 'github.head_ref': head, 'github.event.repository.default_branch': 'main' };
    const set = [...drop.matchAll(/^ {10}([A-Z_]+): (.*)$/gm)].map(([, name, value]) => [name, value.replace(/\$\{\{ (\S+) \}\}/g, (_, asked) => event[asked])]);
    const { status, stderr } = spawnSync('bash', ['-c', script], { encoding: 'utf8', timeout: 30_000,
      env: { ...process.env, ...Object.fromEntries(set), PATH: `${dir}:${process.env.PATH}`, CACHES: caches, GITHUB_REPOSITORY: 'owner/name', GITHUB_REF: 'refs/heads/main' } });
    assert.equal(status, 0, stderr);
    return fs.readdirSync(caches, { recursive: true, withFileTypes: true }).filter(file => file.isFile()).map(file => file.name).sort().join(' ');
  };
  assert.equal(left('some/fix'), '0 3');
  assert.equal(left('main'), '0 3 4', 'a pull request from main into another branch');
});

test('every job that keeps what it compiled packs it at half the size', () => {
  // All branches share 10 GB, and one set of these caches took 6.5 of them.
  assert.match(rustAction, /run: sh scripts\/ci-zstd\.sh\n/);
  let seen = 0;
  for (const file of workflows) {
    for (const [id, lines] of jobs(read(file))) {
      const text = lines.join('\n');
      const save = text.search(/uses: actions\/cache(?:\/save)?@/);
      if (save < 0 || !/\/build\/|path: \*(?:debug|release)_path|path: \*(?:android|mobile)_deps/.test(text)) continue;
      const packs = text.search(/^ +sh scripts\/ci-zstd\.sh$|uses: \.\/\.github\/actions\/rust$|^ {6}- \*rust_workspace$/m);
      assert.ok(packs >= 0 && packs < save, `${file}: ${id}`);
      seen++;
    }
  }
  assert.ok(seen >= 10, `${seen}`);
});

test('no cache of third-party crates carries our own', () => {
  // The cache action packs a directory it is given whole and passes over what a `!` leaves out
  // below it. Our crates would come back as new as the lockfile, and Cargo would test old code.
  for (const file of [...workflows, ...actions]) {
    const lines = read(file).split('\n').map(line => line.trim());
    assert.deepEqual(lines.filter(line => /target\/.*\bbuild\/(\*\*)?$/.test(line) && !/legion-|\s/.test(line)), [], file);
    const kept = lines.filter(line => /^[^!\s]*target\/\S*\/build\/\*$/.test(line));
    const left = lines.filter(line => /^!\S*target\/\S*\/build\/legion-\*$/.test(line));
    // One `**` may stand for several, as it does for the systems of the mobile apps.
    if (!left.some(line => line.includes('**'))) assert.equal(left.length, kept.length, file);
  }
});

test('a pull request tries two nodes over real ssh on every system', () => {
  const e2e = read('.github/workflows/legion-e2e.yml');
  const own = jobs(e2e);
  // Every step reads the profile, also those outside the job that builds.
  assert.match(e2e, /^env:\n(?: {2}#.*\n)* {2}E2E_PROFILE: \$\{\{ github\.event_name == 'pull_request' && 'debug' \|\| /m);
  assert.match(own.get('plan').join('\n'), /ci-plan\.mjs legion-e2e cmd=windows-e2e powershell=windows-e2e /);
  assert.match(own.get('windows-e2e').join('\n'), /os: \[windows-latest\]\n +shell: \$\{\{ fromJSON\(needs\.plan\.outputs\.jobs\) \}\}\n/);
  assert.match(own.get('e2e').join('\n'), /if: github\.event_name != 'pull_request'\n/);
  // Linux and macOS do it in the Rust job, beside the tests and with the program as it ships.
  const rust = job('rust');
  const scenario = rust.split(/^ {6}- /m).find(step => step.includes('scripts/legion-e2e-unix.sh'));
  assert.match(scenario, /runner\.os != 'Windows' && github\.event_name == 'pull_request' && steps\.plan\.outputs\.e2e == 'true'/);
  assert.match(scenario, /cp target\/debug\/legion target\/shipped\/legion\n +bash scripts\/ci-beside\.sh start e2e bash scripts\/legion-e2e-unix\.sh target\/shipped\/legion --real-power\n/);
  assert.match(rust, /id: e2e\n +if: \$\{\{ !cancelled\(\) && steps\.started\.outcome == 'success' \}\}\n +run: bash scripts\/ci-beside\.sh wait e2e\n/);
  // The program beside the tests only pretends to restart the machine, and replaces the one that
  // ships, so that one is built and copied first.
  const order = ['ci-node.sh', 'ci-beside.sh start e2e', 'check.sh rust-tests', 'ci-beside.sh wait e2e'].map(each => rust.indexOf(each));
  assert.deepEqual(order, [...order].sort((a, b) => a - b));
});

test('every job a plan can leave out says so when it passed, by the name the plan gives it', () => {
  const graph = crateGraph(repository);
  const files = [['Cargo.lock', '1']];
  const before = { files, passed: new Set() };
  const planned = {
    checks: plan(null, graph, before),
    'legion-app': appPlan(['rust-toolchain.toml'], graph, before),
    ...Object.fromEntries(['legion-e2e', 'legion-packages'].map(name => {
      const workflow = read(`.github/workflows/${name}.yml`);
      const own = new RegExp(`ci-plan\\.mjs ${name} (.*) \\|`).exec(workflow)[1].split(' ').map(each => each.split('='));
      return [name, listedPlan(name, workflow, Object.fromEntries(own), before)];
    })),
  };
  const everywhere = new Set();
  for (const [name, { keys }] of Object.entries(planned)) {
    const names = Object.keys(JSON.parse(keys));
    const text = read(`.github/workflows/${name}.yml`);
    const used = [...text.matchAll(/fromJSON\((?:needs|steps)\.[\w-]+\.outputs\.keys\)(?:\.([\w-]+)|\[format\('([\w-]+)\{0\}', matrix\.phase\)\]|\[(matrix\.shell)\])/g)]
      .flatMap(([, exact, prefix, shell]) => exact ?? names.filter(each => shell || each.startsWith(prefix)));
    assert.deepEqual(used.sort(), names.sort(), name);
    for (const key of Object.values(JSON.parse(keys))) assert.ok(!everywhere.has(key) && everywhere.add(key), `${key} names two jobs`);
    for (const [id, lines] of jobs(text)) {
      const own = lines.join('\n');
      // Behind the pipe a planner that fails would leave everything out, unless the shell is told to look.
      for (const step of own.split(/^      - /m)) if (step.includes('ci-plan.mjs') && step.includes('| tee')) assert.match(step, /\n {8}shell: bash\n/, `${name}: ${id}`);
      if (own.includes('scripts/ci-plan.mjs')) assert.match(own, /actions: read\n[^]*GH_TOKEN: \$\{\{ github\.token \}\}\n/, `${name}: ${id}`);
      // Nothing may come after it that could still fail. The Rust job says it of a step of its own.
      if (own.includes('./.github/actions/passed') && id !== 'rust') assert.match(own, /uses: \.\/\.github\/actions\/passed\n +with:\n +key: .*\n*$/, `${name}: ${id}`);
    }
  }
  assert.match(job('rust'), /if: \$\{\{ !cancelled\(\) && steps\.e2e\.outcome == 'success' \}\}\n +with:\n +key: \$\{\{ fromJSON\(steps\.plan\.outputs\.keys\)\.e2e \}\}/);
});

test('a cache of compiled crates is named after what sets how they are built', () => {
  // Cargo builds them all again when that changes, and a cache whose name still fits is not saved
  // again: every later run would restore crates it cannot use.
  let seen = 0;
  for (const file of workflows) {
    for (const [id, lines] of jobs(read(file))) {
      const text = lines.join('\n');
      const settings = [];
      if (/uses: \.\/\.github\/actions\/rust$|^ {6}- \*rust_workspace$/m.test(text)) settings.push('.github/actions/rust/action.yml');
      for (const key of lines.filter(line => /^\s+key: .*hashFiles\(.*Cargo\.lock'/.test(line) && !/registry/.test(line))) {
        const own = text.includes('scripts/ci-throwaway.sh') && !/key: app-debug-/.test(key) ? [...settings, 'scripts/ci-throwaway.sh'] : settings;
        for (const each of own) assert.ok(key.includes(`'${each}'`), `${file}: ${id} does not name ${each} in ${key.trim()}`);
        seen += own.length;
      }
    }
  }
  assert.ok(seen >= 9, `${seen}`);
});

test('no program that people install is built the way the throwaway ones are', () => {
  const settings = read('.github/actions/rust/throwaway.toml');
  assert.match(settings, /^\[env\]\nSOURCE_DATE_EPOCH = "\d+"$/m);
  assert.match(settings, /^\[target\.x86_64-pc-windows-msvc\]\nlinker = "rust-lld\.exe"$/m);
  // The app workflow uses the action too, and packs previews for people. So nothing reaches a whole
  // job, and the settings only the two scripts that build what CI itself runs.
  assert.doesNotMatch(rustAction, /RUSTFLAGS|_LINKER|SOURCE_DATE_EPOCH/);
  const tracked = spawnSync('git', ['grep', '-lE', 'throwaway\\.toml|LEGION_CARGO_CONFIG'], { cwd: repository, encoding: 'utf8' }).stdout.trim().split('\n');
  assert.deepEqual(tracked.filter(file => !file.startsWith('tests/')).sort(),
    ['.github/actions/rust/action.yml', 'scripts/check-rust-tests.mjs', 'scripts/ci-node.sh']);
  assert.match(read('scripts/ci-node.sh'), /target\/debug\/legion[^]*--bin legion\n/);
  assert.doesNotMatch(read('scripts/ci-node.sh'), /--release/);
  assert.doesNotMatch(read('scripts/check-rust-tests.mjs'), /'build'/);
});

test('a pull request that changes a dependency links the static package', () => {
  const paths = /^ {2}pull_request:\n {4}paths:\n((?: {6}.*\n)+)/m.exec(read('.github/workflows/legion-packages.yml'))[1];
  const listed = [...paths.matchAll(/^ {6}- (\S+)$/gm)].map(match => match[1]);
  // Nothing else links it with musl, and a crate with C code of its own can compile and still not do that.
  for (const file of ['Cargo.toml', 'Cargo.lock', 'crates/legion-core/Cargo.toml']) assert.ok(listed.some(each => path.matchesGlob(file, each)), file);
});

test('the e2e scenario runs for every crate the program is built from', () => {
  const paths = /^ {2}pull_request:\n {4}paths:\n((?: {6}.*\n)+)/m.exec(read('.github/workflows/legion-e2e.yml'))[1];
  const crates = [...paths.matchAll(/- crates\/([\w-]+)\/\*\*/g)].map(match => match[1]);
  // The testkit is only ever part of a test.
  assert.deepEqual(crates, [...builtFrom(crateGraph(repository), ['legion-cli'])].filter(name => name !== 'legion-testkit').sort());
});

test('the jobs a pull request may leave out are the ones the plan names, and they outlive a failure elsewhere', () => {
  const planner = job('private-data');
  assert.ok(planner.indexOf('ci-plan.mjs') < planner.indexOf('check-private-data.mjs'), 'the plan is settled before the check can fail');
  assert.match(planner, /fetch-depth: 2/);
  const expected = {
    'rust-variants': ['features', 'alone'], 'ui-browser': ['browser'],
  };
  for (const [id, outputs] of Object.entries(expected)) {
    const gate = /^ {4}if: (.+)$/m.exec(job(id))[1];
    assert.match(gate, /^\$\{\{ !cancelled\(\) && /);
    assert.deepEqual([...gate.matchAll(/needs\.private-data\.outputs\.(\w+)/g)].map(match => match[1]), outputs, id);
    for (const output of outputs) assert.ok(planner.includes(`${output}: \${{ steps.plan.outputs.${output} }}`));
  }
  assert.match(job('rust-variants'), /check-rust-tests\.mjs --clippy -p legion-net -p legion-cli --features move-between-places/);
  assert.match(job('rust-variants'), /for crate in \$CRATES; do cargo check -p "\$crate" --all-targets --locked; done/);
  assert.doesNotMatch(job('rust'), /ci-throwaway|CARGO_PROFILE_RELEASE/);
});

test('the sealed-session interop test runs on Linux against a pinned pre-sealed legion, never skipped', () => {
  const rust = job('rust');
  assert.ok(rust.includes("LEGION_REQUIRE_REAL_BINARY: ${{ matrix.os == 'ubuntu-latest' && '1' || '' }}"));
  const build = /- name: Build a pre-sealed legion for the interop tests\n((?: {8}.*\n)+)/.exec(`${rust}\n`)?.[1] ?? '';
  // Main has sealed sessions itself, so the older peer must be a fixed commit from before them.
  assert.match(rust, /INTEROP_BASE: [0-9a-f]{40}\n/);
  assert.match(rust, /key: legion-pre-sealed-\$\{\{ env\.INTEROP_BASE \}\}/);
  assert.match(build, /if: \$\{\{ runner\.os == 'Linux' && steps\.older\.outputs\.cache-hit != 'true' \}\}/);
  assert.match(build, /git fetch --no-tags --depth=1 origin "\$INTEROP_BASE"/);
  assert.match(build, /git archive FETCH_HEAD/);
  assert.match(build, /-p legion-cli --bin legion --locked/);
  const link = /- name: Check legion-link with all features\n((?: {8}.*\n)+)/.exec(`${rust}\n`)?.[1] ?? '';
  assert.match(link, /if: runner\.os == 'Linux'\n/);
  assert.match(link, /LEGION_BIN: .*\/target\/debug\/legion\n/);
  assert.match(link, /LEGION_MAIN_BIN: .*\/target\/legion-pre-sealed\n/);
  assert.match(link, /node scripts\/check-rust-tests\.mjs --clippy -p legion-link --all-features/);
  assert.ok(rust.indexOf('bash scripts/check.sh rust') < rust.indexOf('Check legion-link with all features'), 'it starts the program built there');
});

test('the shipped program holds neither the in-process SSH client nor the test switch', () => {
  assert.match(job('rust'), /cargo tree -p legion-cli -e normal,build,features --locked[\s\S]*for unwanted in 'legion-link feature "ssh"' 'feature "testing"'/);
});

test('only private-data reads a repository secret in checks.yml', () => {
  // The release keys never reach CI; the one secret the workflow reads is the private terms list,
  // and only the job that looks for them.
  for (const [id, lines] of all) {
    if (id !== 'private-data') assert.doesNotMatch(lines.join('\n'), /secrets\./, `${id} reads a secret`);
  }
  assert.deepEqual([...checks.matchAll(/secrets\.([A-Z_]+)/g)].map(match => match[1]), ['LEGION_PRIVATE_TERMS']);
  assert.match(job('private-data'), /run: node scripts\/check-private-data\.mjs\n\s+env:\n\s+LEGION_PRIVATE_TERMS: \$\{\{ secrets\.LEGION_PRIVATE_TERMS \}\}/);
});

test('every shell script goes through ShellCheck, and every PowerShell script through a pinned PSScriptAnalyzer', () => {
  assert.match(job('lint'), /git ls-files -z -- '\*\.sh' \| xargs -0 shellcheck -S warning/);
  const powershell = job('lint');
  const versions = [...powershell.matchAll(/PSScriptAnalyzer -RequiredVersion (\S+)/g)].map(match => match[1]);
  assert.equal(versions.length, 2, 'installed and imported at a version named both times');
  assert.equal(versions[0], versions[1]);
  assert.match(versions[0], /^\d+\.\d+\.\d+$/);
  assert.match(powershell, /\.\/scripts\/check-powershell\.ps1/);
  assert.ok(fs.existsSync(path.join(repository, 'scripts', 'check-powershell.ps1')));
});

test('Dependabot proposes weekly updates for the actions, Cargo and the UI browser test driver', () => {
  const dependabot = read('.github/dependabot.yml');
  const ecosystems = dependabot.split(/\n(?= {2}- package-ecosystem:)/).slice(1);
  const of = (name) => ecosystems.find(block => block.startsWith(`  - package-ecosystem: ${name}\n`)) ?? '';
  assert.match(of('github-actions'), /directory: \/\n/);
  assert.match(of('cargo'), /directory: \/\n/);
  assert.match(of('npm'), /directory: \/apps\/ui\/test\n/);
  for (const block of ecosystems) assert.match(block, /schedule:\n\s+interval: weekly/);
});

test('legion-app.yml covers every platform with timeouts, credential-free checkouts, and no secrets', () => {
  const appWorkflow = read('.github/workflows/legion-app.yml');
  const appJobs = jobs(appWorkflow);
  for (const id of ['rust-check', 'android', 'linux-desktop', 'ios', 'ios-ipa', 'macos-desktop', 'windows-desktop']) {
    assert.ok(appJobs.has(id), `legion-app.yml has no job ${id}`);
  }
  for (const [id, lines] of appJobs) {
    assert.ok(lines.some(line => /^ {4}timeout-minutes: \d+$/.test(line)), `legion-app.yml:${id} has no timeout-minutes`);
    lines.forEach((line, at) => {
      if (/uses: actions\/checkout@/.test(line)) {
        assert.match(lines.slice(at + 1, at + 3).join('\n'), /persist-credentials: false/, `legion-app.yml:${id} keeps the checkout's token`);
      }
    });
    assert.doesNotMatch(lines.join('\n'), /secrets\./, `legion-app.yml:${id} reads a secret`);
  }
  assert.match(appWorkflow, /cancel-in-progress: \$\{\{ github\.event_name == 'pull_request' \|\| \(github\.event_name == 'push' && github\.ref != 'refs\/heads\/main'\) \}\}/);

  // Every platform build job in legion-app.yml and legion-release.yml must stamp LEGION_BUILD_SEQUENCE.
  for (const id of ['android', 'linux-desktop', 'ios', 'ios-ipa', 'macos-desktop', 'windows-desktop']) {
    const body = appJobs.get(id).join('\n');
    assert.match(body, /LEGION_BUILD_SEQUENCE/, `legion-app.yml:${id} does not stamp LEGION_BUILD_SEQUENCE`);
    assert.match(
      body,
      /make-update-set\.mjs check-artifact[\s\S]*--forbid-preview-key/,
      `legion-app.yml:${id} must verify shipped artifacts with check-artifact --forbid-preview-key`,
    );
  }

  // Every packaging build in legion-app.yml must clear its bundle output directory first, and
  // artifact uploads must reference exact paths from build outputs rather than installer globs.
  assert.match(appJobs.get('android').join('\n'), /rm -rf src-tauri\/gen\/android\/app\/build\/outputs\/apk/);
  assert.match(appJobs.get('linux-desktop').join('\n'), /rm -rf src-tauri\/target\/release\/bundle/);
  assert.match(
    appJobs.get('linux-desktop').join('\n'),
    /scripts\/build-linux-app-bundles\.sh/,
    'legion-app.yml:linux-desktop must build Linux bundles against the ubuntu:22.04 glibc baseline',
  );
  assert.match(
    appJobs.get('linux-desktop').join('\n'),
    /rustup target add x86_64-unknown-linux-musl/,
    'legion-app.yml:linux-desktop must install the x86_64-unknown-linux-musl target for static Linux preview node builds',
  );
  assert.match(
    appJobs.get('linux-desktop').join('\n'),
    /\bmusl-tools\b/,
    'legion-app.yml:linux-desktop must install musl-tools for static Linux preview node builds',
  );
  assert.match(
    appJobs.get('linux-desktop').join('\n'),
    /scripts\/legion-app-distro-test\.sh/,
    'legion-app.yml:linux-desktop must install-verify the built .deb and AppImage across Debian and Ubuntu containers',
  );
  const previewScript = read('scripts/build-desktop-preview.mjs');
  assert.match(
    previewScript,
    /build-linux-app-bundles\.sh[\s\S]*--preview-key/,
    'scripts/build-desktop-preview.mjs must route Linux desktop app preview builds through scripts/build-linux-app-bundles.sh',
  );
  assert.match(
    previewScript,
    /x86_64-unknown-linux-musl/,
    'scripts/build-desktop-preview.mjs must build the static x86_64-unknown-linux-musl Linux node binary',
  );
  assert.match(appJobs.get('ios').join('\n'), /rm -rf src-tauri\/gen\/apple\/build/);
  const ipa = appJobs.get('ios-ipa').join('\n');
  // Most pull requests build the app only for the simulator. The plan says which need the device too.
  const iosGate = appJobs.get('ios').find(line => line.startsWith('    if: '));
  assert.equal(ipa.match(/^    if: .+$/m)?.[0], iosGate.replace("needs.plan.outputs.ios != '[]'", "needs.plan.outputs.ipa == 'true'"));
  assert.match(ipa, /rm -rf src-tauri\/gen\/apple\/build/);
  assert.match(ipa, /cargo tauri ios build --target aarch64 --no-sign --ci/);
  assert.match(ipa, /check-binary-paths\.mjs/);
  assert.match(ipa, /path: \$\{\{ steps\.build_ipa\.outputs\.ipa_path \}\}/);
  assert.match(appJobs.get('macos-desktop').join('\n'), /rm -rf src-tauri\/target\/release\/bundle/);
  assert.match(
    appJobs.get('windows-desktop').join('\n'),
    /Remove-Item -LiteralPath 'src-tauri\\target\\release\\bundle' -Recurse -Force/,
  );
  assert.doesNotMatch(
    appWorkflow,
    /path:[^\n]*bundle\/(?:deb\/\*\.deb|appimage\/\*\.AppImage|dmg\/\*\.dmg|nsis\/\*\.exe)/,
    'legion-app.yml must upload exact built bundle paths rather than wildcard globs',
  );
  // Desktop preview self-update steps must clean bundle/ on exit so cached target/ never retains
  // preview-keyed installers across runs.
  for (const id of ['linux-desktop', 'macos-desktop']) {
    const body = appJobs.get(id).join('\n');
    const diagStart = body.indexOf('dump_diag()');
    assert.ok(diagStart !== -1, `legion-app.yml:${id} missing dump_diag cleanup trap`);
    assert.match(
      body.slice(diagStart, diagStart + 1400),
      /rm -rf apps\/legion-app\/src-tauri\/target\/release\/bundle/,
      `legion-app.yml:${id} must clean bundle/ inside self-update cleanup trap`,
    );
    assert.match(
      body.slice(diagStart, diagStart + 1400),
      /new-start\.log/,
      `legion-app.yml:${id} must include new-start.log in self-update diagnostics`,
    );
    assert.match(
      body.slice(diagStart, diagStart + 1600),
      /rollback-ps\.txt/,
      `legion-app.yml:${id} must include rollback-ps.txt in self-update diagnostics`,
    );
    assert.match(
      body.slice(diagStart, diagStart + 1600),
      /update\.lock/,
      `legion-app.yml:${id} must include update.lock in self-update diagnostics`,
    );
    assert.match(
      body.slice(diagStart, diagStart + 1600),
      /deferred-\*\.json/,
      `legion-app.yml:${id} must include deferred-*.json in self-update diagnostics`,
    );
    assert.match(
      body,
      /Phase 2: concurrent second start/,
      `legion-app.yml:${id} must verify a concurrent second start during an update`,
    );
    assert.match(
      body,
      /verify_updated\(\)[\s\S]*&& \[ ! -e "\$APP_DATA\/update\.lock" \]/,
      `legion-app.yml:${id} must wait for update.lock release inside verify_updated`,
    );
    assert.match(
      body,
      /verify_updated\(\)[\s\S]*count_app_instances[\s\S]*rollback-\*\.json/,
      `legion-app.yml:${id} must verify single running instance and rollback absence inside verify_updated`,
    );
    assert.match(
      body,
      /FAIL \((?:Linux|macOS) self-update\):/,
      `legion-app.yml:${id} must print a named single-line failure reason before diagnostics`,
    );
  }
  {
    const winBody = appJobs.get('windows-desktop').join('\n');
    assert.match(
      winBody,
      /cargo test --manifest-path apps\/legion-app\/src-tauri\/Cargo\.toml --locked/,
      'legion-app.yml:windows-desktop must run Rust unit tests on Windows',
    );
    const finallyStart = winBody.lastIndexOf('} finally {');
    assert.ok(finallyStart !== -1, 'legion-app.yml:windows-desktop missing self-update finally block');
    assert.match(
      winBody.slice(finallyStart),
      /Remove-Item -LiteralPath 'apps\\legion-app\\src-tauri\\target\\release\\bundle' -Recurse -Force/,
      'legion-app.yml:windows-desktop must clean bundle/ in self-update finally block',
    );
    assert.match(
      winBody,
      /new-start\.log/,
      'legion-app.yml:windows-desktop must include new-start.log in self-update diagnostics',
    );
    assert.match(
      winBody,
      /rollback-ps\.txt/,
      'legion-app.yml:windows-desktop must include rollback-ps.txt in self-update diagnostics',
    );
    assert.match(
      winBody,
      /update\.lock/,
      'legion-app.yml:windows-desktop must include update.lock in self-update diagnostics',
    );
    assert.match(
      winBody,
      /deferred-\*\.json/,
      'legion-app.yml:windows-desktop must include deferred-*.json in self-update diagnostics',
    );
    assert.match(
      winBody,
      /Phase 2: concurrent second start/,
      'legion-app.yml:windows-desktop must verify a concurrent second start during an update',
    );
    assert.match(
      winBody,
      /function Verify-Updated[\s\S]*-not \(Test-Path -LiteralPath \$updateLock\)/,
      'legion-app.yml:windows-desktop must wait for update.lock release inside Verify-Updated',
    );
    assert.match(
      winBody,
      /function Verify-Updated[\s\S]*Get-AppInstances[\s\S]*rollback-\*\.json/,
      'legion-app.yml:windows-desktop must verify single running instance and rollback absence inside Verify-Updated',
    );
    assert.match(
      winBody,
      /Write-Host "FAIL \(Windows self-update\):/,
      'legion-app.yml:windows-desktop must print a named single-line failure reason before diagnostics',
    );
  }

  const releaseWorkflow = read('.github/workflows/legion-release.yml');
  assert.match(releaseWorkflow, /LEGION_BUILD_SEQUENCE:/);
  assert.match(
    releaseWorkflow,
    /make-update-set\.mjs check-artifact[\s\S]*--kind binary[\s\S]*--forbid-preview-key/,
    'legion-release.yml must verify staged release binaries with check-artifact --forbid-preview-key',
  );
  assert.match(
    releaseWorkflow,
    /make-update-set\.mjs check-artifact[\s\S]*--kind deb[\s\S]*--forbid-preview-key/,
    'legion-release.yml must verify staged release .deb packages with check-artifact --forbid-preview-key',
  );
  assert.doesNotMatch(
    releaseWorkflow,
    /vars\.|LEGION_PREVIEW_UPDATE_PUBKEY\s*:/,
    'legion-release.yml must never read repository variables or pass LEGION_PREVIEW_UPDATE_PUBKEY',
  );
  const unsetMatches = releaseWorkflow.match(/unset LEGION_PREVIEW_UPDATE_KEY LEGION_PREVIEW_UPDATE_PUBKEY/g) ?? [];
  assert.equal(
    unsetMatches.length,
    3,
    'legion-release.yml must unset preview key variables in all three release build steps',
  );
});

test('legion-app.yml preview desktop builds are workflow_dispatch-only, use vars.LEGION_PREVIEW_UPDATE_PUBKEY, and never leak into ordinary builds', () => {
  const appWorkflow = read('.github/workflows/legion-app.yml');
  const appJobs = jobs(appWorkflow);

  // workflow_dispatch defines boolean `preview` (default false) and string `sequence`.
  const dispatchBlock = /^ {2}workflow_dispatch:\n((?: {4}.*\n)+)/m.exec(appWorkflow)?.[1] ?? '';
  assert.match(dispatchBlock, / {6}preview:\n(?: {8}.*\n)*? {8}type: boolean\n {8}default: false/);
  assert.match(dispatchBlock, / {6}sequence:\n(?: {8}.*\n)*? {8}type: string\n {8}default: ''/);

  // Non-desktop jobs never read LEGION_PREVIEW_UPDATE_PUBKEY.
  for (const id of ['rust-check', 'android', 'ios', 'ios-ipa']) {
    assert.doesNotMatch(
      appJobs.get(id).join('\n'),
      /LEGION_PREVIEW_UPDATE_PUBKEY|build-desktop-preview\.mjs/,
      `legion-app.yml:${id} must not build desktop preview artifacts`,
    );
  }

  // Each desktop job gates both its fast-fail validation and its preview build+upload strictly on
  // `github.event_name == 'workflow_dispatch' && inputs.preview`, reads the repository variable
  // (never a secret), and calls the shared build script.
  const desktopExpectations = [
    ['linux-desktop', 'linux', 'legion-linux-preview'],
    ['macos-desktop', 'macos', 'legion-macos-preview'],
    ['windows-desktop', 'windows', 'legion-windows-preview'],
  ];
  for (const [jobId, osName, artifactName] of desktopExpectations) {
    const body = appJobs.get(jobId).join('\n');
    const previewGateRe = /if: \$\{\{ github\.event_name == 'workflow_dispatch' && inputs\.preview && contains\(matrix\.phase, 'bundle'\) \}\}/g;
    const gateCount = (body.match(previewGateRe) ?? []).length;
    assert.equal(
      gateCount,
      // Linux also installs what its static node is linked with.
      jobId === 'linux-desktop' ? 4 : 3,
      `legion-app.yml:${jobId} must gate validate, build, and upload preview steps on workflow_dispatch && inputs.preview`,
    );
    assert.match(
      body,
      new RegExp(`build-desktop-preview\\.mjs[\\s\\S]*--check-only[\\s\\S]*--os ${osName}`),
      `legion-app.yml:${jobId} must fast-fail validate preview inputs`,
    );
    assert.match(
      body,
      new RegExp(`build-desktop-preview\\.mjs[\\s\\S]*--os ${osName}[\\s\\S]*--out ci-preview/${osName}`),
      `legion-app.yml:${jobId} must run scripts/build-desktop-preview.mjs for ${osName}`,
    );
    assert.match(
      body,
      new RegExp(`name: ${artifactName}\\n\\s+path: ci-preview/${osName}/\\n\\s+if-no-files-found: error`),
      `legion-app.yml:${jobId} must upload ${artifactName}`,
    );
    assert.match(
      body,
      /LEGION_PREVIEW_UPDATE_PUBKEY: \$\{\{ vars\.LEGION_PREVIEW_UPDATE_PUBKEY \}\}/,
      `legion-app.yml:${jobId} must read vars.LEGION_PREVIEW_UPDATE_PUBKEY`,
    );
    // The ordinary `id: build` step must never see LEGION_PREVIEW_UPDATE_PUBKEY or LEGION_PREVIEW_UPDATE_KEY.
    const ordinaryStart = body.indexOf('- id: build');
    const ordinaryEnd = body.indexOf('if-no-files-found: error', ordinaryStart);
    assert.ok(ordinaryStart !== -1 && ordinaryEnd > ordinaryStart, `legion-app.yml:${jobId} missing ordinary build block`);
    assert.doesNotMatch(
      body.slice(ordinaryStart, ordinaryEnd),
      /LEGION_PREVIEW_UPDATE_PUBKEY|LEGION_PREVIEW_UPDATE_KEY/,
      `legion-app.yml:${jobId} ordinary build must never receive preview key variables`,
    );
  }
});

test('dependency audit runs cargo-audit, cargo-deny, and npm audit, and every allow-listed advisory gives a reason', () => {
  const audit = job('lint');
  assert.match(audit, /sha256sum --check/);
  assert.match(audit, /cargo audit --deny warnings --file Cargo\.lock/);
  assert.match(audit, /cargo audit --deny warnings --file apps\/legion-app\/src-tauri\/Cargo\.lock/);
  assert.match(audit, /cargo deny check/);
  assert.match(audit, /cargo deny --locked --manifest-path apps\/legion-app\/src-tauri\/Cargo\.toml check/);
  assert.match(audit, /npm --prefix apps\/ui\/test audit --audit-level=low/);

  const reasonedIds = new Set();
  for (const file of ['deny.toml', 'apps/legion-app/src-tauri/deny.toml']) {
    const text = read(file);
    const advisories = /\[advisories\]([\s\S]*?)(?:\n\[|$)/.exec(text)?.[1] ?? '';
    const ignoreBlock = /ignore\s*=\s*\[([\s\S]*?)\]/.exec(advisories)?.[1] ?? '';
    for (const rawLine of ignoreBlock.split('\n')) {
      const line = rawLine.replace(/#.*$/, '').trim();
      if (!line) continue;
      const match = /^\{\s*id\s*=\s*"(RUSTSEC-\d{4}-\d{4})"\s*,\s*reason\s*=\s*"([^"]+)"\s*\},?$/.exec(line);
      assert.ok(match, `${file}: allow-listed advisory must specify an explicit non-empty reason: ${line}`);
      assert.ok(match[2].trim().length >= 12, `${file}: reason for ${match[1]} is too terse`);
      reasonedIds.add(match[1]);
    }
  }

  const auditToml = read('.cargo/audit.toml');
  for (const match of auditToml.matchAll(/"(RUSTSEC-\d{4}-\d{4})"/g)) {
    assert.ok(
      reasonedIds.has(match[1]),
      `.cargo/audit.toml ignores ${match[1]} without a matching reasoned entry in deny.toml`,
    );
  }
});

test('legion-app.yml:android restores and saves slim Gradle wrapper/dependency caches and retries transient Gradle fetch errors', () => {
  const appWorkflow = read('.github/workflows/legion-app.yml');
  const androidBody = jobs(appWorkflow).get('android').join('\n');

  // Must not rely on setup-java's exact-key-only `cache: gradle` (which misses on any gradle
  // file edit, archives all of ~/.gradle/caches while the daemon runs, and loses caches on emulator flakes).
  assert.doesNotMatch(androidBody, /^\s+cache:\s*gradle\b/m);

  // Restores both wrapper and dependency caches with prefix restore-keys.
  assert.match(androidBody, /uses: actions\/cache\/restore@[0-9a-f]{40} # v\d+\.\d+\.\d+/);
  assert.match(androidBody, /key: legion-app-gradle-wrapper-v1-\$\{\{ runner\.os \}\}-/);
  assert.match(androidBody, /restore-keys: legion-app-gradle-wrapper-v1-\$\{\{ runner\.os \}\}-/);
  assert.match(androidBody, /~\/\.gradle\/wrapper\/dists/);
  assert.match(androidBody, /key: legion-app-gradle-deps-v1-\$\{\{ runner\.os \}\}-/);
  assert.match(androidBody, /restore-keys: legion-app-gradle-deps-v1-\$\{\{ runner\.os \}\}-/);
  assert.match(androidBody, /~\/\.gradle\/caches\/modules-2\/files-2\.1/);
  for (const kept of ['transforms', 'kotlin-dsl', 'generated-gradle-jars']) {
    assert.ok(androidBody.includes(`~/.gradle/caches/*/${kept}\n`), `Gradle makes ${kept} anew in every run`);
  }

  // The app is built with Gradle's build cache. The tests are not, or they would not run again.
  const step = (from, to) => androidBody.slice(androidBody.indexOf(from), androidBody.indexOf(to));
  assert.match(step('name: Build Android debug APK', 'id: android-kotlin-tests'), /GRADLE_OPTS: -Dorg\.gradle\.caching=true/);
  assert.doesNotMatch(step('id: android-kotlin-tests', 'id: gradle-cache-prep'), /caching=true|--build-cache/);

  // Files the build writes and then depends on: missing, they make it compile the app twice.
  for (const written of ['app/src/main/java/com/x1f4r/legion/generated/', 'app/tauri.build.gradle.kts', 'tauri.settings.gradle']) {
    assert.ok(androidBody.includes(`apps/legion-app/src-tauri/gen/android/${written}\n`), written);
  }

  // Stops the Gradle daemon and saves both caches before booting the emulator.
  const stopIdx = androidBody.indexOf('./gradlew --stop');
  const saveIdx = androidBody.indexOf('- name: Save Gradle wrapper cache');
  const emuIdx = androidBody.indexOf('reactivecircus/android-emulator-runner@');
  assert.ok(stopIdx !== -1, 'android job must stop the Gradle daemon before caching');
  assert.ok(saveIdx > stopIdx, 'android job must save Gradle caches after stopping the daemon');
  assert.ok(emuIdx > saveIdx, 'android job must save Gradle caches before booting the emulator');
  assert.match(
    androidBody,
    /steps\.android-kotlin-tests\.outcome == 'success' && steps\.gradle-deps-cache\.outputs\.cache-hit != 'true'/,
    'dependency cache save must wait for Gradle steps to succeed so partial downloads never poison the primary key',
  );

  // Both Gradle-invoking steps go through scripts/retry-gradle.sh, and the workflow watches it.
  assert.match(
    androidBody,
    /retry-gradle\.sh[\s\S]*--log "\$RUNNER_TEMP\/android-build\.log"[\s\S]*cargo tauri android build/,
  );
  assert.match(androidBody, /retry-gradle\.sh"? -- \.\/gradlew :app:testUniversalDebugUnitTest/);
  const triggerMatches = appWorkflow.match(/'scripts\/retry-gradle\.sh'/g) ?? [];
  assert.equal(triggerMatches.length, 2, 'legion-app.yml push and pull_request paths must both watch scripts/retry-gradle.sh');
});

test('the node, UI and native app packages advertise the same release version', () => {
  const app = 'apps/legion-app/src-tauri';
  const version = read('Cargo.toml').match(/^version\s*=\s*"([^"]+)"/m)?.[1];
  assert.ok(version, 'missing workspace version');
  for (const [file, pattern] of [
    [app + '/Cargo.toml', /^version\s*=\s*"([^"]+)"/m],
    ['apps/ui/views/settings.js', /export const UI_VERSION = '([^']+)'/],
    [app + '/gen/android/app/build.gradle.kts', /^\s*versionName\s*=\s*"([^"]+)"/m],
    [app + '/gen/apple/project.yml', /CFBundleShortVersionString:\s*(\S+)/],
    [app + '/gen/apple/legion-app_iOS/Info.plist', /<key>CFBundleShortVersionString<\/key>\s*<string>([^<]+)<\/string>/],
  ]) {
    assert.equal(read(file).match(pattern)?.[1], version, file);
  }
});

test('only builds that nobody installs use the fast profile', (t) => {
  let steps = 0;
  for (const file of workflows) {
    const text = read(file);
    for (const [id, lines] of jobs(text)) {
      for (const step of lines.join('\n').split(/^      - /m)) {
        if (!step.includes('bash scripts/ci-throwaway.sh')) continue;
        const when = /\n {8}if: (.*)\n/.exec(step)?.[1];
        // For a run that packs for people the script itself refuses too.
        assert.equal(when, "env.SHIPPED != 'true'", `${file}: ${id}`);
        steps += 1;
        assert.match(text, /\n {2}SHIPPED: \$\{\{ github\.event_name == 'schedule' \|\| github\.event_name == 'workflow_dispatch' \}\}\n/, file);
        assert.match(text, /\n {2}schedule:\n {4}- cron: /, `${file} builds what ships once a week`);
      }
    }
  }
  assert.equal(steps, 6);
  // Dependencies built that way are kept apart from those of a bundle that ships.
  assert.ok(read('.github/workflows/legion-app.yml').includes("key: app-${{ env.SHIPPED == 'true' && 'shipped' || 'fast' }}-"));
  assert.ok(read('.github/workflows/legion-app.yml').includes("key: app-ipa-${{ env.SHIPPED == 'true' && 'shipped' || 'fast' }}-"));
  const run = (event, ref) => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'legion-ci-'));
    t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
    const env = path.join(dir, 'env');
    const { status } = spawnSync('bash', ['scripts/ci-throwaway.sh'], { cwd: repository, env: { ...process.env, GITHUB_EVENT_NAME: event, GITHUB_REF_TYPE: ref, GITHUB_ENV: env } });
    return [status, fs.existsSync(env)];
  };
  assert.deepEqual(run('pull_request', 'branch'), [0, true]);
  assert.deepEqual(run('push', 'branch'), [0, true]);
  assert.deepEqual(run('push', 'tag'), [1, false]);
  assert.deepEqual(run('schedule', 'branch'), [1, false]);
  assert.deepEqual(run('workflow_dispatch', 'branch'), [1, false]);
});

test('a package that is not built as it ships says so in its name', () => {
  const names = workflows.flatMap(file => [...read(file).matchAll(/^ {10}name: (legion-(?:linux-bundles|ios-unsigned-ipa|macos-dmg|windows-nsis|pkg-amd64).*)$/gm)].map(([, name]) => name));
  assert.equal(names.length, 5);
  for (const name of names) assert.match(name, /^[\w-]+\$\{\{ env\.LEGION_DISPOSABLE_BUILD && '-throwaway' \|\| '' \}\}$/);
});

test('what the app jobs compiled is kept before anything can fail on it', () => {
  const app = jobs(read('.github/workflows/legion-app.yml'));
  const tests = app.get('rust-check').join('\n');
  const keep = tests.indexOf('uses: actions/cache/save@');
  assert.ok(tests.indexOf('--locked --no-run') < keep && keep < tests.indexOf('- name: Unit tests'));
  for (const platform of ['macos', 'windows']) {
    assert.match(app.get(`${platform}-desktop`).join('\n'), /debug_keep_step\n(?:(?! {6}- ).*\n)*? {6}- name: Run unit tests/, platform);
  }
});

test('each desktop job tries the app, its bundle and its update as the plan says', () => {
  const app = jobs(read('.github/workflows/legion-app.yml'));
  for (const id of ['rust-check', 'android', 'linux-desktop', 'ios', 'ios-ipa', 'macos-desktop', 'windows-desktop']) {
    assert.match(app.get(id).join('\n'), /^ {4}needs: plan$/m, id);
  }
  for (const platform of ['linux', 'macos', 'windows']) {
    const desktop = app.get(`${platform}-desktop`).join('\n');
    assert.match(desktop, /fail-fast: false/);
    assert.ok(desktop.includes(`phase: \${{ fromJSON(needs.plan.outputs.${platform}) }}`));
    assert.match(desktop, platform === 'linux' ? /- id: build\n +if: matrix.phase != 'update'/ : /- id: build\n +if: contains\(matrix.phase, 'bundle'\)/);
    assert.match(desktop, /- id: update\n +name: Verify .* self-update from local node .*\n +if: contains\(matrix.phase, 'update'\)/);
    // A preview is packed last, by a job that has done the rest.
    assert.ok(desktop.lastIndexOf('build-desktop-preview.mjs') > desktop.indexOf('- id: update'));
  }
  for (const platform of ['macos', 'windows']) {
    const desktop = app.get(`${platform}-desktop`).join('\n');
    assert.match(desktop, /- name: Run unit tests .*\n +if: matrix.phase != 'update'/);
    assert.match(desktop, /- name: Launch the debug app, verify content media decoding and IPC isolation\n +if: matrix.phase != 'update'/);
  }
  // On Linux that is with the app's tests, which run for every change to the app, its interface or a node.
  const tests = app.get('rust-check').join('\n');
  assert.match(tests, /- name: Launch the debug app under Xvfb, verify content media decoding and IPC isolation\n/);
  assert.match(tests, /- name: Open a file on this computer in place from the debug app under Xvfb\n/);
});
