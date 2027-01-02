import assert from 'node:assert/strict';
import test from 'node:test';

import {
  containsTechnicalText,
  formatErrorForDisplay,
  isAnswerLost,
  isTerminalHint,
  plainErrorMessage,
  plainMessageForCode,
} from '../errors.js';

test('formatErrorForDisplay produces the exact plain sentences and hides reasons/codes/hints when technical is off', () => {
  // Unreachable / timeout
  for (const code of ['unreachable', 'timeout']) {
    const plain = formatErrorForDisplay({
      error: {
        code,
        message: 'TCP connect to 192.0.2.9:22 timed out.',
        hint: 'Check Tailscale or run `legion fleet.status`.',
        machine: 'studio',
        details: { reason: 'timeout' },
      },
      technical: false,
    });
    assert.equal(plain.heading, code === 'timeout' ? 'studio took too long.' : "Can't reach studio right now.");
    assert.equal(plain.detail, null);
    assert.equal(plain.machinePrefix, '');

    const tech = formatErrorForDisplay({
      error: {
        code,
        message: 'TCP connect to 192.0.2.9:22 timed out.',
        hint: 'Check Tailscale or run `legion fleet.status`.',
        machine: 'studio',
        details: { reason: 'timeout' },
      },
      technical: true,
    });
    assert.equal(tech.heading, 'TCP connect to 192.0.2.9:22 timed out.');
    assert.match(tech.detail, /code: (?:unreachable|timeout)/);
    assert.match(tech.detail, /reason: timeout/);
    assert.match(tech.detail, /legion fleet\.status/);
    assert.equal(tech.machinePrefix, 'studio: ');
  }

  // Relay too old
  const oldRelay = {
    code: 'unsupported',
    message: 'tower needs an update before it can pass files along from studio.',
    hint: 'Update Legion on tower (or learn a direct route to studio).',
    machine: 'tower',
    details: { reason: 'relay_too_old', relay: 'tower', target: 'studio' },
  };
  const plainRelay = formatErrorForDisplay({ error: oldRelay, technical: false });
  assert.equal(
    plainRelay.heading,
    'tower needs an update before it can pass files along from studio.',
  );
  assert.equal(plainRelay.detail, null);
  assert.equal(plainRelay.machinePrefix, '');

  const techRelay = formatErrorForDisplay({ error: oldRelay, technical: true });
  assert.match(techRelay.detail, /code: unsupported/);
  assert.match(techRelay.detail, /reason: relay_too_old/);

  // Unknown machine
  const unknown = {
    code: 'not_found',
    message: "This device doesn't know a machine called studio.",
    hint: 'Check fleet.toml on the relaying machine.',
    machine: 'tower',
    details: { reason: 'unknown_machine', target: 'studio' },
  };
  const plainUnknown = formatErrorForDisplay({ error: unknown, technical: false });
  assert.equal(plainUnknown.heading, "This device doesn't know a machine called studio.");
  assert.equal(plainUnknown.detail, null);
  assert.equal(plainUnknown.machinePrefix, '');
  assert.ok(!plainUnknown.heading.includes('not paired'));

  const techUnknown = formatErrorForDisplay({ error: unknown, technical: true });
  assert.match(techUnknown.detail, /code: not_found/);
  assert.match(techUnknown.detail, /reason: unknown_machine/);
  assert.match(techUnknown.detail, /fleet\.toml/);

  // Exists (for example atomic `put` with `if_exists: "fail"`)
  const exists = {
    code: 'exists',
    message: '/home/me/report.pdf already exists.',
    hint: 'Pass if_exists="replace", "skip", or "rename", or choose another path.',
    machine: 'studio',
  };
  const plainExists = formatErrorForDisplay({ error: exists, technical: false });
  assert.equal(plainExists.heading, 'Something with that name already exists.');
  assert.equal(plainExists.detail, null);
  assert.equal(plainExists.machinePrefix, '');

  const techExists = formatErrorForDisplay({ error: exists, technical: true });
  assert.equal(techExists.heading, '/home/me/report.pdf already exists.');
  assert.match(techExists.detail, /if_exists/);
  assert.equal(techExists.machinePrefix, 'studio: ');
  assert.equal(isTerminalHint(exists.hint), true);

  // Device removed or unknown
  const removed = {
    code: 'denied',
    message: 'SSH authentication rejected.',
    machine: 'studio',
    details: { reason: 'device_removed_or_unknown' },
  };
  const plainRemoved = formatErrorForDisplay({
    error: removed,
    technical: false,
    deviceNoun: 'phone',
  });
  assert.equal(plainRemoved.heading, 'studio no longer lets this phone in.');
  assert.equal(plainRemoved.canRepair, true);
  assert.equal(plainRemoved.detail, null);

  // The machine answers with another identity: the one error that says when to go on.
  const changed = formatErrorForDisplay({
    error: {
      code: 'denied',
      message: 'The host key of studio changed.',
      machine: 'studio',
      details: { reason: 'host_key_mismatch' },
    },
    technical: false,
    deviceNoun: 'phone',
  });
  assert.equal(changed.heading, 'This may not be studio.');
  assert.match(changed.detail, /Pair again only if it was set up anew/);
  assert.equal(changed.machinePrefix, '');
});

