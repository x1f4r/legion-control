import assert from 'node:assert/strict';
import test from 'node:test';

import { cameraProblem, frameSize, hasCamera, lumaBase64, openCamera } from '../camera.js';

test('a camera counts only when the page may use one and one is there', async () => {
  const nav = (kinds) => ({
    mediaDevices: { getUserMedia() {}, enumerateDevices: async () => kinds.map((kind) => ({ kind })) },
  });
  assert.equal(await hasCamera({}), false);
  assert.equal(await hasCamera({ mediaDevices: {} }), false);
  assert.equal(await hasCamera(nav(['audioinput'])), false);
  assert.equal(await hasCamera(nav(['audioinput', 'videoinput'])), true);
  assert.equal(
    await hasCamera({ mediaDevices: { getUserMedia() {}, enumerateDevices: async () => Promise.reject(new Error('no')) } }),
    false,
  );
});

test('pictures are made small and grey for reading', () => {
  assert.deepEqual(frameSize(1920, 1080), [960, 540]);
  assert.deepEqual(frameSize(480, 640), [480, 640]);
  const pixels = new Uint8ClampedArray([255, 255, 255, 255, 0, 0, 0, 255, 255, 0, 0, 255]);
  assert.deepEqual([...Buffer.from(lumaBase64(pixels), 'base64')], [255, 0, 76]);
  const large = new Uint8ClampedArray(960 * 720 * 4).fill(128);
  assert.equal(Buffer.from(lumaBase64(large), 'base64').length, 960 * 720);
});

test('a chosen camera that is gone gives way to any other, a refusal does not', async () => {
  const asked = [];
  const media = (name) => ({
    async getUserMedia({ video }) {
      asked.push(video.deviceId?.exact || 'any');
      if (video.deviceId) throw Object.assign(new Error(name), { name });
      return 'stream';
    },
  });
  assert.equal(await openCamera('old', media('OverconstrainedError')), 'stream');
  assert.deepEqual(asked, ['old', 'any']);
  await assert.rejects(openCamera('old', media('NotAllowedError')), { name: 'NotAllowedError' });
});

test('a camera that does not start says what to do about it', () => {
  assert.match(cameraProblem({ name: 'NotAllowedError' }, 'MacIntel'), /System Settings/);
  assert.match(cameraProblem({ name: 'NotAllowedError' }, 'Win32'), /desktop apps/);
  assert.match(cameraProblem({ name: 'NotReadableError' }), /Another app/);
  assert.match(cameraProblem({ name: 'NotFoundError' }), /No camera/);
  assert.equal(cameraProblem(null), 'The camera did not start.');
});
