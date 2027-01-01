// Who the browser door is signed in as: trying a token, changing it and forgetting it.

import assert from 'node:assert/strict';
import test from 'node:test';
import { createHttpLink } from '../../link/http.js';

const OLD = 'lgn_old';
const NEW = 'lgn_new';

/** A door that knows both tokens. `door.calls` lists what reached it, `door.down` loses it all. */
async function atDoor(stored, run) {
  const before = { fetch: globalThis.fetch, localStorage: globalThis.localStorage, window: globalThis.window };
  const store = new Map(Object.entries(stored));
  const door = { calls: [], down: false, store, before: async () => {} };
  const json = (status, value) => new Response(JSON.stringify(value), { status, headers: { 'content-type': 'application/json' } });
  globalThis.localStorage = {
    getItem: (key) => store.get(key) ?? null,
    setItem: (key, value) => store.set(key, String(value)),
    removeItem: (key) => store.delete(key),
  };
  globalThis.window = { location: { origin: 'http://127.0.0.1:4433' } };
  globalThis.fetch = async (url, init) => {
    if (door.down) throw new TypeError('Failed to fetch');
    if (url === '/v1/health') return json(200, { node: 'tower' });
    const bearer = init.headers.Authorization.replace('Bearer ', '');
    const call = { bearer, ...JSON.parse(await new Response(init.body).text()) };
    door.calls.push(call);
    await door.before(call);
    if (![OLD, NEW].includes(bearer)) return json(401, { code: 'denied', message: 'Unknown token.' });
    if (call.tool === 'meta.whoami') return json(200, { node: 'tower', principal: bearer, role: 'operator' });
    return json(200, call.tool === 'fs.write' ? { size: 2 * 1024 * 1024 } : {});
  };
  try {
    await run(createHttpLink({ retryDelayMs: 0 }), door);
  } finally {
    for (const [name, value] of Object.entries(before)) {
      if (value === undefined) delete globalThis[name];
      else globalThis[name] = value;
    }
  }
}

const known = { 'legion.token': OLD, 'legion.door': JSON.stringify({ node: 'tower', principal: OLD }) };

test('a new token is taken only once it signed in, and the last one stays until then', async () => {
  await atDoor(known, async (link, door) => {
    door.down = true;
    await assert.rejects(link.setToken(NEW), { code: 'unreachable' });
    assert.equal(door.store.get('legion.token'), OLD);
    const away = await link.state();
    assert.deepEqual([away.ready, away.nodes[0].principal, away.nodes[0].reachable], [true, OLD, false]);
    assert.equal((await link.setToken(OLD)).ready, true, 'the token it holds opens what it last knew');

    door.down = false;
    await assert.rejects(link.setToken('lgn_wrong'), { code: 'denied' });
    assert.deepEqual(Object.fromEntries(door.store), known, 'a wrong one costs nothing');

    door.before = async () => assert.equal(door.store.get('legion.token'), OLD);
    assert.equal((await link.setToken(NEW)).nodes[0].principal, NEW);
    assert.equal(door.store.get('legion.token'), NEW);
    assert.equal(JSON.parse(door.store.get('legion.door')).principal, NEW);
  });
});

test('an answer that comes after forgetting leaves nothing behind', async () => {
  await atDoor(known, async (link, door) => {
    let answer;
    const held = new Promise((resolve) => (answer = resolve));
    door.before = () => held;
    const asked = link.state();
    while (door.calls.length < 2) await new Promise(setImmediate);
    await link.forget();
    answer();
    await asked;
    assert.deepEqual([...door.store], []);
  });
});
