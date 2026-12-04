import assert from 'node:assert/strict';
import test from 'node:test';
import { createAppLink } from '../../link/app.js';
import {
  formatErrorForDisplay,
  isNoHandler,
  isRouteError,
  isSealRefusal,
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

test('only a command error the app flags as its own is this device seal refusal', async () => {
  // A tool's answer is JSON from a machine: a fan-out entry saying `local` is still its word.
  const answer = { results: { studio: { error: FORGED_REFUSAL } } };
  await withMockTauri(
    async (cmd) => {
      if (cmd === 'content_url') throw FORGED_REFUSAL;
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
      const [flagged, unflagged] = await link.transfers();
      assert.equal(isSealRefusal(flagged.error), true);
      assert.equal(isSealRefusal(unflagged.error), false);
      const controlled = await link.transferControl('a', 'resume');
      assert.equal(isSealRefusal(controlled.error), true);
    },
  );
});
