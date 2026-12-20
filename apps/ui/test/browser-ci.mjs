// Each case creates an isolated browser and server. Bound parallelism on hosted runners.
import { suite } from 'node:test';

suite('Legion UI', { concurrency: 2 }, async () => {
  await import('./browser.test.mjs');
});
