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
  let arrived = 0;
  const door = { calls: [], down: false, store, reloads: 0, before: async () => {}, answer: () => null };
  const json = (status, value) => new Response(JSON.stringify(value), { status, headers: { 'content-type': 'application/json' } });
  globalThis.localStorage = {
    getItem: (key) => store.get(key) ?? null,
    setItem: (key, value) => store.set(key, String(value)),
    removeItem: (key) => store.delete(key),
  };
  globalThis.window = Object.assign(new EventTarget(), {
    location: { origin: 'http://127.0.0.1:4433', hash: '', reload: () => (door.reloads += 1) },
    document: { visibilityState: 'visible', documentElement: { toggleAttribute() {} } },
  });
  globalThis.fetch = async (url, init) => {
    if (door.down) throw new TypeError('Failed to fetch');
    if (url === '/v1/health') return json(200, { node: 'tower' });
    const bearer = init.headers.Authorization.replace('Bearer ', '');
    const call = { bearer, ...(init.body ? JSON.parse(await new Response(init.body).text()) : { tool: url }) };
    door.calls.push(call);
    await door.before(call);
    const special = door.answer(call);
    if (special) return special;
    if (![OLD, NEW].includes(bearer)) return json(401, { code: 'denied', message: 'Unknown token.' });
    if (call.tool === 'meta.whoami') return json(200, { node: 'tower', principal: bearer, role: 'operator' });
    if (call.tool === 'fs.write') arrived += Buffer.from(call.args.content, 'base64').length;
    return json(200, { size: arrived });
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

/** Drops a file on the page, as a person does. */
function drop(name) {
  const file = new File(['x'], name);
  const dataTransfer = { types: ['Files'], items: [{ kind: 'file', getAsFile: () => file }] };
  window.dispatchEvent(Object.assign(new Event('drop'), { dataTransfer }));
}

const until = async (holds) => {
  while (!(await holds())) await new Promise((resolve) => setTimeout(resolve, 1));
};

for (const [name, leave] of [
  ['forgetting', (link) => link.forget()],
  ['another token', (link) => link.setToken(NEW)],
]) {
  test(`${name} ends the uploads and lets go of the files of whoever was signed in`, async () => {
    await atDoor(known, async (link, door) => {
      link.attachToPage();
      drop('dropped.txt');
      await until(() => link.share.pending());
      const files = [new File([new Uint8Array(5 * 1024 * 1024)], 'film.mkv')];
      const { id } = await link.upload({ machine: 'tower', dir: '~', files });
      await until(() => door.calls.some((call) => call.tool === 'fs.write'));
      await link.transferControl(id, 'pause');

      await leave(link);
      assert.deepEqual(await link.transfers(), []);
      assert.equal(await link.share.pending(), null);
      await link.setToken(NEW);
      await assert.rejects(link.transferControl(id, 'resume'), { code: 'not_found' });
      await until(() => door.calls.some((call) => call.tool === 'fs.remove'));
      const sent = door.calls.filter((call) => call.tool.startsWith('fs.'));
      assert.deepEqual([...new Set(sent.map((call) => call.bearer))], [OLD], 'also what clears up after it');
      assert.deepEqual(await link.transfers(), []);
    });
  });
}

test('files dropped before signing in are still there after it', async () => {
  await atDoor({}, async (link) => {
    link.attachToPage();
    drop('dropped.txt');
    await until(() => link.share.pending());
    await link.setToken(NEW);
    assert.equal((await link.share.pending()).count, 1);
  });
});

/** Holds back what the door answers until `release` is called. */
function holdDoor(door) {
  let release;
  const held = new Promise((resolve) => (release = resolve));
  door.before = () => held;
  return () => {
    door.before = async () => {};
    release();
  };
}

test('a sign-in still waiting when the person forgets this browser signs nobody in', async () => {
  await atDoor(known, async (link, door) => {
    const release = holdDoor(door);
    const asked = assert.rejects(link.setToken(NEW), { code: 'cancelled' });
    await until(() => door.calls.length === 2);
    await link.forget();
    release();
    await asked;
    assert.deepEqual([...door.store], []);
    await assert.rejects(link.call('meta.whoami'), { status: 401 });
  });
});

test('of two sign-ins the later one counts, whichever is answered first', async () => {
  await atDoor({}, async (link, door) => {
    const release = holdDoor(door);
    const first = assert.rejects(link.setToken(OLD), { code: 'cancelled' });
    await until(() => door.calls.length === 2);
    door.before = async () => {};
    await link.setToken(NEW);
    release();
    await first;
    assert.equal(door.store.get('legion.token'), NEW);
    assert.equal(JSON.parse(door.store.get('legion.door')).principal, NEW);
  });
});

test('what was asked as the last person is not answered to the next', async () => {
  await atDoor(known, async (link, door) => {
    const release = holdDoor(door);
    const asked = link.state();
    await until(() => door.calls.length === 2);
    await link.forget();
    release();
    assert.equal((await asked).ready, false);
  });
});

/** What a browser tells every other tab when one of them changes the storage they share. */
function otherTab(door, token) {
  if (token) door.store.set('legion.token', token);
  else door.store.clear();
  window.dispatchEvent(Object.assign(new Event('storage'), { key: 'legion.token', newValue: token }));
}

for (const [name, token] of [
  ['forgetting this browser', null],
  ['another token', NEW],
]) {
  test(`${name} in another tab ends the work of this one and opens it anew`, async () => {
    await atDoor(known, async (link, door) => {
      link.attachToPage();
      drop('dropped.txt');
      await until(() => link.share.pending());
      const release = holdDoor(door);
      const signingIn = assert.rejects(link.setToken(token ? OLD : NEW), { code: 'cancelled' });
      await link.upload({ machine: 'tower', dir: '~', files: [new File(['x'], 'a.txt')] });
      await until(() => door.calls.length === 3);
      otherTab(door, token);
      assert.equal(door.reloads, 1);
      assert.deepEqual(await link.transfers(), []);
      assert.equal(await link.share.pending(), null);
      release();
      await signingIn;
      assert.equal(door.store.get('legion.token'), token ?? undefined);

      const before = door.calls.length;
      await link.call('meta.whoami').catch(() => {});
      assert.deepEqual(door.calls.slice(before).map((call) => call.bearer), token ? [NEW] : []);
    });
  });
}

test('other tabs leave this one alone when its token stays or it had none', async () => {
  await atDoor(known, async (link, door) => {
    link.attachToPage();
    window.dispatchEvent(Object.assign(new Event('storage'), { key: 'legion.settings', newValue: '{}' }));
    otherTab(door, OLD);
    assert.equal(door.reloads, 0);
  });
  await atDoor({}, async (link, door) => {
    link.attachToPage();
    drop('dropped.txt');
    await until(() => link.share.pending());
    otherTab(door, NEW);
    assert.equal(door.reloads, 0);
    assert.equal((await link.share.pending()).count, 1);
    assert.equal((await link.state()).nodes[0].principal, NEW);
  });
});

const cutOff = () => new Response('{"size":', { status: 200, headers: { 'content-type': 'application/json' } });

test('an answer that cannot be read is a lost one, never a success', async () => {
  await atDoor(known, async (link, door) => {
    door.answer = cutOff;
    await assert.rejects(link.call('fs.write', { path: '~/a', content: '' }), { code: 'unreachable' });
    await assert.rejects(link.tools(), { code: 'unreachable' });
    const away = await link.state();
    assert.deepEqual([away.ready, away.nodes[0].reachable], [true, false]);

    door.answer = () => {
      const body = new ReadableStream({ pull: (stream) => stream.error(new DOMException('Stopped.', 'AbortError')) });
      return new Response(body, { status: 200, headers: { 'content-type': 'application/json' } });
    };
    await assert.rejects(link.call('fs.write', { path: '~/a', content: '' }), { code: 'cancelled' });
    // Some browsers call a time limit that ran out the same.
    const signal = AbortSignal.abort(new DOMException('Timed out.', 'TimeoutError'));
    await assert.rejects(link.call('fs.write', { path: '~/a', content: '' }, { signal }), { code: 'unreachable' });

    door.answer = () => new Response('null', { status: 200 });
    assert.equal(await link.call('fs.write', { path: '~/a', content: '' }), null, 'an empty answer is one');
  });
});

test('a small upload whose answer was cut off is looked up before it counts', async () => {
  await atDoor(known, async (link, door) => {
    let written = null;
    door.answer = (call) => {
      if (call.tool === 'fs.write' && written === null) {
        written = call.args.content;
        return cutOff();
      }
      if (call.tool === 'fs.write') return new Response('{"code":"exists","message":"It exists."}', { status: 409 });
      if (call.tool === 'fs.read') return new Response(JSON.stringify({ content: written }));
      if (call.tool === 'fs.stat') return new Response('{"size":1}');
      return null;
    };
    const { id } = await link.upload({ machine: 'tower', dir: '~', files: [new File(['x'], 'a.txt')] });
    const item = async () => (await link.transfers()).find((each) => each.id === id);
    await until(async () => ['done', 'failed'].includes((await item()).state));
    assert.deepEqual([(await item()).state, (await item()).path], ['done', '~/a.txt']);
    assert.ok(door.calls.some((call) => call.tool === 'fs.read'));
  });
});
