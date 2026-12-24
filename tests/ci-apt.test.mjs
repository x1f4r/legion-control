import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { chmod, mkdir, mkdtemp, readFile, readdir, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { test } from 'node:test';
import { promisify } from 'node:util';

const script = resolve(import.meta.dirname, '../scripts/ci-apt.sh');

/** Runs ci-apt.sh for `demo` against an apt that offers the files of `offered`. */
async function run(t, { cached, offered, source }) {
  const root = await mkdtemp(join(tmpdir(), 'legion-ci-apt-'));
  t.after(() => rm(root, { recursive: true, force: true }));
  const [bin, folder, log] = [join(root, 'bin'), join(root, 'cache'), join(root, 'log')];
  await mkdir(bin);
  await mkdir(folder);
  await writeFile(log, '');
  for (const name of cached) await writeFile(join(folder, name), 'cached');
  const mirrors = join(root, 'mirrors');
  await writeFile(mirrors, 'http://slow.example/ubuntu/\tpriority:1\nhttp://quick.example/ubuntu\tpriority:2\n');
  const tool = async (name, body) => {
    await writeFile(join(bin, name), `#!/usr/bin/env bash\n${body}\n`);
    await chmod(join(bin, name), 0o755);
  };
  await tool('sudo', 'while [[ "$1" == env || "$1" == *=* ]]; do shift; done; exec "$@"');
  await tool('dpkg-query', 'echo installed');
  await tool('curl', `for url; do :; done; echo "curl $url" >> "$LOG"; [[ "$url" == *quick* || "$url" == *security* ]] || exit 28
while [[ "$1" != -o ]]; do shift; done; echo fetched > "$2"`);
  // Like apt, it refuses to do without a file it lacks, and names the ones it would fetch.
  await tool('apt-get', `missing=(); for f in ${offered.join(' ')}; do [[ -f "$FOLDER/$f" ]] || missing+=("$f"); done
case " $* " in
  *" --print-uris "*) for f in "\${missing[@]}"; do echo "'\${SOURCE:-mirror+file:$MIRRORS}/pool/$f' $f 5 SHA256:0"; done; exit ;;
  *" --no-download "*) echo "quick" >> "$LOG"; mkdir -p "$FOLDER/partial"; ((\${#missing[@]} == 0)); exit ;;
  *" --download-only "*) echo "apt fetches \${#missing[@]}" >> "$LOG" ;;
esac`);
  await promisify(execFile)('bash', [script, 'demo'], {
    env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, LEGION_APT_CACHE: folder, LEGION_APT_MIRRORS: mirrors,
      FOLDER: folder, MIRRORS: mirrors, LOG: log, ...source && { SOURCE: source } },
  });
  return { log: (await readFile(log, 'utf8')).trim().split('\n'), folder: (await readdir(folder)).sort() };
}

const linux = { skip: process.platform !== 'linux' && 'needs bash and the tools of Linux' };

test('a complete cache of Debian packages is installed without the network', linux, async (t) => {
  const { log, folder } = await run(t, { cached: ['a.deb', 'b.deb'], offered: ['a.deb', 'b.deb'] });
  assert.deepEqual(log, ['quick']);
  assert.deepEqual(folder, ['a.deb', 'b.deb']);
});

test('an incomplete cache is completed, from the next mirror when the first is slow', linux, async (t) => {
  const { log, folder } = await run(t, { cached: ['a.deb'], offered: ['a.deb', 'b.deb'] });
  assert.deepEqual(log, [
    'quick', 'curl http://slow.example/ubuntu/pool/b.deb', 'curl http://quick.example/ubuntu/pool/b.deb', 'apt fetches 0',
  ]);
  assert.deepEqual(folder, ['a.deb', 'b.deb']);
});

test('a container, whose sources name no mirrors, asks the one next to the runners first', linux, async (t) => {
  const { log } = await run(t, { cached: [], offered: ['a.deb'], source: 'http://security.ubuntu.com/ubuntu' });
  assert.deepEqual(log, [
    'curl http://azure.archive.ubuntu.com/ubuntu/pool/a.deb', 'curl http://security.ubuntu.com/ubuntu/pool/a.deb', 'apt fetches 0',
  ]);
});
