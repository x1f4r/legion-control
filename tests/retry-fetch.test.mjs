import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test, { describe } from 'node:test';
import { run } from './run.mjs';

const REPO_ROOT = path.resolve(import.meta.dirname, '..');
const SH_SCRIPT = path.join(REPO_ROOT, 'scripts', 'retry-fetch.sh');
const PS_SCRIPT = path.join(REPO_ROOT, 'scripts', 'retry-fetch.ps1');

function hasCommand(name) {
  const probe = spawnSync(name, ['--version'], { stdio: 'ignore' });
  return !probe.error;
}

const HAS_PWSH = hasCommand('pwsh');
const HAS_SHELLCHECK = hasCommand('shellcheck');

function makeShFixture(t, scriptBody, { cmdName = 'fake-cmd.sh' } = {}) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'retry-fetch-test-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const counterFile = path.join(dir, 'count.txt');
  const argsLog = path.join(dir, 'args.log');
  const fakeCmd = path.join(dir, cmdName);
  fs.writeFileSync(
    fakeCmd,
    `#!/bin/sh
set -eu
count=0
if [ -f "${counterFile}" ]; then
  count="$(cat "${counterFile}")"
fi
count=$((count + 1))
printf '%s\\n' "$count" > "${counterFile}"
printf '%s\\n' "$*" >> "${argsLog}"
${scriptBody}
`,
    { mode: 0o755 },
  );
  return { dir, counterFile, argsLog, fakeCmd };
}

function makeNodeFixture(t, jsBody) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'retry-fetch-ps-test-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const counterFile = path.join(dir, 'count.txt');
  const scriptPath = path.join(dir, 'fake-cmd.mjs');
  fs.writeFileSync(
    scriptPath,
    `import fs from 'node:fs';
const counterFile = ${JSON.stringify(counterFile)};
let count = 0;
if (fs.existsSync(counterFile)) {
  count = Number.parseInt(fs.readFileSync(counterFile, 'utf8').trim(), 10) || 0;
}
count += 1;
fs.writeFileSync(counterFile, String(count) + '\\n');
${jsBody}
`,
  );
  return { dir, counterFile, scriptPath };
}

// Runs retry-fetch.ps1 the way the workflows do: from inside PowerShell, where `--` ends the
// script's own parameters. (`pwsh -File` hands `--` over as a parameter named '' and fails.)
// Parameter names and `--` go through as they are; every other argument is single-quoted.
function runPs(args, options = {}) {
  const quoted = args.map((a) => (a === '--' || /^-[A-Za-z]+$/.test(a) ? a : `'${a.replaceAll("'", "''")}'`));
  const script = `& '${PS_SCRIPT.replaceAll("'", "''")}' ${quoted.join(' ')}; exit $LASTEXITCODE`;
  return run('pwsh', ['-NoProfile', '-Command', script], options);
}

// Runs a PowerShell snippet that calls retry-fetch.ps1 (as `& $RetryFetch ...`), and exits with
// the helper's exit code.
function runPsScript(snippet, options = {}) {
  const script = `$RetryFetch = '${PS_SCRIPT.replaceAll("'", "''")}'\n${snippet}\nexit $LASTEXITCODE`;
  return run('pwsh', ['-NoProfile', '-Command', script], options);
}

const psQuote = (value) => `'${value.replaceAll("'", "''")}'`;

function readCount(counterFile) {
  return Number.parseInt(fs.readFileSync(counterFile, 'utf8').trim(), 10);
}

test('retry-fetch.sh has valid POSIX sh syntax', { skip: process.platform === 'win32' }, () => {
  execFileSync('sh', ['-n', SH_SCRIPT], { encoding: 'utf8' });
});

test('retry-fetch.sh passes ShellCheck at warning severity', { skip: !HAS_SHELLCHECK }, () => {
  execFileSync('shellcheck', ['-S', 'warning', SH_SCRIPT], { encoding: 'utf8' });
});

test(
  'retry-fetch.sh succeeds on first try without retrying when healthy',
  { skip: process.platform === 'win32' },
  (t) => {
    const { counterFile, fakeCmd } = makeShFixture(t, 'echo "downloaded ok"');
    const res = spawnSync(
      'sh',
      [SH_SCRIPT, '--attempts', '3', '--delays', '0,0', '--', fakeCmd],
      { encoding: 'utf8' },
    );
    assert.equal(res.status, 0, res.stderr);
    assert.equal(readCount(counterFile), 1);
    assert.equal(res.stdout.trim(), 'downloaded ok');
    assert.doesNotMatch(res.stderr, /retrying/);
  },
);

test(
  'retry-fetch.sh retries a command that fails twice with transient fetch errors then succeeds',
  { skip: process.platform === 'win32' },
  (t) => {
    const { counterFile, fakeCmd } = makeShFixture(
      t,
      `if [ "$count" -eq 1 ]; then
  echo "E: Failed to fetch http://security.ubuntu.com/ubuntu/pool/main/p/pkg.deb  File has unexpected size (1234 != 5678). Mirror sync in progress?" >&2
  exit 100
fi
if [ "$count" -eq 2 ]; then
  echo "E: Unable to fetch some archives, maybe run apt-get update or try with --fix-missing?" >&2
  exit 100
fi
echo "OK on attempt $count"
`,
    );

    const res = spawnSync(
      'sh',
      [SH_SCRIPT, '--attempts', '4', '--delays', '0,0,0', '--', fakeCmd],
      { encoding: 'utf8' },
    );
    assert.equal(res.status, 0, res.stderr);
    assert.equal(readCount(counterFile), 3);
    assert.match(res.stdout, /OK on attempt 3/);
    assert.match(res.stderr, /retrying in 0s/);
  },
);

