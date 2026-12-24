import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import test from 'node:test';
import { MANIFEST, readSnapshot, restore, save } from '../scripts/ci-snapshot.mjs';

const YEAR = file => fs.statSync(file).mtime.getUTCFullYear();

test('a checkout keeps today\'s date only on what changed since the snapshot', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'legion-snapshot-'));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const at = file => path.join(root, file);
  const write = (file, text) => {
    fs.mkdirSync(path.dirname(at(file)), { recursive: true });
    fs.writeFileSync(at(file), text);
  };
  const git = (...args) => execFileSync('git', args, { cwd: root, stdio: 'pipe' });
  git('init', '-q');
  assert.equal(restore(root), null, 'nothing to start from');

  // A checkout that is older than what main compiled in the meantime.
  const early = new Date('2020-01-01T00:00:00Z');
  for (const file of ['kept/one.rs', 'edited/one.rs', 'edited/two.rs', 'shrunk/one.rs', 'shrunk/two.rs', 'top.toml']) write(file, file);
  git('add', '-A');
  save(root, { GITHUB_REF: 'refs/heads/main', GITHUB_SHA: '0123456789abcdef' });
  assert.ok(fs.existsSync(at(MANIFEST)));
  assert.equal(readSnapshot(root).from, 'main 0123456789ab');

  write('edited/one.rs', 'other');
  write('grown/new.rs', 'new');
  fs.rmSync(at('shrunk/two.rs'));
  git('add', '-A', '--', 'edited', 'grown', 'shrunk');
  for (const each of ['edited/one.rs', 'edited', 'grown/new.rs', 'grown', 'shrunk']) fs.utimesSync(at(each), early, early);
  assert.deepEqual(restore(root), ['edited/one.rs', 'grown/new.rs', 'shrunk/two.rs']);

  const now = new Date().getUTCFullYear();
  for (const file of ['kept', 'kept/one.rs', 'edited/two.rs', 'shrunk/one.rs', 'top.toml']) assert.equal(YEAR(at(file)), 2001, file);
  // A build script that watches a directory has to run again when a file in it came or went.
  for (const file of ['edited', 'edited/one.rs', 'grown', 'grown/new.rs', 'shrunk']) assert.equal(YEAR(at(file)), now, file);

  write('.gitattributes', '*.rs text eol=crlf');
  git('add', '.gitattributes');
  assert.ok(restore(root).includes('kept/one.rs'), 'the same content can be written out in another way now');
  assert.equal(YEAR(at('kept/one.rs')), now);

  save(root);
  assert.deepEqual(restore(root), []);
  assert.equal(YEAR(at('kept/one.rs')), 2001);
  fs.writeFileSync(at(MANIFEST), JSON.stringify({ 'kept/one.rs': 'how it was written down before' }));
  assert.ok(restore(root).includes('kept/one.rs'), 'a snapshot of another kind says nothing about any file');
  assert.equal(YEAR(at('kept/one.rs')), now);
});
