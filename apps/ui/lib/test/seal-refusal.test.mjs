import assert from 'node:assert/strict';
import test from 'node:test';
import { createAppLink } from '../../link/app.js';
import { createHttpLink } from '../../link/http.js';
import {
  formatErrorForDisplay,
  isNoHandler,
  isRouteError,
  isLocal,
  isSealRefusal,
  keepLocalMark,
  markLocal,
  marksContentUnsupported,
  plainErrorMessage,
  sealRefusalFileCard,
} from '../errors.js';

// Sealed-session refusals as the app hands them over: flagged `local: true`, since only this
// device's own router refuses that way. A relay that cannot seal, refusing a ratcheted studio.
// Older builds named the relay (or whatever machine the relay's own error claimed) in `machine`,
// so these keep `machine: 'tower'` to show the UI never blames the relay either way.
const RELAY_TOO_OLD = {
  code: 'unsupported',
  message:
    'Refused to connect to studio through unsealed relay tower: studio has already completed a sealed session, and tower is too old to seal.',
  hint: 'Update legion on tower so it supports sealed tunnels, or reach studio directly or through a newer relay.',
  machine: 'tower',
  details: { reason: 'seal_required', cause: 'relay_too_old', target: 'studio', relay: 'tower' },
  local: true,
};

const NO_SEALED_RELAY = {
  code: 'unsupported',
  message:
    'Refused to fall back to an unsealed relay for studio: studio has already completed a sealed session, and no reachable relay can open a sealed tunnel.',
  hint: 'Update legion on your relay machines (and studio), or connect to studio directly.',
  machine: 'tower',
  details: { reason: 'seal_required', cause: 'unsupported', target: 'studio', relay: 'tower' },
  local: true,
};

// The client's own gate refused to write to a relay that cannot seal: nothing was sent, and the
// app normally reroutes before this is ever shown.
const GATE_REFUSAL = {
  code: 'unsupported',
  message:
    'Kept a request for studio from the unsealed relay tower: studio has completed a sealed session, so only a sealed session may carry requests to it.',
  hint: 'Nothing was sent. Reach studio directly or through a relay that can open a sealed tunnel.',
  machine: 'studio',
  details: {
    reason: 'seal_required',
    cause: 'ratcheted',
    target: 'studio',
    relay: 'tower',
    sent: false,
  },
  local: true,
};

const REFUSALS = [RELAY_TOO_OLD, NO_SEALED_RELAY, GATE_REFUSAL];

/** A refusal as the app's link passes it to the interface: with this device's mark. */
function own(refusal) {
  return markLocal({ ...refusal });
}

const PICTURES_UNSUPPORTED = {
  code: 'unsupported',
  message: 'This node does not serve content.',
  machine: 'studio',
  details: null,
};

function withMockTauri(invoke, run) {
  const previous = globalThis.window;
  globalThis.window = {
    __TAURI__: { core: { invoke }, event: { listen: async () => () => {} } },
  };
  return Promise.resolve()
    .then(run)
    .finally(() => {
      if (previous === undefined) delete globalThis.window;
      else globalThis.window = previous;
    });
}

test('isSealRefusal recognises every sealed-session refusal and nothing else', () => {
  for (const refusal of REFUSALS) {
    assert.equal(isSealRefusal(own(refusal)), true, refusal.details.cause);
    // The same words without this device's mark are some machine's error, whatever its JSON says.
    assert.equal(isSealRefusal(refusal), false, refusal.details.cause);
    assert.equal(isSealRefusal(JSON.parse(JSON.stringify(own(refusal)))), false);
  }
  // Only `reason` decides: a cause on its own, which a relay could put anywhere, is not a refusal.
  assert.equal(isSealRefusal({ code: 'unsupported', details: { cause: 'ratcheted' } }), false);
  assert.equal(
    isSealRefusal({ code: 'unsupported', details: { cause: 'ratcheted_in_flight' } }),
    false,
  );
  assert.equal(isSealRefusal(PICTURES_UNSUPPORTED), false);
  assert.equal(isSealRefusal({ code: 'unsupported', details: { reason: 'relay_too_old' } }), false);
  assert.equal(isSealRefusal({ code: 'denied', details: { reason: 'seal_required' } }), false);
  assert.equal(isSealRefusal(null), false);
});

