import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';

const repository = path.resolve(import.meta.dirname, '..');
const installer = path.join(repository, 'install', 'legion.sh');
const skip = process.platform === 'win32' && 'install/legion.sh is the Unix installer';

// Installs a stand-in binary into a throwaway HOME. `profileAddsBin` decides whether the login
// shell (a fake `bash` on SHELL) puts ~/.local/bin on PATH, as Debian's and Ubuntu's ~/.profile does
// once the directory exists. The fake profile also prints a line, as real profiles sometimes do.
function install({ profileAddsBin, pathHasBin = false }) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'legion-install-path-'));
  try {
    const home = path.join(root, 'home');
    const bin = path.join(home, '.local', 'bin');
    fs.mkdirSync(home);
    const shells = path.join(root, 'shells');
    fs.mkdirSync(shells);
    const shell = path.join(shells, 'bash');
    const addBin = profileAddsBin ? 'PATH="$HOME/.local/bin:$PATH"\n' : '';
    // Called as: bash -l -c <command>
    fs.writeFileSync(shell, `#!/bin/sh\n${addBin}echo "profile says hello"\nexec /bin/sh -c "$3"\n`, { mode: 0o755 });
    const fake = path.join(root, 'legion');
    fs.writeFileSync(fake, '#!/bin/sh\necho "legion 0.0.0 (test)"\n', { mode: 0o755 });
    const result = spawnSync('sh', [installer, '--from', fake], {
      encoding: 'utf8',
      env: {
        HOME: home,
        SHELL: shell,
        PATH: pathHasBin ? `${bin}:/usr/bin:/bin` : '/usr/bin:/bin',
      },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    assert.equal(result.status, 0, result.stderr);
    return result.stdout;
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

test('the installer says a login profile already adds ~/.local/bin instead of asking for an edit', { skip }, () => {
  const out = install({ profileAddsBin: true });
  assert.match(out, /Installed legion 0\.0\.0 \(test\)/);
  assert.match(out, /your login profile adds it/);
  assert.doesNotMatch(out, /Add it to your shell profile/);
});

test('the installer asks for a profile edit when no login shell has ~/.local/bin', { skip }, () => {
  const out = install({ profileAddsBin: false });
  assert.match(out, /is not on your PATH\.\nAdd it to your shell profile/);
  assert.doesNotMatch(out, /your login profile adds it/);
});

test('the installer prints no PATH note when the running shell already has ~/.local/bin', { skip }, () => {
  const out = install({ profileAddsBin: false, pathHasBin: true });
  assert.doesNotMatch(out, /Note:/);
});
