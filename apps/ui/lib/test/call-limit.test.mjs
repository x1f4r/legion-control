import assert from 'node:assert/strict';
import test from 'node:test';

import { createMockLink } from '../../link/mock.js';
import { limitOf, withLimits } from '../call-limit.js';
import { plainErrorMessage } from '../errors.js';

const MINUTE = 60_000;

/** A link that never answers, and only ends a call that is given up on. */
function silentLink() {
  const aborted = [];
  const wait = (what, signal) =>
    new Promise((_, reject) => {
      if (signal?.aborted) reject({ code: 'cancelled' });
      signal?.addEventListener('abort', () => {
        aborted.push(what);
        reject({ code: 'cancelled' });
      });
    });
  return {
    aborted,
    call: (tool, _args, options) => wait(tool, options?.signal),
    contentUrl: ({ signal }) => wait('contentUrl', signal),
    tools: ({ signal }) => wait('tools', signal),
  };
}

test('a machine that never answers ends every call at some time, and the call is called off', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const raw = silentLink();
  const link = withLimits(raw);
  const ends = new Map();
  const ask = (name, promise) => promise.catch((error) => ends.set(name, error));
  const on = { on: 'pi' };
  ask('question', link.call('fs.list', { path: '~' }, on));
  ask('change', link.call('fav.add', {}, on));
  ask('tools', link.tools(on));
  ask('contentUrl', link.contentUrl({ machine: 'pi', path: '/a' }));
  ask('remove', link.call('fs.remove', { path: '/a' }, on));
  ask('unheard of', link.call('fs.polish', {}, on));
  ask('copy', link.call('fs.copy', { from: '/a', to: '/b/a' }, on));
  ask('streaming', link.call('fs.list', {}, { ...on, onEvent() {} }));
  const settle = () => new Promise((done) => setImmediate(done));

  t.mock.timers.tick(30_000);
  await settle();
  assert.deepEqual([...ends.keys()].sort(), ['change', 'contentUrl', 'question', 'tools']);
  for (const error of ends.values()) assert.deepEqual([error.code, error.machine], ['timeout', 'pi']);
  assert.equal(plainErrorMessage(ends.get('question')), 'pi took too long.');
  assert.match(plainErrorMessage(ends.get('change')), /not known whether that worked/);

  t.mock.timers.tick(15 * MINUTE);
  await settle();
  assert.deepEqual([...ends.keys()].slice(4).sort(), ['remove', 'unheard of']);
  assert.deepEqual(raw.aborted.sort(), ['contentUrl', 'fav.add', 'fs.list', 'fs.polish', 'fs.remove', 'tools']);
});

test('a connection that breaks during a change leaves open what came of it', async () => {
  const broken = { code: 'unreachable', machine: 'pi', message: 'The connection to pi ended. The outcome of the call is unknown.' };
  const ask = (tool, args, error, options) =>
    withLimits({ call: () => Promise.reject(error) })
      .call(tool, args, { on: 'pi', ...options })
      .then(assert.fail, (e) => [e.code, Boolean(e.unsure)]);
  const open = ['timeout', true];
  assert.deepEqual(await ask('fs.move', { from: '/a/x', to: '/a/y' }, broken), open);
  assert.deepEqual(await ask('exec.run', { cmd: 'ls' }, broken, { onEvent() {} }), open);
  // Nothing was sent, nothing was to be changed, or the machine itself said so.
  assert.deepEqual(await ask('fs.mkdir', {}, { ...broken, details: { sent: false } }), ['unreachable', false]);
  assert.deepEqual(await ask('fs.list', {}, broken), ['unreachable', false]);
  assert.deepEqual(await ask('meta.update', { dry_run: true }, broken), ['unreachable', false]);
  assert.deepEqual(await ask('proj.pull', {}, { ...broken, details: { git: 'no route' } }), ['unreachable', false]);
  assert.deepEqual(await ask('svc.restart', {}, { code: 'timeout', message: 'It did not finish within 90 seconds.' }), ['timeout', false]);
});

test('a screen that gives up earlier ends its call then', async () => {
  const raw = silentLink();
  const link = withLimits(raw);
  const given = new AbortController();
  const asked = link.call('fs.list', {}, { on: 'pi', signal: given.signal }).catch((error) => error.code);
  given.abort();
  assert.equal(await asked, 'cancelled');
  assert.equal(await link.call('fs.list', {}, { signal: given.signal, on: 'pi' }).catch((e) => e.code), 'cancelled');
});

test('only these tools may take longer than a moment', async () => {
  // A new one is waited for 15 minutes until someone decides here: small ones belong to the lists.
  const tools = (await createMockLink('').tools({ on: 'tower' })).map((tool) => tool.name);
  const withLimit = (ms) => tools.filter((tool) => limitOf(tool, { from: '/a/x', to: '/b/x' }) === ms).sort();
  assert.equal(withLimit(0).join(' '), 'exec.run fs.copy fs.move fs.transfer proj.pull proj.run');
  assert.equal(
    withLimit(15 * MINUTE).join(' '),
    'agent.add agent.list agent.remove custom.free_the_gpu fleet.add fleet.discover fleet.install fleet.sync ' +
      'fs.find fs.grep fs.hash fs.remove fs.thumb job.start meta.doctor meta.update power.restart power.shutdown power.sleep ' +
      'power.wake proj.discover proj.status site.publish svc.restart svc.start svc.stop sync.now sync.remove update.publish',
  );
  assert.equal(limitOf('fs.move', { from: '/a/x', to: '/a/y' }), 30_000);
  assert.equal(limitOf('fs.transfer', { from: '/a', to: 'pi:/a', background: true }), 30_000);
});
