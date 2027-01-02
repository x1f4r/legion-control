// Every test has its own server and browser context, so they can run side by side. They spend much
// of their time waiting for a page, so more of them than a hosted runner has cores keep it busy.
import { suite } from 'node:test';

suite('Legion UI', { concurrency: 6 }, async () => {
  await import('./browser.test.mjs');
});