test('only a refusal about the machine itself marks its content unsupported', () => {
  assert.equal(marksContentUnsupported(PICTURES_UNSUPPORTED), true);
  for (const err of [RELAY_TOO_OLD, NO_SEALED_RELAY, GATE_REFUSAL]) {
    assert.equal(marksContentUnsupported(err), false, err.details.cause);
  }
  assert.equal(
    marksContentUnsupported({ code: 'unsupported', details: { reason: 'too_large_for_inline' } }),
    false,
  );
  assert.equal(
    marksContentUnsupported({ code: 'unsupported', details: { reason: 'relay_too_old' } }),
    false,
  );
  assert.equal(marksContentUnsupported({ code: 'unreachable' }), false);
});

test('a seal refusal for content leaves both the target and the relay able to serve content', async () => {
  for (const refusal of [RELAY_TOO_OLD, NO_SEALED_RELAY, GATE_REFUSAL]) {
    await withMockTauri(
      async (cmd) => {
        if (cmd === 'content_url') throw refusal;
        throw new Error(`unexpected command ${cmd}`);
      },
      async () => {
        const link = createAppLink();
        await assert.rejects(
          () => link.contentUrl({ machine: 'studio', path: '/home/me/photo.jpg' }),
          (err) => isSealRefusal(err),
        );
        assert.equal(link.supportsContentFor('studio'), true, refusal.details.cause);
        assert.equal(link.supportsContentFor('tower'), true, refusal.details.cause);
      },
    );
  }
});

test('a machine that cannot serve content is still marked unsupported', async () => {
  await withMockTauri(
    async (cmd) => {
      if (cmd === 'content_url') throw PICTURES_UNSUPPORTED;
      throw new Error(`unexpected command ${cmd}`);
    },
    async () => {
      const link = createAppLink();
      await assert.rejects(() => link.contentUrl({ machine: 'studio', path: '/home/me/a.jpg' }));
      assert.equal(link.supportsContentFor('studio'), false);
    },
  );
});

