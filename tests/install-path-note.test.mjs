import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';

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
// appended to HOME, `pathPrefix` goes in front of PATH, and `wrap` runs the installer inside
// another command (to give it a terminal).
function install({
  shell = 'bash',
  profile = '',
  dotProfile,
  pathHas,
  homeSuffix = '',
  pathPrefix,
  wrap,
  setup,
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
    const [file, ...args] = wrap ? wrap(command) : command;
    const started = Date.now();
    const result = spawnSync(file, args, {
      encoding: 'utf8',
      env,
      stdio: ['ignore', 'pipe', 'pipe'],
      timeout: 4 * PROBE_BOUND_MS,
    });
    const elapsed = Date.now() - started;
    assert.equal(result.error, undefined, `${result.error}`);
    assert.equal(result.status, 0, result.stderr);
    assert.match(result.stdout, /Installed legion 0\.0\.0 \(test\)/);
    return {
      out: result.stdout,
      elapsed,
      calls: fs.readFileSync(calls, 'utf8').split('\n').filter(Boolean),
      read: (name) => fs.readFileSync(path.join(root, name), 'utf8').trim(),
    };
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

const addsBin = 'PATH="$HOME/.local/bin:$PATH"';

test('the installer says a login profile already adds ~/.local/bin instead of asking for an edit', { skip }, () => {
  const { out, calls } = install({ profile: addsBin });
  assert.match(out, ADDS_IT);
  assert.doesNotMatch(out, /Add it to your shell profile/);
  assert.equal(calls.length, 1);
});

test('the installer asks for a profile edit when no login shell has ~/.local/bin', { skip }, () => {
  const { out } = install();
  assert.match(out, STANDARD_NOTE);
  assert.doesNotMatch(out, ADDS_IT);
});

test('the installer prints no PATH note when the running shell already has ~/.local/bin', { skip }, () => {
  const { out, calls } = install({ pathHas: ({ bin }) => bin });
  assert.doesNotMatch(out, /Note:/);
  assert.deepEqual(calls, []);
});

for (const shell of ['zsh', 'dash', 'fish']) {
  test(`the installer asks a ${shell} login shell, with -l -c, whether it adds ~/.local/bin`, { skip }, () => {
    const adds = install({ shell, profile: addsBin });
    assert.match(adds.out, ADDS_IT);
    assert.deepEqual(adds.calls.map((call) => path.basename(call)), [shell]);
    const lacks = install({ shell });
    assert.match(lacks.out, STANDARD_NOTE);
  });
}
