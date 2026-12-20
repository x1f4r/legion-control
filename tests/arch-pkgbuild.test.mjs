import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';

const repository = path.resolve(import.meta.dirname, '..');

function optdepends(rel) {
  const text = fs.readFileSync(path.join(repository, rel), 'utf8').replace(/\r\n/g, '\n');
  const block = text.match(/^optdepends=\(\n([\s\S]*?)^\)/m);
  assert.ok(block, `${rel} has an optdepends=( ... ) block`);
  return [...block[1].matchAll(/'([^':]+):/g)].map((match) => match[1]);
}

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
