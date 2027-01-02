import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';

const repository = path.resolve(import.meta.dirname, '..');

function list(rel, name) {
  const text = fs.readFileSync(path.join(repository, rel), 'utf8').replace(/\r\n/g, '\n');
  const block = text.match(new RegExp(`^${name}=\\(\\n([\\s\\S]*?)^\\)`, 'm'));
  assert.ok(block, `${rel} has a ${name}=( ... ) block`);
  return [...block[1].matchAll(/^\s*'([^':]+)/gm)].map((match) => match[1]);
}

const optdepends = (rel) => list(rel, 'optdepends');

test('both Arch node packages offer the same optional dependencies', () => {
  assert.deepEqual(
    optdepends('packaging/arch/legion-bin/PKGBUILD'),
    optdepends('packaging/arch/PKGBUILD'),
  );
});

test('the Arch node packages offer polkit, which logind needs to answer the power tools', () => {
  // Without polkit, logind answers "Access denied" to an unprivileged account, sudo or not.
  for (const rel of ['packaging/arch/PKGBUILD', 'packaging/arch/legion-bin/PKGBUILD']) {
    assert.ok(optdepends(rel).includes('polkit'), rel);
  }
});

test('the Arch app package brings the audio output that WebKitGTK stops without', () => {
  const depends = list('packaging/arch/legion-app/PKGBUILD', 'depends');
  assert.ok(depends.includes('gst-plugins-good'));
  assert.ok(optdepends('packaging/arch/legion-app/PKGBUILD').includes('gst-libav'));
});

test('the Arch app launcher takes files, as the one of the Debian package does', () => {
  const exec = (rel) =>
    fs.readFileSync(path.join(repository, rel), 'utf8').match(/^Exec=\S+(.*?)\r?$/m)?.[1];
  assert.equal(exec('apps/legion-app/src-tauri/linux/legion-app.desktop'), ' %F');
  assert.equal(exec('packaging/arch/legion-app/PKGBUILD'), ' %F');
});