test(
  'retry-fetch.sh bounds attempts and preserves exact exit code when transient errors persist',
  { skip: process.platform === 'win32' },
  (t) => {
    const { counterFile, fakeCmd } = makeShFixture(
      t,
      `echo "error: failed retrieving file 'core.db' from mirror.example : Operation too slow" >&2
exit 42
`,
    );

    const res = spawnSync(
      'sh',
      [SH_SCRIPT, '--attempts', '3', '--delays', '0,0', '--', fakeCmd],
      { encoding: 'utf8' },
    );
    assert.equal(res.status, 42);
    assert.equal(readCount(counterFile), 3);
    assert.match(res.stderr, /giving up/);
  },
);

test(
  'retry-fetch.sh does not retry non-fetch packaging, compile, or 404 failures',
  { skip: process.platform === 'win32' },
  (t) => {
    const cases = [
      {
        name: 'apt unmet dependencies on local .deb',
        body: `echo "The following packages have unmet dependencies:" >&2
echo " legion-app : Depends: missing-lib (>= 9.0) but it is not installable" >&2
echo "E: Unable to correct problems, you have held broken packages." >&2
exit 100`,
        expectedExit: 100,
      },
      {
        name: 'dpkg maintainer script failure',
        body: `echo "dpkg: error processing package legion (--configure):" >&2
echo "E: Sub-process /usr/bin/dpkg returned an error code (1)" >&2
exit 100`,
        expectedExit: 100,
      },
      {
        name: 'pacman unsatisfied dependency on local package',
        body: `echo "error: failed to prepare transaction (could not satisfy dependencies)" >&2
exit 1`,
        expectedExit: 1,
      },
      {
        name: 'cargo install Rust compilation error after downloading crates',
        body: `echo "  Downloading crates ..." >&2
echo "error[E0425]: cannot find value foo in this scope" >&2
echo "error: could not compile foo (bin foo)" >&2
exit 101`,
        expectedExit: 101,
      },
      {
        name: 'npm ci lockfile mismatch',
        body: `echo "npm error code EUSAGE" >&2
echo "npm error npm ci can only install packages when your package.json and package-lock.json are in sync." >&2
exit 1`,
        expectedExit: 1,
      },
      {
        name: 'curl permanent HTTP 404',
        body: `echo "curl: (22) The requested URL returned error: 404" >&2
exit 22`,
        expectedExit: 22,
      },
    ];

    for (const c of cases) {
      const { counterFile, fakeCmd } = makeShFixture(t, c.body);
      const res = spawnSync(
        'sh',
        [SH_SCRIPT, '--attempts', '4', '--delays', '0,0,0', '--', fakeCmd],
        { encoding: 'utf8' },
      );
      assert.equal(res.status, c.expectedExit, `${c.name}: unexpected exit code`);
      assert.equal(readCount(counterFile), 1, `${c.name}: should not retry`);
      assert.match(res.stderr, /not retrying/, `${c.name}: expected not-retrying notice`);
    }
  },
);

test(
  'retry-fetch.sh treats apt-get update exit 0 with failed index downloads as a retryable failure',
  { skip: process.platform === 'win32' },
  (t) => {
    const { counterFile, argsLog, fakeCmd } = makeShFixture(
      t,
      `if [ "$count" -lt 3 ]; then
  echo "W: Some index files failed to download. They have been ignored, or old ones used instead." >&2
  exit 0
fi
echo "Reading package lists..."
exit 0
`,
      { cmdName: 'apt-get' },
    );

    const res = spawnSync(
      'sh',
      [SH_SCRIPT, '--attempts', '4', '--delays', '0,0,0', '--', fakeCmd, 'update', '-qq'],
      { encoding: 'utf8' },
    );
    assert.equal(res.status, 0, res.stderr);
    assert.equal(readCount(counterFile), 3);
    assert.match(res.stderr, /failed index downloads/);
    const loggedArgs = fs.readFileSync(argsLog, 'utf8').trim().split('\n');
    assert.equal(loggedArgs.length, 3);
    for (const line of loggedArgs) {
      assert.match(line, /-o Acquire::Retries=3 update -qq/);
    }
  },
);

test(
  'retry-fetch.sh fails non-zero when apt-get update always exits 0 with failed index downloads',
  { skip: process.platform === 'win32' },
  (t) => {
    const { counterFile, fakeCmd } = makeShFixture(
      t,
      `echo "W: Some index files failed to download. They have been ignored, or old ones used instead." >&2
exit 0
`,
      { cmdName: 'apt-get' },
    );

    const res = spawnSync(
      'sh',
      [SH_SCRIPT, '--attempts', '3', '--delays', '0,0', '--', fakeCmd, 'update', '-q'],
      { encoding: 'utf8' },
    );
    assert.equal(res.status, 100);
    assert.equal(readCount(counterFile), 3);
    assert.match(res.stderr, /giving up/);
  },
);

test(
  'retry-fetch.sh injects Acquire::Retries=3 and refreshes apt indexes before retrying apt-get install',
  { skip: process.platform === 'win32' },
  (t) => {
    const { argsLog, fakeCmd } = makeShFixture(
      t,
      `case "$*" in
  *" update "*)
    exit 0
    ;;
esac
if [ "$count" -eq 1 ]; then
  echo "E: Unable to fetch some archives, maybe run apt-get update or try with --fix-missing?" >&2
  exit 100
fi
echo "Setting up pkg..."
exit 0
`,
      { cmdName: 'apt-get' },
    );

    const res = spawnSync(
      'sh',
      [SH_SCRIPT, '--attempts', '3', '--delays', '0,0', '--', fakeCmd, 'install', '-y', 'foo'],
      { encoding: 'utf8' },
    );
    assert.equal(res.status, 0, res.stderr);
    const loggedArgs = fs.readFileSync(argsLog, 'utf8').trim().split('\n');
    assert.deepEqual(loggedArgs, [
      '-o Acquire::Retries=3 install -y foo',
      '-o Acquire::Retries=3 update -qq',
      '-o Acquire::Retries=3 install -y foo',
    ]);
  },
);