test('plainErrorMessage strips technical hints and jargon in plain mode and preserves raw text in technical mode', () => {
  const err = {
    code: 'denied',
    message: 'Principal "device:phone" (role "observer") is not allowed to call `fs.write`.',
    hint: 'Edit policy.toml on studio.',
    machine: 'studio',
  };
  assert.equal(
    plainErrorMessage(err, 'Fallback.', { technical: false, deviceNoun: 'phone' }),
    "studio doesn't let this phone do that.",
  );
  const full = { code: 'failed', message: 'Cannot write ~/a: No space left on device (os error 28).', machine: 'studio' };
  assert.equal(plainErrorMessage(full), 'There is no space left on the disk.');
  assert.equal(
    plainErrorMessage(err, 'Fallback.', { technical: true, deviceNoun: 'phone' }),
    'studio: Principal "device:phone" (role "observer") is not allowed to call `fs.write`.',
  );

  assert.equal(isTerminalHint('Run `legion fleet.sync` to refresh.'), true);
  assert.equal(isTerminalHint('Try again in a moment.'), false);
  assert.equal(containsTechnicalText('Unknown field `foo` in policy.toml'), true);
  assert.equal(containsTechnicalText('File could not be opened.'), false);
  assert.equal(plainMessageForCode('unreachable', { machine: 'studio' }), "Can't reach studio right now.");
});

test('a refusal says what was refused, not that Legion is old or the machine away', () => {
  const said = (code, message, details) => plainErrorMessage({ code, message, details, machine: 'studio' });
  assert.equal(
    said('invalid_args', '"example.com/site" is not a repository proj.clone fetches from: it would be taken for an option.'),
    'That is not the address of a repository. It starts with https://, ssh:// or git@.',
  );
  assert.equal(said('invalid_args', 'proj.add: studio has no such folder.'), 'studio has no such folder.');
  assert.equal(said('invalid_args', 'proj.add: `name`: too long.'), "studio can't do that with these details.");
  assert.equal(said('unsupported', 'Cannot query releases: `curl` is not installed or not on PATH.'), 'curl is not installed on studio.');
  assert.equal(said('conflict', 'policy.toml already defines principal device:phone.'), 'Something on studio is in the way of that.');
  assert.equal(said('conflict', 'studio is named in node.toml, so its name was left unchanged.'), 'Something on studio is in the way of that.');
  assert.equal(said('conflict', 'devices.toml changed on this node before it could be replaced.'), 'It changed in the meantime. Try again.');
  const clone = ['unreachable', 'site could not be cloned on studio.', { git: 'Could not resolve host' }];
  assert.equal(said(...clone), 'site could not be cloned on studio.');
  assert.equal(isAnswerLost({ code: clone[0], details: clone[2] }), false);
});

test('only an answer that never came leaves open whether it worked', () => {
  const machine = 'studio';
  const lost = { code: 'timeout', message: 'studio stopped answering, so it is not known whether that worked.', machine, unsure: true };
  assert.equal(plainErrorMessage(lost), lost.message);
  // The second try of an upload was refused, and the first may have arrived.
  const refused = { code: 'denied', message: 'Principal "device:phone" is not allowed to call `fs.write`.', machine, unsure: true };
  assert.equal(plainErrorMessage(refused), "studio doesn't let this device do that.");
});

test('an error names every machine it is about, and cuts a long name only once', () => {
  const machine = ['atlas', 'kitchen-tablet', 'media-player', 'old-laptop', 'studio', 'workstation'];
  const all = 'atlas, kitchen-tablet, media-player, old-laptop, studio and workstation';
  assert.equal(plainErrorMessage({ code: 'unreachable', message: 'No route.', machine }), `Can't reach ${all} right now.`);
  assert.equal(plainErrorMessage({ code: 'failed', message: 'The disk is full.', machine }), `${all}: The disk is full.`);

  const long = `${'a'.repeat(190)}north-tower`;
  const message = `The disk of ${long} is full.`;
  assert.equal(plainErrorMessage({ code: 'failed', message, machine: [long] }), message);
});
