import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const script = fileURLToPath(new URL('../scripts/ci-zstd.sh', import.meta.url));

test('a copy far behind its original adds nothing to a cache, and tar reads it back as always', (t) => {
  if (process.platform === 'win32') return t.skip('the runner there has its own tar and shell');
  if (spawnSync('zstd', ['--version']).status !== 0) return t.skip('needs zstd');
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'legion-zstd-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  // The job this runs in may have prepared its own already.
  const before = process.env.PATH.split(path.delimiter).filter(each => path.basename(each) !== 'zstd').join(path.delimiter);
  const added = path.join(dir, 'path');
  const prepare = (PATH) => execFileSync('sh', [script], { env: { ...process.env, PATH, RUNNER_TEMP: dir, GITHUB_PATH: added } });
  prepare(before);
  const PATH = `${fs.readFileSync(added, 'utf8').trim()}${path.delimiter}${before}`;
  prepare(PATH);
  assert.equal(fs.readFileSync(added, 'utf8').trim().split('\n').length, 1, 'a second call finds nothing left to do');

  const metadata = randomBytes(1 << 20);
  fs.writeFileSync(path.join(dir, 'lib.rlib'), Buffer.concat([metadata, randomBytes(16 << 20)]));
  fs.writeFileSync(path.join(dir, 'lib.rmeta'), metadata);
  const packed = (program, env) => {
    // As actions/cache calls it.
    execFileSync('tar', ['--posix', '-cf', 'cache.tzst', '--use-compress-program', program, 'lib.rlib', 'lib.rmeta'], { cwd: dir, env: { ...process.env, ...env } });
    return fs.statSync(path.join(dir, 'cache.tzst')).size / (1 << 20);
  };
  assert.ok(packed('zstd -T0', { PATH: before }) > 17.9, 'zstd alone does not look that far');
  for (const program of ['zstdmt', 'zstd -T0']) assert.ok(packed(program, { PATH }) < 17.1, program);
  fs.mkdirSync(path.join(dir, 'out'));
  execFileSync('tar', ['-xf', 'cache.tzst', '-C', 'out', '--use-compress-program', 'unzstd'], { cwd: dir });
  assert.ok(fs.readFileSync(path.join(dir, 'out/lib.rmeta')).equals(metadata));
});