// The libtiff5 case seen in the ubuntu:22.04 build container: the job's index was minutes
// old, a security update replaced the file, and the mirror answered 404 for the old one.
const STALE_INDEX_404 = `echo "Err:1 http://security.ubuntu.com/ubuntu jammy-updates/main amd64 libtiff5 amd64 4.3.0-6ubuntu0.14" >&2
  echo "  404  Not Found [IP: 192.0.2.10 80]" >&2
  echo "E: Failed to fetch http://security.ubuntu.com/ubuntu/pool/main/t/tiff/libtiff5_4.3.0-6ubuntu0.14_amd64.deb  404  Not Found [IP: 192.0.2.10 80]" >&2
  echo "E: Unable to fetch some archives, maybe run apt-get update or try with --fix-missing?" >&2
  exit 100`;

test(
  'retry-fetch.sh answers a stale-index 404 with apt-get update and one more attempt, without a pause',
  { skip: process.platform === 'win32' },
  (t) => {
    const { argsLog, fakeCmd } = makeShFixture(
      t,
      `case "$*" in
  *" update "*)
    exit 0
    ;;
esac
if [ "$count" -eq 1 ]; then
  ${STALE_INDEX_404}
fi
echo "Setting up legion-app ..."
exit 0
`,
      { cmdName: 'apt-get' },
    );

    // The default pauses stay in place: the 404 retry must not wait for them.
    const started = Date.now();
    const res = spawnSync('sh', [SH_SCRIPT, '--quiet', '--', fakeCmd, 'install', '-y', '-qq', './legion-app.deb'], {
      encoding: 'utf8',
    });
    assert.equal(res.status, 0, res.stderr);
    assert.ok(Date.now() - started < 5000, 'the 404 retry paused');
    assert.match(res.stderr, /404 Not Found .*stale; refreshing them and trying once more/);
    const loggedArgs = fs.readFileSync(argsLog, 'utf8').trim().split('\n');
    assert.deepEqual(loggedArgs, [
      '-o Acquire::Retries=3 install -y -qq ./legion-app.deb',
      '-o Acquire::Retries=3 update -qq',
      '-o Acquire::Retries=3 install -y -qq ./legion-app.deb',
    ]);
  },
);

test(
  'retry-fetch.sh stops when apt still gets 404 after refreshing its indexes',
  { skip: process.platform === 'win32' },
  (t) => {
    const { argsLog, fakeCmd } = makeShFixture(
      t,
      `case "$*" in
  *" update "*)
    exit 0
    ;;
esac
${STALE_INDEX_404}
`,
      { cmdName: 'apt-get' },
    );

    const res = spawnSync('sh', [SH_SCRIPT, '--', fakeCmd, 'install', '-y', 'libtiff5'], { encoding: 'utf8' });
    assert.equal(res.status, 100);
    assert.match(res.stderr, /still gets 404 Not Found after refreshing its indexes on attempt 2\/4; not retrying/);
    const loggedArgs = fs.readFileSync(argsLog, 'utf8').trim().split('\n');
    assert.deepEqual(loggedArgs, [
      '-o Acquire::Retries=3 install -y libtiff5',
      '-o Acquire::Retries=3 update -qq',
      '-o Acquire::Retries=3 install -y libtiff5',
    ]);
  },
);

test(
  'retry-fetch.sh fails a local .deb install at once when the failure is not a fetch',
  { skip: process.platform === 'win32' },
  (t) => {
    const { argsLog, fakeCmd } = makeShFixture(
      t,
      `echo "Setting up legion (0.1.0-1) ..." >&2
echo "dpkg: error processing package legion (--configure):" >&2
echo " installed legion package post-installation script subprocess returned error exit status 1" >&2
echo "E: Sub-process /usr/bin/dpkg returned an error code (1)" >&2
exit 100
`,
      { cmdName: 'apt-get' },
    );

    const res = spawnSync('sh', [SH_SCRIPT, '--', fakeCmd, 'install', '-y', './legion.deb'], { encoding: 'utf8' });
    assert.equal(res.status, 100);
    assert.match(res.stderr, /not a transient fetch error; not retrying/);
    const loggedArgs = fs.readFileSync(argsLog, 'utf8').trim().split('\n');
    assert.deepEqual(loggedArgs, ['-o Acquire::Retries=3 install -y ./legion.deb']);
  },
);

test(
  'retry-fetch.sh fails at once on packaging failures that mention gnutls or a broken pipe',
  { skip: process.platform === 'win32' },
  (t) => {
    const cases = [
      {
        name: 'dpkg-deb error in an install that pulls libgnutls30',
        body: `echo "Get:1 http://archive.ubuntu.com/ubuntu jammy-updates/main amd64 libgnutls30 amd64 3.7.3-4ubuntu1.5 [962 kB]"
echo "Unpacking libgnutls30:amd64 (3.7.3-4ubuntu1.5) ..." >&2
echo "dpkg-deb: error: paste subprocess was killed by signal (Broken pipe)" >&2
exit 100`,
      },
      {
        name: 'unknown failure after setting up libgnutls30',
        body: `echo "Setting up libgnutls30:amd64 (3.7.3-4ubuntu1.5) ..."
echo "E: Problem executing scripts DPkg::Post-Invoke" >&2
exit 100`,
      },
      {
        name: 'local broken pipe from a decompressor',
        body: `echo "xz: (stdout): write error: Broken pipe" >&2
echo "E: extraction failed" >&2
exit 2`,
      },
      {
        name: 'apt conflicting dependencies',
        body: `echo "Some packages could not be installed." >&2
echo " legion : Conflicts: legion-old but 1.0 is to be installed" >&2
echo "E: Error, pkgProblemResolver::Resolve generated breaks, this may be caused by held packages." >&2
echo "E: Unable to satisfy dependencies. Reached two conflicting dependencies" >&2
exit 100`,
      },
    ];
    for (const c of cases) {
      const { counterFile, fakeCmd } = makeShFixture(t, c.body);
      const res = spawnSync('sh', [SH_SCRIPT, '--delays', '0,0,0', '--', fakeCmd], { encoding: 'utf8' });
      assert.notEqual(res.status, 0, `${c.name}: should fail`);
      assert.equal(readCount(counterFile), 1, `${c.name}: should not retry`);
      assert.match(res.stderr, /not retrying/, `${c.name}`);
    }
  },
);

