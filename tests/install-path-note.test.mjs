import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test, { describe } from 'node:test';
import { run } from './run.mjs';

const repository = path.resolve(import.meta.dirname, '..');
const installer = path.join(repository, 'install', 'legion.sh');
const skip = process.platform === 'win32' && 'install/legion.sh is the Unix installer';

const ADDS_IT = /your login profile adds it/;
const STANDARD_NOTE = /is not on your PATH\.\nAdd it to your shell profile/;
// The installer gives the login shell five seconds; this leaves room for the install around it.
const PROBE_BOUND_MS = 15_000;

function sh(text) {
  return `'${text.replaceAll("'", `'\\''`)}'`;
}

// Writes a stand-in login shell named `name`. It refuses to answer unless called exactly as
// `<shell> -l -c <command>`, records each call, runs `profile` (sh) as its login startup, then
// runs the command. A fake `fish` also insists on fish's own syntax for the PATH list and turns
// it into sh before running it.
function fakeShell(dir, name, { profile = '', calls }) {
  const shell = path.join(dir, name);
  const runCommand =
    name === 'fish'
      ? [
          `case "$3" in *'(string join : $PATH)'*) ;; *) exit 98 ;; esac`,
          `exec /bin/sh -c "$(printf '%s' "$3" | sed 's/(string join : \\$PATH)/"$PATH"/')"`,
        ]
      : ['exec /bin/sh -c "$3"'];
  const lines = [
    '#!/bin/sh',
    `printf '%s\\n' "$0" >> ${sh(calls)}`,
    '[ "$#" = 3 ] && [ "$1" = -l ] && [ "$2" = -c ] || exit 97',
    profile,
    ...runCommand,
  ];
  fs.writeFileSync(shell, `${lines.join('\n')}\n`, { mode: 0o755 });
  return shell;
}

// Installs a stand-in binary into a throwaway HOME and returns what the installer printed.
// `shell` names the fake login shell on SHELL (null leaves SHELL unset, '' sets it empty), and
// `profile` is that shell's login startup; `dotProfile` becomes ~/.profile, which only a real
// `/bin/sh -l` reads. `pathHas` puts a directory on the installer's own PATH, `homeSuffix` is
// appended to HOME, `pathPrefix` goes in front of PATH, `wrap` runs the installer inside another
// command (to give it a terminal), and `collect` names files under the root to read back.
async function install({
  shell = 'bash',
  profile = '',
  dotProfile,
  pathHas,
  homeSuffix = '',
  pathPrefix,
  wrap,
  setup,
  collect = [],
} = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'legion-install-path-'));
  try {
    const home = path.join(root, 'home');
    const bin = path.join(home, '.local', 'bin');
    fs.mkdirSync(home);
    const shells = path.join(root, 'shells');
    fs.mkdirSync(shells);
    const calls = path.join(root, 'calls');
    fs.writeFileSync(calls, '');
    const context = { root, home, bin, calls };
    const resolved = typeof profile === 'function' ? profile(context) : profile;
    const shellPath = shell ? fakeShell(shells, shell, { profile: resolved, calls }) : shell;
    if (dotProfile !== undefined) {
      fs.writeFileSync(path.join(home, '.profile'), `${dotProfile}\n`);
    }
    setup?.(context);
    const fake = path.join(root, 'legion');
    fs.writeFileSync(fake, '#!/bin/sh\necho "legion 0.0.0 (test)"\n', { mode: 0o755 });

    const basePath = '/usr/bin:/bin';
    const env = {
      HOME: home + homeSuffix,
      PATH: [pathPrefix?.(context), pathHas?.(context), basePath].filter(Boolean).join(':'),
    };
    if (shellPath !== null) {
      env.SHELL = shellPath;
    }
    const command = ['sh', installer, '--from', fake];
    const [file, ...args] = wrap ? wrap(command, env) : command;
    const started = Date.now();
    const result = await run(file, args, { env, timeout: 4 * PROBE_BOUND_MS });
    const elapsed = Date.now() - started;
    const outlived = stray(root);
    assert.equal(result.error, undefined, `${result.error}`);
    assert.equal(result.status, 0, result.stderr);
    assert.match(result.stdout, /Installed legion 0\.0\.0 \(test\)/);
    const collected = Object.fromEntries(
      collect.map((name) => {
        const file = path.join(root, name);
        return [name, fs.existsSync(file) ? fs.readFileSync(file, 'utf8').trim() : undefined];
      }),
    );
    return {
      // A terminal (see `wrap`) ends lines with \r\n.
      out: result.stdout.replaceAll('\r\n', '\n'),
      err: result.stderr,
      elapsed,
      outlived,
      calls: fs.readFileSync(calls, 'utf8').split('\n').filter(Boolean),
      collected,
    };
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

const addsBin = 'PATH="$HOME/.local/bin:$PATH"';

// A profile that never finishes (a prompt nobody answers, `exec tmux`, a dead network mount). It
// leaves a child behind, as such profiles do, and notes the child's pid.
const hangs = ({ root }) => `sleep 120 &\necho $! > ${sh(path.join(root, 'child'))}\nwait`;

// Whether pid is running. A killed child whose parent has not reaped it yet is a zombie, not
// running, which Linux shows in /proc.
function alive(pid) {
  try {
    process.kill(pid, 0);
  } catch {
    return false;
  }
  if (process.platform === 'linux') {
    try {
      const stat = fs.readFileSync(`/proc/${pid}/stat`, 'utf8');
      return stat.slice(stat.lastIndexOf(')') + 2)[0] !== 'Z';
    } catch {
      return false;
    }
  }
  return true;
}

// Whether what a hanging profile left behind is still running, which is then killed.
function stray(root) {
  const file = path.join(root, 'child');
  if (!fs.existsSync(file)) return false;
  const pid = Number(fs.readFileSync(file, 'utf8').trim());
  if (!(pid > 0 && alive(pid))) return false;
  process.kill(pid, 'SIGKILL');
  return true;
}

test('the installer says a login profile already adds ~/.local/bin instead of asking for an edit', { skip }, async () => {
  const { out, calls } = await install({ profile: addsBin });
  assert.match(out, ADDS_IT);
  assert.doesNotMatch(out, /Add it to your shell profile/);
  assert.equal(calls.length, 1);
});

test('the installer asks for a profile edit when no login shell has ~/.local/bin', { skip }, async () => {
  const { out } = await install();
  assert.match(out, STANDARD_NOTE);
  assert.doesNotMatch(out, ADDS_IT);
});

test('the installer prints no PATH note when the running shell already has ~/.local/bin', { skip }, async () => {
  const { out, calls } = await install({ pathHas: ({ bin }) => bin });
  assert.doesNotMatch(out, /Note:/);
  assert.deepEqual(calls, []);
});

for (const shell of ['zsh', 'dash', 'fish']) {
  test(`the installer asks a ${shell} login shell, with -l -c, whether it adds ~/.local/bin`, { skip }, async () => {
    const adds = await install({ shell, profile: addsBin });
    assert.match(adds.out, ADDS_IT);
    assert.deepEqual(adds.calls.map((call) => path.basename(call)), [shell]);
    const lacks = await install({ shell });
    assert.match(lacks.out, STANDARD_NOTE);
  });
}

test('a login banner that names ~/.local/bin is not taken for the PATH', { skip }, async () => {
  const { out } = await install({
    profile: 'echo "Tools live in :$HOME/.local/bin: on this machine"',
  });
  assert.match(out, STANDARD_NOTE);
  assert.doesNotMatch(out, ADDS_IT);
});

test('a login shell that never prints the marked PATH counts as not adding it', { skip }, async () => {
  const { out } = await install({
    profile: `PATH="/usr/bin:$HOME/.local/bin:$PATH"\nexec /bin/sh -c 'printf "%s" "$PATH"'`,
  });
  assert.match(out, STANDARD_NOTE);
});

for (const shell of ['tcsh', 'nu', 'pwsh']) {
  test(`the installer does not guess for a ${shell} login and shows the standard note`, { skip }, async () => {
    // ~/.profile adds the directory, but only sh-family logins read it, so it says nothing
    // about a ${shell} login.
    const { out, calls } = await install({ shell, profile: addsBin, dotProfile: addsBin });
    assert.match(out, STANDARD_NOTE);
    assert.doesNotMatch(out, ADDS_IT);
    assert.deepEqual(calls, []);
  });
}

for (const [label, shell] of [
  ['unset', null],
  ['empty', ''],
]) {
  test(`with SHELL ${label} the installer asks /bin/sh as a login shell`, { skip }, async () => {
    const { out } = await install({ shell, dotProfile: addsBin });
    assert.match(out, ADDS_IT);
  });
}

test('a login profile that adds ~/.local/bin/ with a trailing or doubled slash counts', { skip }, async () => {
  for (const entry of ['$HOME/.local/bin/', '$HOME//.local//bin']) {
    const { out } = await install({ profile: `PATH="${entry}:$PATH"` });
    assert.match(out, ADDS_IT, entry);
  }
});

test('with HOME ending in a slash the installer still sees ~/.local/bin on PATH', { skip }, async () => {
  const { out, calls } = await install({ homeSuffix: '/', pathHas: ({ bin }) => bin });
  assert.doesNotMatch(out, /Note:/);
  assert.deepEqual(calls, []);
});

test('a PATH entry that links to ~/.local/bin counts as having it, as doctor sees it', { skip }, async () => {
  const { out } = await install({
    pathHas: ({ root, bin }) => {
      const link = path.join(root, 'bin-link');
      fs.symlinkSync(bin, link);
      return link;
    },
  });
  assert.doesNotMatch(out, /Note:/);
});

const canDetach =
  process.platform === 'linux' &&
  spawnSync('sh', ['-c', 'setsid -w true && command -v script'], { stdio: 'ignore' }).status === 0;

// Each of these waits out the installer's five seconds, so they do it at the same time.
describe('a login shell that hangs', { concurrency: 3 }, () => {
test('the installer gives up on a login shell that hangs and shows the standard note', { skip }, async () => {
  const { out, err, elapsed } = await install({ profile: hangs });
  assert.ok(elapsed < PROBE_BOUND_MS, `took ${elapsed} ms`);
  assert.equal(err, '', 'killing the probe printed to stderr');
  assert.match(out, STANDARD_NOTE);
  assert.doesNotMatch(out, ADDS_IT);
});

test('without setsid the installer still gives up on a login shell that hangs', { skip }, async () => {
  const { out, err, elapsed } = await install({
    profile: hangs,
    // A setsid that refuses, as BusyBox's does `-w`; macOS has none at all.
    pathPrefix: ({ root }) => {
      const tools = path.join(root, 'tools');
      fs.mkdirSync(tools);
      fs.writeFileSync(path.join(tools, 'setsid'), '#!/bin/sh\nexit 1\n', { mode: 0o755 });
      return tools;
    },
  });
  assert.ok(elapsed < PROBE_BOUND_MS, `took ${elapsed} ms`);
  assert.equal(err, '', 'killing the probe printed to stderr');
  assert.match(out, STANDARD_NOTE);
});

test(
  'with setsid the login shell has no terminal to prompt on, and what it started is stopped with it',
  { skip: skip || (!canDetach && 'needs util-linux setsid and script') },
  async () => {
    const { out, elapsed, outlived, collected } = await install({
      // Opens the terminal the way ssh-add or gpg would, then hangs.
      profile: (context) =>
        `if (: </dev/tty) 2>/dev/null; then echo tty; else echo none; fi > ${sh(path.join(context.root, 'tty'))}\n` +
        hangs(context),
      // util-linux script gives the installer a terminal of its own. It runs the command with
      // $SHELL, so that is a real shell until the installer starts.
      wrap: (command, env) => [
        'env',
        'SHELL=/bin/sh',
        'script',
        '-qec',
        `SHELL=${sh(env.SHELL)} ${command.map(sh).join(' ')}`,
        '/dev/null',
      ],
      collect: ['tty'],
    });
    assert.equal(collected.tty, 'none');
    assert.ok(elapsed < PROBE_BOUND_MS, `took ${elapsed} ms`);
    assert.match(out, STANDARD_NOTE);
    assert.equal(outlived, false, 'the child the profile started outlived the probe');
  },
);
});
