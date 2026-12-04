import assert from 'node:assert/strict';
import test from 'node:test';
import { createAppLink } from '../../link/app.js';
import {
  formatErrorForDisplay,
  isSealRefusal,
  marksContentUnsupported,
  plainErrorMessage,
  sealRefusalFileCard,
} from '../errors.js';

// A relay that cannot seal, refusing a ratcheted studio. Older builds named the relay (or whatever
// machine the relay's own error claimed) in `machine`, so these keep `machine: 'tower'` to show the
// UI never blames the relay either way.
const RELAY_TOO_OLD = {
  code: 'unsupported',
  message:
    'Refused to connect to studio through unsealed relay tower: studio has already completed a sealed session, and tower is too old to seal.',
  hint: 'Update legion on tower so it supports sealed tunnels, or reach studio directly or through a newer relay.',
  machine: 'tower',
  details: { reason: 'seal_required', cause: 'relay_too_old', target: 'studio', relay: 'tower' },
};

const NO_SEALED_RELAY = {
  code: 'unsupported',
  message:
    'Refused to fall back to an unsealed relay for studio: studio has already completed a sealed session, and no reachable relay can open a sealed tunnel.',
  hint: 'Update legion on your relay machines (and studio), or connect to studio directly.',
  machine: 'tower',
  details: { reason: 'seal_required', cause: 'unsupported', target: 'studio', relay: 'tower' },
};

const RATCHETED_IN_FLIGHT = {
  code: 'unsupported',
  message:
    "Dropped tower's unsealed answer for studio: studio has completed a sealed session, and only that session may answer for it now.",
  hint: 'The request may already have run on studio. Check before sending it again; it will go through the sealed session.',
  machine: 'studio',
  details: { reason: 'seal_required', cause: 'ratcheted_in_flight', target: 'studio', relay: 'tower' },
};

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
  assert.equal(isSealRefusal(RELAY_TOO_OLD), true);
  assert.equal(isSealRefusal(NO_SEALED_RELAY), true);
  assert.equal(isSealRefusal(RATCHETED_IN_FLIGHT), true);
  assert.equal(
    isSealRefusal({ code: 'unsupported', details: { cause: 'ratcheted_in_flight' } }),
    true,
  );
  assert.equal(isSealRefusal(PICTURES_UNSUPPORTED), false);
  assert.equal(isSealRefusal({ code: 'unsupported', details: { reason: 'relay_too_old' } }), false);
  assert.equal(isSealRefusal({ code: 'denied', details: { reason: 'seal_required' } }), false);
  assert.equal(isSealRefusal(null), false);
});

test('only a refusal about the machine itself marks its content unsupported', () => {
  assert.equal(marksContentUnsupported(PICTURES_UNSUPPORTED), true);
  for (const err of [RELAY_TOO_OLD, NO_SEALED_RELAY, RATCHETED_IN_FLIGHT]) {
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
  for (const refusal of [RELAY_TOO_OLD, NO_SEALED_RELAY, RATCHETED_IN_FLIGHT]) {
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
  for (const refusal of [RELAY_TOO_OLD, NO_SEALED_RELAY, RATCHETED_IN_FLIGHT]) {
    const plain = formatErrorForDisplay({ error: refusal, technical: false });
    assert.equal(plain.machinePrefix, '', refusal.details.cause);
    assert.match(plain.heading, /studio/, refusal.details.cause);
    assert.doesNotMatch(plain.heading, /doesn't serve|picture previews/, refusal.details.cause);

    const technical = formatErrorForDisplay({ error: refusal, technical: true });
    assert.equal(technical.machinePrefix, 'studio: ', refusal.details.cause);
    assert.equal(technical.heading, refusal.message);
  }
  assert.match(
    plainErrorMessage(RELAY_TOO_OLD),
    /^tower needs an update before it can pass a sealed connection along to studio\.$/,
  );
  assert.match(plainErrorMessage(RATCHETED_IN_FLIGHT), /may already have run there/);
});

test('the file viewer offers to try a seal refusal again and never blames the machine', () => {
  for (const refusal of [RELAY_TOO_OLD, NO_SEALED_RELAY, RATCHETED_IN_FLIGHT]) {
    for (const technical of [false, true]) {
      const card = sealRefusalFileCard(refusal, { machine: 'studio', technical });
      const label = `${refusal.details.cause}, technical ${technical}`;
      assert.equal(card.heading, "Couldn't reach this file", label);
      assert.match(card.body, /studio/, label);
      assert.doesNotMatch(card.body, /doesn't serve|picture previews|^tower: /, label);
    }
  }
  assert.equal(
    sealRefusalFileCard(RATCHETED_IN_FLIGHT, { machine: 'studio' }).body,
    'studio switched to a sealed connection while this file was loading. Try again.',
  );
  assert.equal(sealRefusalFileCard(PICTURES_UNSUPPORTED, { machine: 'studio' }), null);
  assert.equal(sealRefusalFileCard({ code: 'unreachable' }, { machine: 'studio' }), null);
});
