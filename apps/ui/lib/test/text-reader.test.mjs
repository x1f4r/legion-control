import assert from 'node:assert/strict';
import test from 'node:test';
import { readReaderSettings, readTextRange, saveReaderSettings, textPage } from '../text-reader.js';

test('text paging keeps byte offsets and rejects gaps, shrinking files, stalled reads and binary data', () => {
  const part = { offset: 0, content: 'ö', size: 5, eof: false };
  assert.deepEqual(textPage(part, 0), { offset: 0, content: 'ö', end: 2, size: 5 });
  assert.throws(() => textPage(part, 1));
  assert.throws(() => textPage(part, 0, 1));
  assert.throws(() => textPage(part, 0, 2, 6), /changed/);
  assert.throws(() => textPage({ ...part, eof: true }, 0, 2, 5), /changed/);
  assert.throws(() => textPage({ ...part, content: '' }, 0));
  assert.throws(() => textPage({ ...part, encoding: 'base64' }, 0), /plain text/);
  assert.equal(textPage({ content: '', size: 0, eof: true }, 0).end, 0);
});

test('a random seek into a UTF-8 character realigns once and keeps the original end', async () => {
  const calls = [];
  const read = async (offset, length) => {
    calls.push([offset, length]);
    const bytes = Buffer.from('🌊abc').subarray(offset, offset + length);
    const encoding = offset === 4 ? 'utf8' : 'base64';
    return { offset, size: 7, length: bytes.length, content: bytes.toString(encoding), encoding, eof: true };
  };
  const page = await readTextRange(read, 1, 7, 7, true);
  assert.deepEqual(page, { offset: 4, end: 7, size: 7, content: 'abc' });
  assert.deepEqual(calls, [[1, 6], [4, 3]]);
  await assert.rejects(readTextRange(read, 1, 7, 7, false), /plain text/);
  assert.equal(calls.length, 3);
  const malformed = async () => ({ encoding: 'base64', content: '???' });
  await assert.rejects(readTextRange(malformed, 1, 7, 7, true), /Could not read/);
});

test('only the last 40 places are remembered, and returning to the top clears a place', () => {
  let raw = 'invalid';
  const storage = { getItem: () => raw, setItem: (_, value) => { raw = value; } };
  assert.equal(readReaderSettings(storage).fontSize, 16);
  for (let i = 0; i < 45; i++) saveReaderSettings(storage, String(i), 20, 0.6);
  assert.equal(readReaderSettings(storage).positions.length, 40);
  saveReaderSettings(storage, '44', 20, 0);
  assert.equal(readReaderSettings(storage).positions.length, 39);
  assert.deepEqual(readReaderSettings(storage).positions[0], { key: '43', progress: 0.6 });
  assert.equal(readReaderSettings(storage).fontSize, 20);
  assert.doesNotThrow(() => saveReaderSettings(null, 'test', 20, 0.5));
  assert.deepEqual(readReaderSettings(null), { fontSize: 16, positions: [] });
});

test('text paging accepts growing logs and uses returned bytes for virtual files', () => {
  const part = { offset: 4, content: 'abc', size: 12, eof: false };
  assert.equal(textPage(part, 4, 3, 8).size, 12);
  assert.equal(textPage({ ...part, size: 7 }, 4, 3, 7).size, 8);
  assert.equal(textPage({ ...part, size: 5, eof: true }, 4, 3, 5).size, 7);
  const virtual = { content: 'Öl', size: 0, eof: true };
  assert.deepEqual(textPage(virtual, 0), { content: 'Öl', offset: 0, end: 3, size: 3 });
  assert.equal(textPage({ ...virtual, eof: false }, 0).size, 4);
  assert.throws(() => textPage({ offset: 4, content: '', size: 0, eof: true }, 4, 3, 10), /changed/);
});
