import assert from 'node:assert/strict';
import test from 'node:test';

import { followTransfers } from '../transfers.js';

test('a late first read never replaces what has happened since', async () => {
  const answers = [];
  const shown = [];
  let tell;
  const link = {
    transfers: () => new Promise((resolve) => answers.push(resolve)),
    onTransferEvent(listener) {
      tell = listener;
      return () => {
        tell = () => {};
      };
    },
  };
  const following = followTransfers(link, (list) => shown.push(list[0]));
  tell(['done']);
  answers[0](['sending']);
  await new Promise(setImmediate);
  assert.deepEqual(shown, ['done', 'done']);

  following.read();
  answers[1](['tried again']);
  await new Promise(setImmediate);
  assert.equal(shown.at(-1), 'tried again');

  following.read();
  following.stop();
  answers[2](['too late']);
  await new Promise(setImmediate);
  assert.equal(shown.at(-1), 'tried again');
});