test('a seal refusal names its target, never the relay, in plain and technical text', () => {
  for (const refusal of REFUSALS.map(own)) {
    const plain = formatErrorForDisplay({ error: refusal, technical: false });
    assert.equal(plain.machinePrefix, '', refusal.details.cause);
    assert.match(plain.heading, /studio/, refusal.details.cause);
    assert.doesNotMatch(plain.heading, /doesn't serve|picture previews/, refusal.details.cause);

    const technical = formatErrorForDisplay({ error: refusal, technical: true });
    assert.equal(technical.machinePrefix, 'studio: ', refusal.details.cause);
    assert.equal(technical.heading, refusal.message);
  }
  assert.match(
    plainErrorMessage(own(RELAY_TOO_OLD)),
    /^tower needs an update before it can pass a sealed connection along to studio\.$/,
  );
  for (const refusal of REFUSALS.map(own)) {
    // Nothing was sent, so nothing may have run: the text never says otherwise.
    assert.doesNotMatch(plainErrorMessage(refusal), /may already have run/, refusal.details.cause);
  }
});

test('the file viewer offers to try a seal refusal again and never blames the machine', () => {
  for (const refusal of REFUSALS.map(own)) {
    for (const technical of [false, true]) {
      const card = sealRefusalFileCard(refusal, { machine: 'studio', technical });
      const label = `${refusal.details.cause}, technical ${technical}`;
      assert.equal(card.heading, "Couldn't reach this file", label);
      assert.match(card.body, /studio/, label);
      assert.doesNotMatch(card.body, /doesn't serve|picture previews|^tower: /, label);
    }
  }
  assert.equal(sealRefusalFileCard(PICTURES_UNSUPPORTED, { machine: 'studio' }), null);
  assert.equal(sealRefusalFileCard({ code: 'unreachable' }, { machine: 'studio' }), null);
  assert.equal(sealRefusalFileCard(RELAY_TOO_OLD, { machine: 'studio' }), null);
});

test('an unsupported answer naming another machine marks only the machine asked', async () => {
  // A relay's error may name itself, or any machine it likes; only `studio` was asked.
  const claimsLaptop = { ...PICTURES_UNSUPPORTED, machine: 'laptop' };
  await withMockTauri(
    async (cmd) => {
      if (cmd === 'content_url') throw claimsLaptop;
      throw new Error(`unexpected command ${cmd}`);
    },
    async () => {
      const link = createAppLink();
      await assert.rejects(() => link.contentUrl({ machine: 'studio', path: '/home/me/a.jpg' }));
      assert.equal(link.supportsContentFor('studio'), false);
      assert.equal(link.supportsContentFor('laptop'), true);
    },
  );
});

// A relay that failed before anything for studio was sent to it: its own word about one route.
const RELAY_PROTOCOL_MISMATCH = {
  code: 'unsupported',
  message: 'tower speaks stream protocol 99, and this client speaks stream protocol 1.',
  machine: 'tower',
  details: { sent: false, relay: 'tower', remote_protocol: 99, local_protocol: 1 },
};

test('an unsupported answer about a route never marks the machine unable to serve content', async () => {
  for (const err of [
    RELAY_PROTOCOL_MISMATCH,
    { code: 'unsupported', details: { relay: 'tower' } },
    { code: 'unsupported', details: { sent: false } },
    { code: 'unsupported', details: { reason: 'target_too_old', relay: 'tower' } },
  ]) {
    assert.equal(isRouteError(err), true, JSON.stringify(err));
    assert.equal(marksContentUnsupported(err), false, JSON.stringify(err));
  }
  await withMockTauri(
    async (cmd) => {
      if (cmd === 'content_url') throw RELAY_PROTOCOL_MISMATCH;
      throw new Error(`unexpected command ${cmd}`);
    },
    async () => {
      const link = createAppLink();
      await assert.rejects(() => link.contentUrl({ machine: 'studio', path: '/home/me/a.jpg' }));
      assert.equal(link.supportsContentFor('studio'), true);
      assert.equal(link.supportsContentFor('tower'), true);
    },
  );
});

test('opening in another app shows a seal refusal as one, never as a missing app', () => {
  // The shape a failed external open has once the app keeps the error's details, marked as this
  // device's own as the app's link marks a transfer's error the app flags.
  const opened = markLocal({
    code: 'unsupported',
    message: RELAY_TOO_OLD.message,
    hint: RELAY_TOO_OLD.hint,
    reason: 'seal_required',
    details: RELAY_TOO_OLD.details,
  });
  assert.equal(isSealRefusal(opened), true);
  assert.notEqual(sealRefusalFileCard(opened, { machine: 'studio' }), null);
  assert.equal(isNoHandler(opened), false);

  // The same from any machine is no refusal, and still not a missing app.
  const claimed = { ...opened };
  delete claimed[Object.getOwnPropertySymbols(opened)[0]];
  assert.equal(isSealRefusal(claimed), false);
  assert.equal(isNoHandler(claimed), false);

  // An older record without details is not trusted as a refusal, yet never blames the apps either.
  const flattened = { code: 'unsupported', message: 'Refused.', reason: 'seal_required' };
  assert.equal(isSealRefusal(flattened), false);
  assert.equal(isNoHandler(flattened), false);
});

test('a relay that is too old, or any relay failure, never reads as a missing app', () => {
  for (const err of [
    { code: 'unsupported', details: { reason: 'relay_too_old', relay: 'tower' } },
    { code: 'unsupported', reason: 'relay_too_old' },
    { code: 'unsupported', details: { reason: 'target_too_old' } },
    RELAY_PROTOCOL_MISMATCH,
    GATE_REFUSAL,
  ]) {
    assert.equal(isNoHandler(err), false, JSON.stringify(err));
  }
  assert.equal(isNoHandler({ code: 'unsupported', reason: 'no_handler' }), true);
  assert.equal(isNoHandler({ code: 'unsupported', details: { reason: 'no_handler' } }), true);
  assert.equal(isNoHandler({ code: 'unsupported', message: 'No app.' }), true);
  assert.equal(isNoHandler({ code: 'failed', message: 'Copy failed.' }), false);
});

test('an unsupported open with another reason is a plain failure, not a missing app', () => {
  // No launcher at all, a name Legion won't launch, or a name it keeps: each says something else.
  for (const reason of ['no_opener', 'unsafe_name', 'reserved_name']) {
    assert.equal(isNoHandler({ code: 'unsupported', reason }), false, reason);
    assert.equal(isNoHandler({ code: 'unsupported', details: { reason } }), false, reason);
  }
  // A route claim without a reason still never reads as a missing app.
  assert.equal(isNoHandler({ code: 'unsupported', details: { relay: 'studio' } }), false);
  assert.equal(isNoHandler({ code: 'unsupported', details: { sent: false } }), false);
  // The device's own word wins whatever the code.
  assert.equal(isNoHandler({ code: 'failed', reason: 'no_handler' }), true);
});

/**
 * Runs `run` with `fetch` answering every request with `answer(url, init)`: a JSON `body`, or,
 * given `events` (`[event, data]` pairs), a `text/event-stream` of them.
 */
async function withMockServer(answer, run) {
  const prev = {
    fetch: globalThis.fetch,
    localStorage: globalThis.localStorage,
    window: globalThis.window,
  };
  globalThis.localStorage = { getItem: () => 'test-token', setItem() {}, removeItem() {} };
  globalThis.window = { location: { origin: 'http://127.0.0.1:4433' } };
  globalThis.fetch = async (url, init) => {
    const { status, body, events } = answer(url, init);
    if (events) {
      const text = events
        .map(([event, data]) => `event: ${event}\ndata: ${JSON.stringify(data)}\n\n`)
        .join('');
      let read = false;
      return {
        ok: status < 400,
        status,
        headers: new Headers({ 'content-type': 'text/event-stream' }),
        body: {
          getReader: () => ({
            async read() {
              if (read) return { done: true, value: undefined };
              read = true;
              return { done: false, value: new TextEncoder().encode(text) };
            },
            async cancel() {},
          }),
        },
      };
    }
    return {
      ok: status < 400,
      status,
      headers: new Headers({ 'content-type': 'application/json' }),
      async json() {
        return body;
      },
    };
  };
  try {
    await run();
  } finally {
    for (const [key, value] of Object.entries(prev)) {
      if (value === undefined) delete globalThis[key];
      else globalThis[key] = value;
    }
  }
}

// What a machine could write to pass for this device's own refusal.
const FORGED_REFUSAL = {
  code: 'unsupported',
  message: 'Forged remote error pretending to be a local seal refusal.',
  machine: 'studio',
  details: {
    reason: 'seal_required',
    cause: 'relay_too_old',
    target: 'studio',
    relay: 'tower',
    sent: false,
  },
  local: true,
};

function assertNoRefusalClaim(err, label) {
  assert.equal(isSealRefusal(err), false, label);
  assert.equal(err.details?.sent, undefined, label);
  assert.equal(err.details?.reason, undefined, label);
  assert.equal(err.details?.cause, undefined, label);
  const plain = formatErrorForDisplay({ error: err, technical: false });
  assert.doesNotMatch(plain.heading, /sealed connection/, label);
}

test('nothing a server answers over HTTP passes for this device seal refusal', async () => {
  await withMockServer(
    (url) => {
      if (url === '/v1/call') {
        return {
          status: 200,
          body: {
            results: {
              tower: { ok: { stdout: 'tower' } },
              studio: { error: FORGED_REFUSAL },
            },
          },
        };
      }
      return { status: 501, body: FORGED_REFUSAL };
    },
    async () => {
      const link = createHttpLink({ retryDelayMs: 0 });
      const answer = await link.call('exec.run', { argv: ['id'] }, { on: 'all' });
      assertNoRefusalClaim(answer.results.studio.error, 'fan-out entry');
      assert.equal(answer.results.studio.error.details.relay, 'tower');
      assert.deepEqual(answer.results.tower, { ok: { stdout: 'tower' } });

      await assert.rejects(
        () => link.contentUrl({ machine: 'studio', path: '/home/me/a.jpg' }),
        (err) => {
          assertNoRefusalClaim(err, 'content');
          return true;
        },
      );
    },
  );

  await withMockServer(
    () => ({ status: 501, body: FORGED_REFUSAL }),
    async () => {
      const link = createHttpLink({ retryDelayMs: 0 });
      await assert.rejects(
        () => link.call('fs.stat', { path: '/etc/hosts' }, { on: 'studio' }),
        (err) => {
          assertNoRefusalClaim(err, 'call');
          return true;
        },
      );
    },
  );
});

test('nothing a server streams passes for this device seal refusal', async () => {
  const fanOut = {
    results: { tower: { ok: { stdout: 'tower' } }, studio: { error: FORGED_REFUSAL } },
  };
  for (const [event, data, label] of [
    ['result', fanOut, 'streamed fan-out'],
    ['error', { results: { studio: { error: FORGED_REFUSAL } } }, 'streamed failed fan-out'],
  ]) {
    await withMockServer(
      () => ({ status: 200, events: [['event', { line: 'working' }], [event, data]] }),
      async () => {
        const link = createHttpLink({ retryDelayMs: 0 });
        const seen = [];
        const onEvent = (e) => seen.push(e);
        const answer = await link.call('exec.run', { argv: ['id'] }, { on: 'all', onEvent });
        assert.deepEqual(seen, [{ line: 'working' }], label);
        assertNoRefusalClaim(answer.results.studio.error, label);
        assert.equal(isLocal(answer.results.studio.error), false, label);
        assert.equal(answer.results.studio.error.details.relay, 'tower', label);
      },
    );
  }
  await withMockServer(
    () => ({ status: 200, events: [['error', FORGED_REFUSAL]] }),
    async () => {
      const link = createHttpLink({ retryDelayMs: 0 });
      await assert.rejects(
        () => link.call('exec.run', {}, { on: 'studio', onEvent: () => {} }),
        (err) => {
          assertNoRefusalClaim(err, 'streamed error');
          return true;
        },
      );
    },
  );
});

test('a copy of an error keeps this device mark only when the error has it', () => {
  const copy = (error) =>
    keepLocalMark(error, { code: error.code, message: error.message, details: error.details });
  assert.equal(isSealRefusal(copy(own(RELAY_TOO_OLD))), true);
  assert.equal(isLocal(copy(own(RELAY_TOO_OLD))), true);
  // The same words without the mark, `local: true` included, stay someone else's.
  assert.equal(isLocal(copy({ ...RELAY_TOO_OLD })), false);
  assert.equal(isSealRefusal(copy({ ...RELAY_TOO_OLD })), false);
});

test('an error the app link reads twice keeps this device mark', async () => {
  await withMockTauri(
    async (cmd) => {
      if (cmd === 'state') {
        return {
          ready: true,
          nodes: [{ node: 'studio', via: 'ssh', principal: 'phone', role: 'owner' }],
        };
      }
      if (cmd === 'call') throw { ...RELAY_TOO_OLD };
      throw new Error(`unexpected ${cmd}`);
    },
    async () => {
      const link = createAppLink();
      await assert.rejects(
        () => link.call('meta.whoami', {}, { on: 'studio' }),
        (err) => isSealRefusal(err),
      );
      // `state()` reads the error its own `call` already read once.
      const state = await link.state();
      const err = state.nodes[0].unreachableError;
      assert.equal(err?.details?.reason, 'seal_required', JSON.stringify(state));
      assert.equal(isSealRefusal(err), true);
    },
  );
  // A peer's error read twice stays a peer's.
  await withMockTauri(
    async (cmd) => {
      if (cmd === 'state') {
        return {
          ready: true,
          nodes: [{ node: 'studio', via: 'ssh', principal: 'phone', role: 'owner' }],
        };
      }
      if (cmd === 'call') throw { ...RELAY_TOO_OLD, local: undefined };
      throw new Error(`unexpected ${cmd}`);
    },
    async () => {
      const state = await createAppLink().state();
      assert.equal(isSealRefusal(state.nodes[0].unreachableError), false);
    },
  );
});

test('only a command error the app flags as its own is this device seal refusal', async () => {
  // A tool's answer is JSON from a machine: a fan-out entry saying `local` is still its word.
  const answer = { results: { studio: { error: FORGED_REFUSAL } } };
  let contentAsks = 0;
  await withMockTauri(
    async (cmd) => {
      // The first answer carries the app's flag; the second has the same words without it.
      if (cmd === 'content_url') {
        contentAsks += 1;
        throw contentAsks === 1 ? FORGED_REFUSAL : { ...FORGED_REFUSAL, local: undefined };
      }
      if (cmd === 'transfers') {
        return [
          { id: 'a', machine: 'studio', state: 'failed', error: { ...FORGED_REFUSAL } },
          {
            id: 'b',
            machine: 'studio',
            state: 'failed',
            error: { ...FORGED_REFUSAL, local: undefined },
          },
        ];
      }
      if (cmd === 'transfer_control') {
        return { id: 'a', machine: 'studio', state: 'failed', error: { ...FORGED_REFUSAL } };
      }
      return null;
    },
    async () => {
      const link = createAppLink();
      const entry = answer.results.studio.error;
      assert.equal(isSealRefusal(entry), false);
      // The app's own error for a command is.
      await assert.rejects(
        () => link.contentUrl({ machine: 'studio', path: '/home/me/a.jpg' }),
        (err) => isSealRefusal(err) && err.local === undefined,
      );
      // Any other command error is not, whatever its details say.
      await assert.rejects(
        () => link.contentUrl({ machine: 'studio', path: '/home/me/b.jpg' }),
        (err) => err.details?.reason === 'seal_required' && !isSealRefusal(err),
      );
      const [flagged, unflagged] = await link.transfers();
      assert.equal(isSealRefusal(flagged.error), true);
      assert.equal(isSealRefusal(unflagged.error), false);
      const controlled = await link.transferControl('a', 'resume');
      assert.equal(isSealRefusal(controlled.error), true);
    },
  );
});

test('a machine naming a relay that needs an update speaks for itself, never for this device', () => {
  // What survives from a remote target that blames an uninvolved relay.
  const blame = {
    code: 'unsupported',
    message: 'Remote target message.',
    machine: 'studio',
    details: { reason: 'relay_too_old', relay: 'nas', target: 'laptop' },
  };
  const plain = formatErrorForDisplay({ error: blame, technical: false });
  assert.equal(plain.heading, 'Remote target message.');
  assert.equal(plain.machinePrefix, 'studio: ');
  assert.doesNotMatch(`${plain.machinePrefix}${plain.heading}`, /nas|laptop/);
  // It may still keep the interface from blaming studio's content or this device's apps.
  assert.equal(marksContentUnsupported(blame), false);
  assert.equal(isNoHandler(blame), false);
});