test(
  'retry-fetch.sh still retries GnuTLS and broken-pipe transport errors',
  { skip: process.platform === 'win32' },
  (t) => {
    const cases = [
      'echo "GnuTLS recv error (-110): The TLS connection was non-properly terminated." >&2; exit 100',
      'echo "curl: (55) Send failure: Broken pipe" >&2; exit 55',
    ];
    for (const failure of cases) {
      const { counterFile, fakeCmd } = makeShFixture(
        t,
        `if [ "$count" -eq 1 ]; then ${failure}; fi
echo ok`,
      );
      const res = spawnSync('sh', [SH_SCRIPT, '--delays', '0,0,0', '--', fakeCmd], { encoding: 'utf8' });
      assert.equal(res.status, 0, `${failure}: ${res.stderr}`);
      assert.equal(readCount(counterFile), 2, failure);
    }
  },
);

test(
  'retry-fetch.sh fails at once on permanent 401, 403 and 404 answers',
  { skip: process.platform === 'win32' },
  (t) => {
    const cases = [
      {
        name: 'cargo 404',
        body: `echo "error: failed to download from \\\`https://static.crates.io/crates/nope/9.9.9/download\\\`" >&2
echo "" >&2
echo "Caused by:" >&2
echo "  failed to get successful HTTP response from \\\`https://static.crates.io/crates/nope/9.9.9/download\\\` (192.0.2.20), got 404" >&2
exit 101`,
        expectedExit: 101,
      },
      {
        name: 'rustup 404',
        body: `echo "error: could not download file from 'https://static.rust-lang.org/dist/channel-rust-9.99.toml.sha256' to '/home/me/.rustup/tmp/x_file'" >&2
echo "error: caused by: http request returned an unsuccessful status code: 404" >&2
exit 1`,
        expectedExit: 1,
      },
      {
        name: 'apt 403',
        cmdName: 'apt-get',
        args: ['install', '-y', 'legion'],
        body: `echo "Err:1 https://packages.example.net/apt stable/main amd64 legion amd64 0.1.0-1" >&2
echo "  403  Forbidden [IP: 192.0.2.30 443]" >&2
echo "E: Failed to fetch https://packages.example.net/apt/pool/main/l/legion/legion_0.1.0-1_amd64.deb  403  Forbidden [IP: 192.0.2.30 443]" >&2
echo "E: Unable to fetch some archives, maybe run apt-get update or try with --fix-missing?" >&2
exit 100`,
        expectedExit: 100,
      },
      {
        name: 'apt-get update 404 (no stale-index retry outside install)',
        cmdName: 'apt-get',
        args: ['update'],
        body: `echo "E: Failed to fetch http://archive.example.net/ubuntu/dists/gone/InRelease  404  Not Found [IP: 192.0.2.30 80]" >&2
exit 100`,
        expectedExit: 100,
      },
    ];
    for (const c of cases) {
      const { counterFile, fakeCmd } = makeShFixture(t, c.body, c.cmdName ? { cmdName: c.cmdName } : undefined);
      const res = spawnSync('sh', [SH_SCRIPT, '--delays', '0,0,0', '--', fakeCmd, ...(c.args ?? [])], {
        encoding: 'utf8',
      });
      assert.equal(res.status, c.expectedExit, `${c.name}: ${res.stderr}`);
      assert.equal(readCount(counterFile), 1, `${c.name}: should not retry`);
      assert.match(res.stderr, /not a transient fetch error; not retrying/, c.name);
      assert.doesNotMatch(res.stderr, /stale/, c.name);
    }
  },
);

test(
  'retry-fetch.sh retries a refusal when the same output shows a server or network error',
  { skip: process.platform === 'win32' },
  (t) => {
    const cases = [
      'echo "failed to get successful HTTP response from \\`https://index.crates.io/config.json\\`, got 503" >&2; exit 101',
      `echo "E: Failed to fetch https://packages.example.net/apt/pool/x.deb  403  Forbidden" >&2; echo "E: Failed to fetch https://packages.example.net/apt/pool/y.deb  Connection timed out [IP: 192.0.2.30 443]" >&2; exit 100`,
    ];
    for (const failure of cases) {
      const { counterFile, fakeCmd } = makeShFixture(
        t,
        `if [ "$count" -eq 1 ]; then ${failure}; fi
echo ok`,
      );
      const res = spawnSync('sh', [SH_SCRIPT, '--delays', '0,0,0', '--', fakeCmd], { encoding: 'utf8' });
      assert.equal(res.status, 0, `${failure}: ${res.stderr}`);
      assert.equal(readCount(counterFile), 2, failure);
    }
  },
);

