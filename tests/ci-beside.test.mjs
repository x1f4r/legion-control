import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const script = fileURLToPath(new URL('../scripts/ci-beside.sh', import.meta.url));

test('what runs beside the other steps ends its `wait` the way it went', { skip: process.platform === 'win32' && 'only the jobs on Linux and macOS use it' }, t => {
  const at = fs.mkdtempSync(path.join(os.tmpdir(), 'legion-beside-'));
  t.after(() => fs.rmSync(at, { recursive: true, force: true }));
  const beside = (...args) => spawnSync('bash', [script, ...args], { encoding: 'utf8', timeout: 20_000, env: { ...process.env, RUNNER_TEMP: at } });
  const go = path.join(at, 'go');

  const began = beside('start', 'one', 'bash', '-c', 'until [ -e "$0" ]; do sleep 0.1; done; echo "said $1"; echo and complained >&2; exit 3', go, 'two words');
  assert.deepEqual([began.status, began.stdout, began.stderr], [0, '', ''], 'it does not wait, and says nothing yet');
  fs.writeFileSync(go, '');
  const ended = beside('wait', 'one');
  assert.equal(ended.status, 3);
  assert.equal(ended.stdout, 'said two words\nand complained\n');

  beside('start', 'one', 'true');
  assert.equal(beside('wait', 'one').status, 0, 'the same name again starts afresh');

  beside('start', 'ended', 'bash', '-c', 'echo so far; kill -9 $PPID');
  const lost = beside('wait', 'ended');
  assert.deepEqual([lost.status, lost.stdout], [1, 'so far\n'], 'a process that was killed does not count as passed, or hang the job');
});
