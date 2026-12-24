import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import test from 'node:test';
import { MANIFEST, readSnapshot, restore, save, thirdPartyBuilds, touchesCrates } from '../scripts/ci-snapshot.mjs';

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
  fs.writeFileSync(at(MANIFEST), JSON.stringify({ 'kept/one.rs': 'how it was written down before' }));
  assert.ok(restore(root).includes('kept/one.rs'), 'a snapshot of another kind says nothing about any file');
  assert.equal(YEAR(at('kept/one.rs')), now);
});

test('a file keeps the time of its last change from one snapshot to the next', (t) => {
  // What the first run compiled and the second had no use for must look out of date to the third.
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'legion-snapshot-'));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const at = file => path.join(root, file);
  const git = (...args) => execFileSync('git', args, { cwd: root, stdio: 'pipe' });
  git('init', '-q');
  for (const file of ['one/kept.rs', 'one/edited.rs', 'two/kept.rs', 'two/gone.rs']) {
    fs.mkdirSync(path.dirname(at(file)), { recursive: true });
    fs.writeFileSync(at(file), file);
  }
  git('add', '-A');
  save(root);
  const second = Date.parse('2024-02-02T00:00:00Z');
  const third = Date.parse('2024-03-03T00:00:00Z');
  const times = () => Object.fromEntries(['one', 'one/kept.rs', 'one/edited.rs', 'two', 'two/kept.rs']
    .map(file => [file, fs.statSync(at(file)).mtime.toISOString().slice(0, 10)]));

  fs.writeFileSync(at('one/edited.rs'), 'other');
  fs.rmSync(at('two/gone.rs'));
  git('add', '-u');
  assert.deepEqual(restore(root, second), ['one/edited.rs', 'two/gone.rs']);
  const then = { one: '2024-02-02', 'one/kept.rs': '2001-01-01', 'one/edited.rs': '2024-02-02', two: '2024-02-02', 'two/kept.rs': '2001-01-01' };
  assert.deepEqual(times(), then);
  save(root);
  assert.deepEqual(restore(root, third), []);
  assert.deepEqual(times(), then);
  fs.writeFileSync(at('one/kept.rs'), 'other as well');
  git('add', '-u');
  assert.deepEqual(restore(root, third), ['one/kept.rs']);
  assert.deepEqual(times(), { ...then, one: '2024-03-03', 'one/kept.rs': '2024-03-03' });
});

test('a pull request keeps its own build once the crates have changed', (t) => {
  for (const file of ['crates/legion-os/src/lib.rs', 'crates/legion-cli/tests/fleet.rs', 'Cargo.lock', 'Cargo.toml', '.cargo/config.toml', 'rust-toolchain.toml']) {
    assert.ok(touchesCrates(['README.md', file]), file);
  }
  assert.ok(!touchesCrates(['apps/ui/app.js', 'apps/legion-app/src-tauri/Cargo.toml', 'docs/crates/one.md', '.github/workflows/checks.yml']));

  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'legion-snapshot-'));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  assert.equal(thirdPartyBuilds(root), 0);
  for (const build of ['serde/0a', 'serde/0b', 'tokio/0c', 'legion-os/0d', 'legion-snapshot']) {
    fs.mkdirSync(path.join(root, 'target/debug/build', build), { recursive: true });
  }
  assert.equal(thirdPartyBuilds(root), 3);
});