// A fake apt-get whose `update` fails with a transient error for its first `failingUpdates`
// calls and then succeeds, and whose install gets the stale-index 404 until an update succeeds.
function makeRefreshFixture(t, failingUpdates, updateExit) {
  const updates = path.join(fs.mkdtempSync(path.join(os.tmpdir(), 'retry-fetch-updates-')), 'n');
  t.after(() => fs.rmSync(path.dirname(updates), { recursive: true, force: true }));
  return makeShFixture(
    t,
    `case "$*" in
  *" update "*)
    n=0
    if [ -f "${updates}" ]; then n="$(cat "${updates}")"; fi
    n=$((n + 1))
    printf '%s\\n' "$n" > "${updates}"
    if [ "$n" -le ${failingUpdates} ]; then
      echo "W: Failed to fetch http://archive.ubuntu.com/ubuntu/dists/jammy/InRelease  Temporary failure resolving 'archive.ubuntu.com'" >&2
      exit ${updateExit}
    fi
    exit 0
    ;;
esac
if [ ! -f "${updates}" ] || [ "$(cat "${updates}")" -le ${failingUpdates} ]; then
  ${STALE_INDEX_404}
fi
echo "Setting up libtiff5 ..."
exit 0
`,
    { cmdName: 'apt-get' },
  );
}

const INSTALL_ARGS = '-o Acquire::Retries=3 install -y libtiff5';
const UPDATE_ARGS = '-o Acquire::Retries=3 update -qq';

test(
  'retry-fetch.sh stops with the refresh error when refreshing the apt indexes fails twice',
  { skip: process.platform === 'win32' },
  (t) => {
    const { argsLog, fakeCmd } = makeRefreshFixture(t, 99, 42);
    const res = spawnSync('sh', [SH_SCRIPT, '--delays', '0,0,0', '--', fakeCmd, 'install', '-y', 'libtiff5'], {
      encoding: 'utf8',
    });
    assert.equal(res.status, 42, res.stderr);
    assert.match(res.stderr, /Temporary failure resolving/, 'the failed refresh prints its log');
    assert.match(res.stderr, /refreshing the apt package indexes failed; not trying the install again/);
    const loggedArgs = fs.readFileSync(argsLog, 'utf8').trim().split('\n');
    assert.deepEqual(loggedArgs, [INSTALL_ARGS, UPDATE_ARGS, UPDATE_ARGS]);
  },
);

test(
  'retry-fetch.sh goes on after a refresh that succeeds on its second try',
  { skip: process.platform === 'win32' },
  (t) => {
    const { argsLog, fakeCmd } = makeRefreshFixture(t, 1, 100);
    const res = spawnSync('sh', [SH_SCRIPT, '--delays', '0,0,0', '--', fakeCmd, 'install', '-y', 'libtiff5'], {
      encoding: 'utf8',
    });
    assert.equal(res.status, 0, res.stderr);
    const loggedArgs = fs.readFileSync(argsLog, 'utf8').trim().split('\n');
    assert.deepEqual(loggedArgs, [INSTALL_ARGS, UPDATE_ARGS, UPDATE_ARGS, INSTALL_ARGS]);
  },
);

test(
  'retry-fetch.sh retries .NET wording for 5xx answers, also next to a refusal',
  { skip: process.platform === 'win32' },
  (t) => {
    const cases = [
      'echo "The remote server returned an error: (500) Internal Server Error." >&2; exit 1',
      'echo "The remote server returned an error: (503) Server Unavailable." >&2; echo "The package was not found with the source(s) listed." >&2; exit 1',
    ];
    for (const failure of cases) {
      const { counterFile, fakeCmd } = makeShFixture(
        t,
        `if [ "$count" -eq 1 ]; then ${failure}; fi
echo ok`,
      );
      const res = spawnSync('sh', [SH_SCRIPT, '--delays', '0,0,0', '--', fakeCmd], { encoding: 'utf8' });
      assert.equal(res.status, 0, `${failure}: ${res.stderr}`);
      assert.equal(readCount(counterFile), 2, failure);
    }
  },
);

test(
  'retry-fetch.sh fails at once on an HttpClient 404 and a missing Release file',
  { skip: process.platform === 'win32' },
  (t) => {
    const cases = [
      {
        name: 'HttpClient 404',
        body: `echo "Response status code does not indicate success: 404 (Not Found)." >&2
echo "Failed to download file." >&2
exit 1`,
      },
      {
        name: 'missing Release file',
        cmdName: 'apt-get',
        args: ['update'],
        body: `echo "Err:5 http://archive.example.net/ubuntu gone Release" >&2
echo "  404  Not Found [IP: 192.0.2.30 80]" >&2
echo "E: The repository 'http://archive.example.net/ubuntu gone Release' does not have a Release file." >&2
exit 100`,
      },
    ];
    for (const c of cases) {
      const { counterFile, fakeCmd } = makeShFixture(t, c.body, c.cmdName ? { cmdName: c.cmdName } : undefined);
      const res = spawnSync('sh', [SH_SCRIPT, '--delays', '0,0,0', '--', fakeCmd, ...(c.args ?? [])], {
        encoding: 'utf8',
      });
      assert.notEqual(res.status, 0, c.name);
      assert.equal(readCount(counterFile), 1, `${c.name}: should not retry`);
      assert.match(res.stderr, /not retrying/, c.name);
    }
  },
);

test(
  'retry-fetch.sh retries an apt-get update 404 on a by-hash index file (mirror mid-sync)',
  { skip: process.platform === 'win32' },
  (t) => {
    const { counterFile, fakeCmd } = makeShFixture(
      t,
      `if [ "$count" -eq 1 ]; then
  echo "E: Failed to fetch http://archive.ubuntu.com/ubuntu/dists/jammy-updates/main/binary-amd64/by-hash/SHA256/0123abcd  404  Not Found [IP: 192.0.2.40 80]" >&2
  echo "E: Some index files failed to download. They have been ignored, or old ones used instead." >&2
  exit 100
fi
exit 0
`,
      { cmdName: 'apt-get' },
    );
    const res = spawnSync('sh', [SH_SCRIPT, '--delays', '0,0,0', '--', fakeCmd, 'update', '-qq'], { encoding: 'utf8' });
    assert.equal(res.status, 0, res.stderr);
    assert.equal(readCount(counterFile), 2);
  },
);

test(
  'retry-fetch.sh --quiet hides output on success and dumps it to stderr on failure',
  { skip: process.platform === 'win32' },
  (t) => {
    const ok = makeShFixture(t, 'echo "noisy success output"');
    const okRes = spawnSync(
      'sh',
      [SH_SCRIPT, '--quiet', '--attempts', '2', '--delays', '0', '--', ok.fakeCmd],
      { encoding: 'utf8' },
    );
    assert.equal(okRes.status, 0);
    assert.equal(okRes.stdout, '');
    assert.equal(okRes.stderr, '');

    const bad = makeShFixture(t, 'echo "E: Unable to locate package nope" >&2; exit 100');
    const badRes = spawnSync(
      'sh',
      [SH_SCRIPT, '--quiet', '--attempts', '2', '--delays', '0', '--', bad.fakeCmd],
      { encoding: 'utf8' },
    );
    assert.equal(badRes.status, 100);
    assert.match(badRes.stderr, /Unable to locate package nope/);
    assert.match(badRes.stderr, /not retrying/);
  },
);

test('retry-fetch.ps1 follows repository PowerShell and PSScriptAnalyzer conventions', () => {
  const text = fs.readFileSync(PS_SCRIPT, 'utf8');
  assert.match(text, /^#Requires -Version 5\.1/m);
  assert.match(text, /\[CmdletBinding\(/);
  assert.match(text, /\$VerifyCommand/);
  assert.match(text, /\$ScriptBlock/);
  assert.doesNotMatch(text, /\bWrite-Host\b/);
  assert.doesNotMatch(text, /\$LASTEXITCODE\s*=/);
  assert.match(text, /gateway timeout/i);
});

// Each of these starts PowerShell anew, up to five times, so they run side by side.
describe('retry-fetch.ps1 in PowerShell', { concurrency: true }, () => {
test(
  'retry-fetch.ps1 retries transient 504 twice then succeeds (with pwsh)',
  { skip: !HAS_PWSH },
  async (t) => {
    const { counterFile, scriptPath } = makeNodeFixture(
      t,
      `if (count < 3) {
  console.error('The remote server returned an error: (504) Gateway Timeout.');
  process.exit(1);
}
console.log('installed ok on attempt ' + count);
`,
    );

    const res = await runPs(['-Attempts', '4', '-Delays', '0,0,0', '--', process.execPath, scriptPath]);
    assert.equal(res.status, 0, res.stderr);
    assert.equal(readCount(counterFile), 3);
    assert.match(res.stdout, /installed ok on attempt 3/);
    assert.match(res.stderr, /retrying in 0s/);
  },
);

test(
  'retry-fetch.ps1 bounds attempts, preserves exit code, and rejects non-fetch failures (with pwsh)',
  { skip: !HAS_PWSH },
  async (t) => {
    const alwaysFail = makeNodeFixture(
      t,
      `console.error('504 (Gateway Timeout)');
process.exit(42);
`,
    );
    const failRes = await runPs(['-Attempts', '3', '-Delays', '0', '--', process.execPath, alwaysFail.scriptPath]);
    assert.equal(failRes.status, 42);
    assert.equal(readCount(alwaysFail.counterFile), 3);
    assert.match(failRes.stderr, /giving up/);

    const nonFetch = makeNodeFixture(
      t,
      `console.error('error: could not compile broken');
process.exit(101);
`,
    );
    const nonFetchRes = await runPs(['-Attempts', '3', '-Delays', '0,0', '--', process.execPath, nonFetch.scriptPath]);
    assert.equal(nonFetchRes.status, 101);
    assert.equal(readCount(nonFetch.counterFile), 1);
    assert.match(nonFetchRes.stderr, /not retrying/);
  },
);

test(
  'retry-fetch.ps1 -VerifyCommand fails when expected tool is missing on PATH even after exit 0 (with pwsh)',
  { skip: !HAS_PWSH },
  async (t) => {
    const { counterFile, scriptPath } = makeNodeFixture(t, `console.log('done');`);
    const res = await runPs(
      [
        '-Attempts',
        '3',
        '-Delays',
        '0,0',
        '-VerifyCommand',
        'legion-definitely-missing-tool-xyz',
        '--',
        process.execPath,
        scriptPath,
      ],
    );
    assert.equal(res.status, 1);
    assert.equal(readCount(counterFile), 1);
    assert.match(res.stderr, /not found on PATH/);
  },
);

test(
  'retry-fetch.ps1 -ScriptBlock retries a cmdlet that throws a transient 503 (with pwsh)',
  { skip: !HAS_PWSH },
  async (t) => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'retry-fetch-ps-block-'));
    t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
    const counterFile = path.join(dir, 'count.txt');
    const block = `{
  $n = 1
  if (Test-Path -LiteralPath '${counterFile}') { $n = [int] (Get-Content -LiteralPath '${counterFile}') + 1 }
  Set-Content -LiteralPath '${counterFile}' -Value $n
  if ($n -lt 2) { throw 'Response status code does not indicate success: 503 (Service Unavailable).' }
  'module installed'
}`;
    const res = await run(
      'pwsh',
      ['-NoProfile', '-Command', `& '${PS_SCRIPT}' -Attempts 3 -Delays 0 -ScriptBlock ${block}; exit $LASTEXITCODE`],
    );
    assert.equal(res.status, 0, res.stderr);
    assert.equal(readCount(counterFile), 2);
    assert.match(res.stdout, /module installed/);
  },
);

test(
  'retry-fetch.ps1 tries again when .NET fails in the place of the command (with pwsh)',
  { skip: !HAS_PWSH },
  async (t) => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'retry-fetch-ps-dotnet-'));
    t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
    const counterFile = path.join(dir, 'count.txt');
    fs.writeFileSync(counterFile, '');
    const block = `{
  Add-Content -LiteralPath '${counterFile}' -Value 'run'
  if (@(Get-Content -LiteralPath '${counterFile}').Count -lt 2) { throw [System.Threading.SynchronizationLockException]::new() }
  'module installed'
}`;
    const res = await run(
      'pwsh',
      ['-NoProfile', '-Command', `& '${PS_SCRIPT}' -Attempts 3 -Delays 0 -ScriptBlock ${block}; exit $LASTEXITCODE`],
    );
    assert.equal(res.status, 0, res.stderr);
    assert.match(res.stderr, /failed with transient fetch error; retrying/);
    assert.match(res.stdout, /module installed/);
  },
);

test(
  'retry-fetch.ps1 -VerifyCommand retries an install that exits 0 after a 504 without the tool (with pwsh)',
  { skip: !HAS_PWSH || process.platform === 'win32' },
  async (t) => {
    // What choco did on the Windows worker sandbox job: a 504 mid-install, exit code 0, no ffmpeg.
    const binDir = fs.mkdtempSync(path.join(os.tmpdir(), 'retry-fetch-ps-bin-'));
    t.after(() => fs.rmSync(binDir, { recursive: true, force: true }));
    const tool = path.join(binDir, 'legion-fake-ffmpeg');
    const { counterFile, scriptPath } = makeNodeFixture(
      t,
      `if (count < 2) {
  console.log('The remote server returned an error: (504) Gateway Timeout.');
  process.exit(0);
}
fs.writeFileSync(${JSON.stringify(tool)}, '#!/bin/sh\\nexit 0\\n', { mode: 0o755 });
console.log('installed');
`,
    );
    const res = await runPs(
      [
        '-Attempts',
        '3',
        '-Delays',
        '0',
        '-VerifyCommand',
        'legion-fake-ffmpeg',
        '--',
        process.execPath,
        scriptPath,
      ],
      { env: { ...process.env, PATH: `${binDir}${path.delimiter}${process.env.PATH}` } },
    );
    assert.equal(res.status, 0, res.stderr);
    assert.equal(readCount(counterFile), 2);
    assert.match(res.stderr, /not found on PATH after attempt 1\/3/);
  },
);

test(
  'retry-fetch.ps1 fails an attempt on a non-terminating error from a module function (with pwsh)',
  { skip: !HAS_PWSH },
  async () => {
    // Install-Module and the Windows PowerShell compatibility proxy for Add-WindowsCapability
    // report failure this way; the caller's $ErrorActionPreference does not reach the module.
    const res = await runPsScript(`
$null = New-Module -Name FakeGallery -ScriptBlock {
  function Install-Fake { Write-Error "Cannot install 'Nope': the module manifest is not valid." }
} | Import-Module
& $RetryFetch -Attempts 3 -Delays 0 -ScriptBlock { Install-Fake }`);
    assert.equal(res.status, 1, res.stdout + res.stderr);
    assert.match(res.stderr, /reported an error on attempt 1\/3; counting the attempt as failed/);
    assert.match(res.stderr, /not a transient fetch error; not retrying/);
  },
);

test(
  'retry-fetch.ps1 keeps the exit code of a .ps1 script, also behind an alias (with pwsh)',
  { skip: !HAS_PWSH },
  async (t) => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'retry-fetch-ps-script-'));
    t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
    const script = path.join(dir, 'fail.ps1');
    fs.writeFileSync(script, "Write-Output 'npm error code E1'\nexit 42\n");

    const direct = await runPsScript(`& $RetryFetch -Attempts 3 -Delays 0 -- ${psQuote(script)}`);
    assert.equal(direct.status, 42, direct.stdout + direct.stderr);

    const aliased = await runPsScript(
      `Set-Alias -Name legion-fake-npm -Value ${psQuote(script)}\n& $RetryFetch -Attempts 3 -Delays 0 -- legion-fake-npm`,
    );
    assert.equal(aliased.status, 42, aliased.stdout + aliased.stderr);
  },
);

test(
  'retry-fetch.ps1 fails a -ScriptBlock whose native command exits non-zero (with pwsh)',
  { skip: !HAS_PWSH },
  async () => {
    const res = await runPsScript(
      `& $RetryFetch -Attempts 3 -Delays 0 -ScriptBlock { & ${psQuote(process.execPath)} -e 'process.exit(7)' }`,
    );
    assert.equal(res.status, 7, res.stdout + res.stderr);
    assert.match(res.stderr, /not retrying/);
  },
);

test(
  'retry-fetch.ps1 retries a gallery outage reported as a warning next to "No match was found" (with pwsh)',
  { skip: !HAS_PWSH },
  async () => {
    // What Install-Module prints when it cannot reach the PowerShell Gallery at all.
    for (const call of ['Install-Fake', 'Install-Fake -ErrorAction Stop']) {
      const res = await runPsScript(`
$null = New-Module -Name FakeGallery -ScriptBlock {
  $script:calls = 0
  function Install-Fake {
    [CmdletBinding()] param()
    $script:calls++
    if ($script:calls -lt 2) {
      Write-Warning "Unable to resolve package source 'https://www.powershellgallery.com/api/v2'."
      Write-Error "No match was found for the specified search criteria and module name 'PSScriptAnalyzer'. Try Get-PSRepository to see all available registered module repositories."
      return
    }
    "installed on call $script:calls"
  }
} | Import-Module
& $RetryFetch -Attempts 3 -Delays 0 -ScriptBlock { ${call} }`);
      assert.equal(res.status, 0, `${call}: ${res.stdout}${res.stderr}`);
      assert.match(res.stdout, /installed on call 2/, call);
      assert.match(res.stderr, /retrying in 0s/, call);
    }
  },
);

test(
  'retry-fetch.ps1 fails at once on permanent refusals and packaging errors, and retries a 503 (with pwsh)',
  { skip: !HAS_PWSH },
  async (t) => {
    const permanent = [
      'failed to get successful HTTP response from `https://static.crates.io/crates/nope/9.9.9/download` (192.0.2.20), got 404',
      'error: caused by: http request returned an unsuccessful status code: 404',
      'dpkg-deb: error: paste subprocess was killed by signal (Broken pipe)',
      "Get:1 http://archive.ubuntu.com/ubuntu jammy/main amd64 libgnutls30 amd64 3.7.3\nE: Problem executing scripts",
    ];
    for (const line of permanent) {
      const { counterFile, scriptPath } = makeNodeFixture(
        t,
        `console.error(${JSON.stringify(line)});
process.exit(9);
`,
      );
      const res = await runPs(['-Attempts', '3', '-Delays', '0', '--', process.execPath, scriptPath]);
      assert.equal(res.status, 9, `${line}: ${res.stderr}`);
      assert.equal(readCount(counterFile), 1, `${line}: should not retry`);
    }

    const { counterFile, scriptPath } = makeNodeFixture(
      t,
      `if (count < 2) {
  console.error('failed to get successful HTTP response from \`https://index.crates.io/config.json\`, got 503');
  process.exit(101);
}
console.log('ok');
`,
    );
    const res = await runPs(['-Attempts', '3', '-Delays', '0', '--', process.execPath, scriptPath]);
    assert.equal(res.status, 0, res.stderr);
    assert.equal(readCount(counterFile), 2);
  },
);

test(
  'retry-fetch.ps1 handles output with blank lines, on success and on a transient failure (with pwsh)',
  { skip: !HAS_PWSH },
  async (t) => {
    const ok = makeNodeFixture(
      t,
      `console.log('Chocolatey v2.3.0\\n\\nInstalling ffmpeg...\\nffmpeg installed.');
process.exit(0);
`,
    );
    const okRes = await runPs(['-Attempts', '3', '-Delays', '0', '--', process.execPath, ok.scriptPath]);
    assert.equal(okRes.status, 0, okRes.stdout + okRes.stderr);
    assert.equal(readCount(ok.counterFile), 1);
    assert.match(okRes.stdout, /ffmpeg installed\./);

    const flaky = makeNodeFixture(
      t,
      `if (count < 2) {
  console.log('Installing ffmpeg...\\n\\nThe remote server returned an error: (504) Gateway Timeout.');
  process.exit(1);
}
console.log('ffmpeg installed.');
`,
    );
    const flakyRes = await runPs(['-Attempts', '3', '-Delays', '0', '--', process.execPath, flaky.scriptPath]);
    assert.equal(flakyRes.status, 0, flakyRes.stdout + flakyRes.stderr);
    assert.equal(readCount(flaky.counterFile), 2);
  },
);

test(
  'retry-fetch.ps1 retries .NET wording for 5xx answers and fails at once on an HttpClient 404 (with pwsh)',
  { skip: !HAS_PWSH },
  async (t) => {
    const transient = [
      'The remote server returned an error: (500) Internal Server Error.',
      'The remote server returned an error: (503) Server Unavailable.\nThe package was not found with the source(s) listed.',
    ];
    for (const text of transient) {
      const { counterFile, scriptPath } = makeNodeFixture(
        t,
        `if (count < 2) {
  console.error(${JSON.stringify(text)});
  process.exit(1);
}
console.log('ok');
`,
      );
      const res = await runPs(['-Attempts', '3', '-Delays', '0', '--', process.execPath, scriptPath]);
      assert.equal(res.status, 0, `${text}: ${res.stderr}`);
      assert.equal(readCount(counterFile), 2, text);
    }

    const { counterFile, scriptPath } = makeNodeFixture(
      t,
      `console.error('Response status code does not indicate success: 404 (Not Found).');
console.error('Failed to download file.');
process.exit(1);
`,
    );
    const res = await runPs(['-Attempts', '3', '-Delays', '0', '--', process.execPath, scriptPath]);
    assert.equal(res.status, 1, res.stderr);
    assert.equal(readCount(counterFile), 1);
    assert.match(res.stderr, /not retrying/);
  },
);

test(
  'retry-fetch.ps1 reads the inner exception of an error record (with pwsh)',
  { skip: !HAS_PWSH },
  async () => {
    const res = await runPsScript(`
$null = New-Module -Name FakeInstaller -ScriptBlock {
  $script:calls = 0
  function Install-Fake {
    [CmdletBinding()] param()
    $script:calls++
    if ($script:calls -lt 2) {
      $inner = [System.Net.WebException]::new("The remote name could not be resolved: 'packages.example.net'")
      Write-Error -Exception ([System.InvalidOperationException]::new('Unable to install the package.', $inner))
      return
    }
    "installed on call $script:calls"
  }
} | Import-Module
& $RetryFetch -Attempts 3 -Delays 0 -ScriptBlock { Install-Fake }`);
    assert.equal(res.status, 0, res.stdout + res.stderr);
    assert.match(res.stdout, /installed on call 2/);
    assert.match(res.stderr, /remote name could not be resolved/);
  },
);

test(
  'retry-fetch.ps1 keeps the exit code of a native program run by a function (with pwsh)',
  { skip: !HAS_PWSH },
  async () => {
    const res = await runPsScript(`
function Invoke-FakeInstall { & ${psQuote(process.execPath)} -e 'process.exit(7)' }
& $RetryFetch -Attempts 3 -Delays 0 -- Invoke-FakeInstall`);
    assert.equal(res.status, 7, res.stdout + res.stderr);
  },
);
});
