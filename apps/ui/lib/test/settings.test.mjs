import assert from 'node:assert/strict';
import test from 'node:test';
import {
  ACCENT_SWATCHES,
  DEFAULT_SETTINGS,
  SETTINGS_KEY,
  applySettingsToRoot,
  buildDeviceInviteArgs,
  buildDeviceRemoveArgs,
  buildDeviceSetArgs,
  buildRelayedConnections,
  describeConnectionRoute,
  describeIncomingDevice,
  describePolicyRolePlain,
  describeRefreshing,
  detectDeviceNoun,
  extractInviteRoles,
  findIncomingDevice,
  formatDeviceRemovedNotice,
  formatDisagreementNotice,
  formatInvitedDeviceSyncNotice,
  formatLearnRejectionTechnical,
  formatPairSyncNotice,
  inviteTimeLeft,
  isInviteOwnerStrength,
  isOwnDevice,
  isPairingId,
  isReservedNameConnection,
  isRoleOwnerStrength,
  missedByFleet,
  normalizeNodeRoles,
  normalizeSettings,
  parsePolicyForInvite,
  readSettings,
  recordedDeviceRole,
  shortAccess,
  splitRoleDescription,
  summarizeInvitedDeviceFleet,
  writeSettings,
} from '../settings.js';

function memoryStorage(initial = {}) {
  const map = new Map(Object.entries(initial));
  return {
    getItem: (k) => (map.has(k) ? map.get(k) : null),
    setItem: (k, v) => map.set(k, String(v)),
    removeItem: (k) => map.delete(k),
  };
}

test('normalizeSettings falls back to defaults for invalid values', () => {
  const out = normalizeSettings({
    theme: 'sepia',
    accent: 'neon',
    textSize: 'giant',
    density: 'packed',
    showMetrics: 'yes',
    refreshSeconds: 99,
  });
  assert.deepEqual(out, { ...DEFAULT_SETTINGS });
  assert.equal(ACCENT_SWATCHES.length, 6);
});

test('readSettings migrates legacy legion.theme and writeSettings persists', () => {
  const store = memoryStorage({ 'legion.theme': 'light' });
  const migrated = readSettings(store);
  assert.equal(migrated.theme, 'light');
  assert.equal(migrated.accent, 'neutral');

  const updated = writeSettings(store, {
    ...migrated,
    accent: 'blue',
    textSize: 'large',
    density: 'compact',
    technical: true,
    showOffline: false,
    refreshSeconds: 30,
    checkOffline: false,
  });
  assert.ok(store.getItem(SETTINGS_KEY));
  assert.deepEqual(readSettings(store), updated);
});

test('a green that was only the old default becomes graphite, a chosen green stays', () => {
  const old = memoryStorage({ [SETTINGS_KEY]: JSON.stringify({ theme: 'dark', accent: 'green' }) });
  assert.equal(readSettings(old).accent, 'neutral');
  assert.equal(readSettings(old).theme, 'dark');
  const chosen = memoryStorage({ [SETTINGS_KEY]: JSON.stringify({ accent: 'rose' }) });
  assert.equal(readSettings(chosen).accent, 'rose');
  writeSettings(chosen, { ...readSettings(chosen), accent: 'green' });
  assert.equal(readSettings(chosen).accent, 'green');
});

test('applySettingsToRoot toggles data attributes cleanly without inline styles', () => {
  const root = { dataset: {} };
  applySettingsToRoot(root, {
    theme: 'dark',
    accent: 'violet',
    textSize: 'large',
    density: 'compact',
  });
  assert.equal(root.dataset.theme, 'dark');
  assert.equal(root.dataset.accent, 'violet');
  assert.equal(root.dataset.text, 'large');
  assert.equal(root.dataset.density, 'compact');

  applySettingsToRoot(root, DEFAULT_SETTINGS);
  assert.deepEqual(root.dataset, { accent: 'neutral' });
});

test('detectDeviceNoun and summary descriptions read cleanly', () => {
  assert.equal(detectDeviceNoun('http', 'Mozilla/5.0', 390), 'browser');
  assert.equal(detectDeviceNoun('app', 'Mozilla/5.0 (Linux; Android 15; Phone Mobile)', 390), 'phone');
  assert.equal(detectDeviceNoun('app', 'Mozilla/5.0 (Linux; Android 15; Android Tablet)', 1100), 'tablet');
  assert.equal(detectDeviceNoun('app', 'Mozilla/5.0 (Macintosh; Intel Mac OS X)', 1200), 'computer');

  assert.equal(describeRefreshing({ refreshSeconds: 0 }), 'Manual');
  assert.equal(describeRefreshing({ refreshSeconds: 15 }), 'Every 15 s');
  assert.equal(describeRefreshing({ refreshSeconds: 60 }), 'Every minute');
});

test('buildDeviceInviteArgs and buildDeviceRemoveArgs match fleet device tool schemas', () => {
  const fleetInviteSpec = {
    name: 'device.invite',
    input_schema: {
      type: 'object',
      properties: {
        principal: { type: 'string' },
        role: { type: 'string' },
        name: { type: 'string' },
        allow_owner: { type: 'boolean' },
        valid_minutes: { type: 'integer' },
      },
    },
  };
  const legacyInviteSpec = {
    name: 'device.invite',
    input_schema: {
      type: 'object',
      required: ['principal'],
      properties: {
        principal: { type: 'string' },
        valid_minutes: { type: 'integer' },
      },
    },
  };

  // With role + name schema and a role chosen -> sends name + role (never principal + role).
  assert.deepEqual(
    buildDeviceInviteArgs(fleetInviteSpec, {
      label: 'My phone',
      role: 'observer',
      validMinutes: 15,
    }),
    { name: 'My phone', role: 'observer', valid_minutes: 15 },
  );

  // With owner role + explicit allowOwner -> sends allow_owner: true.
  assert.deepEqual(
    buildDeviceInviteArgs(fleetInviteSpec, {
      label: 'tablet',
      role: 'owner',
      validMinutes: 60,
      allowOwner: true,
    }),
    { name: 'tablet', role: 'owner', valid_minutes: 60, allow_owner: true },
  );

  // Blank role on fleet schema -> reuses existing principal.
  assert.deepEqual(
    buildDeviceInviteArgs(fleetInviteSpec, {
      label: 'phone',
      role: '',
      validMinutes: 15,
    }),
    { principal: 'phone', valid_minutes: 15 },
  );

  // Legacy schema without role/name -> sends principal only.
  assert.deepEqual(
    buildDeviceInviteArgs(legacyInviteSpec, {
      label: 'phone',
      role: 'observer',
      validMinutes: 15,
      allowOwner: true,
    }),
    { principal: 'phone', valid_minutes: 15 },
  );

  // device.remove prefers unique pairing id when available, falling back to name.
  assert.deepEqual(buildDeviceRemoveArgs({ id: '0123456789abcdef0123456789abcdef', name: 'my-phone' }), {
    id: '0123456789abcdef0123456789abcdef',
  });
  assert.deepEqual(buildDeviceRemoveArgs({ name: 'My phone' }), { name: 'My phone' });
});

test('isInviteOwnerStrength detects owner-strength roles and identities beyond the literal name owner', () => {
  const policyToml = `
default = "owner"

[principals.admin]
role = "owner"

[principals."device:boss"]
role = "superadmin"

[principals.phone]
role = "operator"

[principals.helper]
role = "config_writer"

[principals.readonly_cfg]
role = "config_reader"

[roles.superadmin]
allow = [
  "effect:read",
  "effect:admin", # as strong as owner
]

[roles.config_writer]
allow = ["config.write", "effect:read"]

[roles.config_reader]
allow = ["config.*"]
deny = ["config.write"]

[roles.operator]
allow = ["effect:read", "effect:write", "effect:exec", "effect:power"]
`;
  const policy = parsePolicyForInvite(policyToml);

  // Explicit role selection (usesRoleName = true)
  assert.equal(isRoleOwnerStrength('owner', { policy }), true);
  assert.equal(isRoleOwnerStrength('superadmin', { policy }), true);
  assert.equal(isRoleOwnerStrength('config_writer', { policy }), true);
  assert.equal(isRoleOwnerStrength('config_reader', { policy }), false);
  assert.equal(isRoleOwnerStrength('operator', { policy }), false);
  assert.equal(isRoleOwnerStrength('nobody', { policy }), false);

  assert.equal(
    isInviteOwnerStrength({ label: 'tablet', role: 'superadmin', usesRoleName: true, policy }),
    true,
  );
  assert.equal(
    isInviteOwnerStrength({ label: 'tablet', role: 'operator', usesRoleName: true, policy }),
    false,
  );

  // Existing identity selection (usesRoleName = false): checks the identity's role on the node,
  // not only the literal principal name "owner".
  assert.equal(
    isInviteOwnerStrength({ label: 'owner', role: '', usesRoleName: false, policy }),
    true,
  );
  assert.equal(
    isInviteOwnerStrength({ label: 'admin', role: '', usesRoleName: false, policy }),
    true,
  );
  assert.equal(
    isInviteOwnerStrength({ label: 'device:boss', role: '', usesRoleName: false, policy }),
    true,
  );
  assert.equal(
    isInviteOwnerStrength({ label: 'helper', role: '', usesRoleName: false, policy }),
    true,
  );
  assert.equal(
    isInviteOwnerStrength({ label: 'readonly_cfg', role: '', usesRoleName: false, policy }),
    false,
  );
  assert.equal(
    isInviteOwnerStrength({ label: 'phone', role: '', usesRoleName: false, policy }),
    false,
  );

  // Fallbacks when policy.toml could not be read: whoami and incomingDevices.
  assert.equal(
    isInviteOwnerStrength({
      label: 'boss-token',
      role: '',
      usesRoleName: false,
      policy: null,
      whoami: { principal: 'boss-token', role: 'custom_admin', tools: ['meta.whoami', 'config.write'] },
    }),
    true,
  );
  assert.equal(
    isInviteOwnerStrength({
      label: 'tablet',
      role: '',
      usesRoleName: false,
      policy: null,
      incomingDevices: [{ principal: 'tablet', role: 'owner' }],
    }),
    true,
  );
  assert.equal(
    isInviteOwnerStrength({
      label: 'phone',
      role: '',
      usesRoleName: false,
      policy: null,
      whoami: { principal: 'phone', role: 'operator', tools: ['meta.whoami', 'device.invite'] },
    }),
    false,
  );
});

test('findIncomingDevice matches pairing-id routes strictly by id and never by a name equal to an id', () => {
  const realId = '0123456789abcdef0123456789abcdef';
  const otherId = 'fedcba9876543210fedcba9876543210';

  assert.equal(isPairingId(realId), true);
  assert.equal(isPairingId('0123456789ABCDEF0123456789ABCDEF'), false);
  assert.equal(isPairingId('My phone'), false);

  const spoofedByNameWithOtherId = { id: otherId, name: realId, principal: 'phone' };
  const spoofedByNameWithoutId = { name: realId, principal: 'phone' };
  const realDevice = { id: realId, name: 'My phone', principal: 'device:my-phone' };
  const legacyDevice = { name: 'Legacy Phone', principal: 'phone' };

  // When route item is a pairing id, never match a device whose name happens to equal that id.
  assert.equal(findIncomingDevice([spoofedByNameWithOtherId, spoofedByNameWithoutId], realId), null);
  assert.equal(
    findIncomingDevice([spoofedByNameWithOtherId, realDevice], realId),
    realDevice,
  );

  // Non-id route items still resolve legacy devices by name.
  assert.equal(findIncomingDevice([realDevice, legacyDevice], 'Legacy Phone'), legacyDevice);
});

test('formatDeviceRemovedNotice never lists fleet machines for a local-only device', () => {
  assert.equal(
    formatDeviceRemovedNotice(
      { name: 'local-phone', local_only: true },
      { removed: true, still_trusted_by: ['pi', 'studio'] },
    ),
    null,
  );
  assert.equal(
    formatDeviceRemovedNotice(
      { name: 'My phone', local_only: false },
      { removed: true, still_trusted_by: [] },
    ),
    null,
  );
  const notice = formatDeviceRemovedNotice(
    { name: 'My phone', local_only: false },
    { removed: true, still_trusted_by: ['pi'] },
  );
  assert.ok(notice && notice.includes('pi') && notice.includes('My phone'));
  assert.equal(
    formatDeviceRemovedNotice({ name: 'My phone' }, { sessions_not_ended: true, jobs_left_running: ['a', 'b'] }),
    'What My phone has open now could not be closed. 2 jobs it started still run.',
  );
});

test('a device that waits says what it gets, and a change which machines missed it', () => {
  const toml = '[devices.aa]\nname = "a"\nrole = "owner"\n\n[devices.bb]\nname = "b"\n\n[removed.cc]\nrole = "editor"\n';
  assert.equal(recordedDeviceRole(toml, 'aa'), 'owner');
  assert.equal(recordedDeviceRole(toml, 'bb'), '', 'not the role of the one after it');
  assert.equal(recordedDeviceRole(toml, 'dd'), '');
  const fleet = { pi: { status: 'synced' }, den: { status: 'not_reached' }, nas: { status: 'partial' } };
  assert.deepEqual(missedByFleet({ fleet }), ['den', 'nas']);
});

test('formatPairSyncNotice describes synced and pending fleet machines without leaking tool names in plain mode', () => {
  assert.equal(formatPairSyncNotice({ node: 'tower', synced: [], not_synced: [] }, false), null);

  const allSynced = formatPairSyncNotice(
    { node: 'tower', synced: ['pi', 'studio'], not_synced: [] },
    false,
  );
  assert.equal(allSynced.kind, 'neutral');
  assert.match(allSynced.title, /Paired with tower and shared with pi and studio/);
  // The list below shows which route each takes; this does not guess.
  assert.equal(allSynced.detail, null);

  const partialPlain = formatPairSyncNotice(
    {
      node: 'tower',
      synced: ['pi'],
      not_synced: [{ node: 'studio', reason: 'connection refused' }],
      sync_command: 'legion fleet.sync direction=push documents=\'["devices.toml"]\'',
    },
    false,
  );
  assert.equal(partialPlain.kind, 'warn');
  assert.match(partialPlain.title, /shared with pi/);
  assert.match(partialPlain.detail, /studio did not answer and will get this device at the next sync/);
  assert.ok(!partialPlain.detail.includes('fleet.sync'));
  assert.ok(!partialPlain.detail.includes('devices.toml'));

  const partialTech = formatPairSyncNotice(
    {
      node: 'tower',
      synced: ['pi'],
      not_synced: [{ node: 'studio', status: 'not_reached' }],
      sync_command: 'legion fleet.sync direction=push documents=\'["devices.toml"]\'',
    },
    true,
  );
  assert.match(partialTech.detail, /legion fleet\.sync/);

  // Partial peer (removals delivered, live device changes refused) is distinguished from not_reached.
  const partialStatusPlain = formatPairSyncNotice(
    {
      node: 'tower',
      synced: ['pi'],
      not_synced: [
        { node: 'studio', status: 'partial', reason: 'live device changes refused' },
        { node: 'nas', status: 'not_reached' },
      ],
    },
    false,
  );
  assert.equal(partialStatusPlain.kind, 'warn');
  assert.match(partialStatusPlain.detail, /studio received removals, but not this device yet/);
  assert.match(partialStatusPlain.detail, /nas did not answer/);
  assert.ok(!partialStatusPlain.detail.includes('fleet.sync'));
});

test('describeConnectionRoute and buildRelayedConnections render direct, relay, unsynced, and identity-changed routes cleanly', () => {
  assert.equal(describeConnectionRoute({ node: 'tower', route: 'direct' }, false).short, 'Direct');
  assert.equal(
    describeConnectionRoute({ node: 'nas', route: 'relay', route_via: 'tower' }, false).short,
    'Through tower',
  );

  const unsyncedPlain = describeConnectionRoute(
    { node: 'studio', route: 'not_synced', learned_from: 'tower', route_via: 'tower' },
    false,
  );
  assert.equal(unsyncedPlain.short, 'Not shared yet');
  assert.equal(unsyncedPlain.hint, 'Ask the owner to sync the machines');
  assert.ok(!unsyncedPlain.hint.includes('fleet.sync'));

  const unsyncedTech = describeConnectionRoute(
    { node: 'studio', route: 'not_synced', learned_from: 'tower', route_via: 'tower' },
    true,
  );
  assert.match(unsyncedTech.hint, /legion fleet\.sync/);

  const changed = describeConnectionRoute(
    {
      node: 'mini',
      origin: 'learned',
      route: 'identity_changed',
      identity_changed: { reported_by: 'tower', old_fingerprints: ['a'], new_fingerprints: ['b'] },
    },
    false,
  );
  assert.equal(changed.isIdentityChanged, true);
  assert.equal(changed.short, 'Identity changed');
  assert.match(changed.hint, /tower reported a change for mini/);

  const changedPaired = describeConnectionRoute(
    {
      node: 'tower',
      origin: 'paired',
      route: 'identity_changed',
      identity_changed: {
        reported_by: 'pi',
        is_paired: true,
        old_fingerprints: ['a'],
        new_fingerprints: ['b'],
      },
    },
    false,
  );
  assert.match(changedPaired.hint, /pair with tower again/);

  const relayed = buildRelayedConnections(
    {
      nodes: [{ node: 'tower' }, { node: 'pi' }],
      routes: {
        tower: { kind: 'direct' },
        pi: { kind: 'direct' },
        nas: { kind: 'relay', via: 'tower' },
      },
    },
    { machines: [{ name: 'tower' }, { name: 'pi' }, { name: 'nas' }, { name: 'laptop' }] },
  );
  assert.deepEqual(
    relayed.map((r) => [r.node, r.route, r.route_via]),
    [
      ['laptop', 'relay', 'tower'],
      ['nas', 'relay', 'tower'],
    ],
  );

  const disagree = {
    machine: 'studio',
    reports: [
      { reported_by: 'tower', hosts: ['studio.example.net'], port: 22, user: 'me', fingerprints: ['SHA256:aaa'] },
      { reported_by: 'pi', hosts: ['studio-alt.example.net'], port: 2222, user: 'me', fingerprints: ['SHA256:bbb'] },
    ],
  };
  const plainDis = formatDisagreementNotice(disagree, false);
  assert.equal(plainDis.title, 'tower and pi describe studio differently; not connecting to it directly');
  assert.deepEqual(plainDis.details, []);
  const techDis = formatDisagreementNotice(disagree, true);
  assert.equal(techDis.title, plainDis.title);
  assert.equal(techDis.details.length, 2);
  assert.match(techDis.details[0], /tower: me@studio\.example\.net:22 \(SHA256:aaa\)/);
  assert.match(techDis.details[1], /pi: me@studio-alt\.example\.net:2222 \(SHA256:bbb\)/);
});

test('extractInviteRoles, normalizeNodeRoles, and live policy analysis never hardcode descriptions by role name', () => {
  // Primary path: device.roles preserves node-supplied descriptions verbatim.
  const fromNode = normalizeNodeRoles([
    {
      name: 'observer',
      description: 'node custom description for observer',
      strongest_effect: 'read',
      owner_strength: false,
    },
    {
      name: 'owner',
      description: 'everything, including changing who may do what',
      strongest_effect: 'admin',
      owner_strength: true,
    },
  ]);
  assert.equal(fromNode.length, 2);
  assert.equal(fromNode[0].description, 'node custom description for observer');
  assert.equal(fromNode[0].ownerStrength, false);
  assert.equal(fromNode[1].ownerStrength, true);

  // Fallback path: descriptions are derived strictly from live policy rules, NOT role names.
  // Even a role named "observer" that grants effect:admin is described as owner-strength!
  const swappedPolicy = parsePolicyForInvite(`
[roles.observer]
allow = ["effect:admin"]

[roles.operator]
allow = ["effect:read"]

[roles.helper]
allow = ["effect:read", "effect:exec"]
`);
  const swappedDescObserver = describePolicyRolePlain('observer', swappedPolicy);
  assert.match(swappedDescObserver, /as strong as owner/);
  assert.equal(
    describePolicyRolePlain('operator', swappedPolicy),
    'look only (read status and files, change nothing)',
  );

  const policy = parsePolicyForInvite(`
[roles.observer]
allow = ["effect:read"]

[roles.editor]
allow = ["effect:read", "effect:write"]

[roles.operator]
allow = ["effect:read", "effect:write", "effect:exec", "effect:power"]

[roles.helper]
allow = ["effect:read", "effect:exec"]
`);
  const roles = extractInviteRoles(policy, { type: 'string' }, { allowOwner: true });
  assert.deepEqual(
    roles.map((r) => r.name),
    ['observer', 'editor', 'operator', 'helper', 'owner'],
  );
  assert.equal(
    describePolicyRolePlain('observer', policy),
    'look only (read status and files, change nothing)',
  );
  assert.match(describePolicyRolePlain('helper', policy), /allows running commands/);
  assert.equal(roles.find((r) => r.name === 'owner').ownerStrength, true);
  assert.equal(roles.find((r) => r.name === 'observer').ownerStrength, false);
  // One admin tool is a way to more, so the node asks for the owner's word there too.
  const keeper = parsePolicyForInvite('[roles.keeper]\nallow = ["token.add"]\n');
  assert.equal(extractInviteRoles(keeper, null, { tools: [{ name: 'token.add', effect: 'admin' }] })[0].ownerStrength, true);

  const summary = summarizeInvitedDeviceFleet(
    {
      results: {
        tower: { ok: { devices: [{ id: 'abc', name: 'tablet' }] } },
        pi: { ok: { devices: [{ id: 'abc', name: 'tablet' }] } },
        studio: { ok: { devices: [] } },
      },
    },
    { id: 'abc', name: 'tablet' },
  );
  assert.deepEqual(summary, { received: ['pi', 'tower'], pending: ['studio'] });

  const plainNotice = formatInvitedDeviceSyncNotice('tablet', summary, false);
  assert.equal(plainNotice.title, 'tablet is paired.');
  assert.match(plainNotice.detail, /Received by pi and tower/);
  assert.match(plainNotice.detail, /studio will get it at the next sync/);
  assert.ok(!plainNotice.detail.includes('fleet.sync'));
});

test('buildRelayedConnections attaches learn rejections and formats technical reason only', () => {
  const linkState = {
    nodes: [{ node: 'tower', via: 'ssh', origin: 'paired' }],
    routes: {
      tower: { kind: 'direct' },
      studio: { kind: 'relay', via: 'tower' },
    },
    learn_rejections: [
      {
        machine: 'studio',
        code: 'name_mismatch',
        reason: 'studio calls itself someones-laptop.',
        reported_by: 'tower',
      },
      {
        machine: 'broken',
        code: 'malformed_endpoint',
        reason: 'Endpoint host list was empty.',
        reported_by: 'tower',
      },
    ],
  };
  const snapshot = {
    machines: [
      { name: 'tower', status: 'up' },
      { name: 'studio', status: 'up' },
      { name: 'pi', status: 'up' },
    ],
  };
  const relayed = buildRelayedConnections(linkState, snapshot);
  const byName = new Map(relayed.map((r) => [r.node, r]));

  assert.equal(byName.has('tower'), false);
  assert.equal(byName.get('studio')?.route_via, 'tower');
  assert.equal(byName.get('studio')?.learn_rejection?.code, 'name_mismatch');
  assert.equal(byName.get('pi')?.route_via, 'tower');
  assert.equal(byName.get('pi')?.learn_rejection, null);
  assert.equal(byName.get('broken')?.route_via, 'tower');
  assert.equal(byName.get('broken')?.learn_rejection?.code, 'malformed_endpoint');

  // Plain route line for relayed machine is short ("through tower").
  assert.equal(describeConnectionRoute(byName.get('studio'), false).short, 'Through tower');

  // Technical details formats the rejection code, reason, and reporter.
  const tech = formatLearnRejectionTechnical(byName.get('studio').learn_rejection);
  assert.equal(
    tech,
    'Direct route skipped (name_mismatch): studio calls itself someones-laptop. (reported by tower)',
  );
  assert.equal(formatLearnRejectionTechnical(null), null);
});

test('describeConnectionRoute and buildRelayedConnections never show Through or learn rejections for desktop local computer', () => {
  // Even if a local-pipe entry carries stale relay/identity fields, it always renders as This computer.
  const localRoute = describeConnectionRoute(
    {
      node: 'studio',
      via: 'local',
      isLocalComputer: true,
      route: 'relay',
      route_via: 'tower',
    },
    false,
  );
  assert.equal(localRoute.kind, 'direct');
  assert.equal(localRoute.short, 'This computer');

  // Pending local name ("This computer") + fleet snapshot containing `this_node: true` ("studio"):
  // `studio` must never appear under relayed connections, and peer hops through `local` rewrite cleanly.
  const pendingRelayed = buildRelayedConnections(
    {
      nodes: [
        { node: 'This computer', via: 'local', isLocalComputer: true, nodeNamePending: true },
        { node: 'tower', via: 'ssh', origin: 'paired' },
      ],
      routes: {
        local: { kind: 'direct' },
        studio: { kind: 'relay', via: 'tower' },
        pi: { kind: 'relay', via: 'local' },
      },
      learn_rejections: [
        { machine: 'studio', code: 'loopback_host', reason: 'Loopback.', reported_by: 'local' },
        { machine: 'nas', code: 'name_mismatch', reason: 'Mismatch.', reported_by: 'local' },
      ],
    },
    {
      machines: [
        { name: 'studio', this_node: true, status: 'up' },
        { name: 'tower', this_node: false, status: 'up' },
        { name: 'pi', this_node: false, status: 'up' },
      ],
    },
  );
  const pendingByName = new Map(pendingRelayed.map((r) => [r.node, r]));
  assert.equal(pendingByName.has('studio'), false);
  assert.equal(pendingByName.has('local'), false);
  assert.equal(pendingByName.has('This computer'), false);
  assert.equal(pendingByName.get('pi')?.route_via, 'This computer');
  assert.equal(pendingByName.get('nas')?.route_via, 'This computer');
  assert.equal(pendingByName.get('nas')?.learn_rejection?.reported_by, 'This computer');

  // Resolved local name ("studio"): never lists `studio` as relayed, and peer hops show `studio`.
  const resolvedRelayed = buildRelayedConnections(
    {
      nodes: [
        { node: 'studio', via: 'local', isLocalComputer: true, nodeNamePending: false },
        { node: 'tower', via: 'ssh', origin: 'paired' },
      ],
      routes: {
        studio: { kind: 'direct' },
        pi: { kind: 'relay', via: 'local' },
      },
      learn_rejections: [
        { machine: 'studio', code: 'loopback_host', reason: 'Loopback.', reported_by: 'tower' },
      ],
    },
    {
      machines: [
        { name: 'studio', this_node: true, status: 'up' },
        { name: 'tower', this_node: false, status: 'up' },
        { name: 'pi', this_node: false, status: 'up' },
      ],
    },
  );
  assert.deepEqual(
    resolvedRelayed.map((r) => [r.node, r.route_via]),
    [['pi', 'studio']],
  );
  assert.equal(describeConnectionRoute(resolvedRelayed[0], false).short, 'Through studio');
});

test('describeIncomingDevice says in a word how each device stands', () => {
  const roleDescriptions = { operator: 'operate (read, change files, and run commands)' };
  const kinds = [
    [{ role: 'operator' }, 'ok', 'Operate', false],
    [{ role: 'observer' }, 'ok', 'Look only', false],
    [{ role: 'operator', unconfirmed: true }, 'unfinished', 'Pairing not finished', false],
    [{ role: 'operator', quarantined: true, unconfirmed: true }, 'approve', 'Needs approval', true],
    [{ role: 'nobody', status: 'conflicting role updates' }, 'conflict', 'Access disputed', true],
    [{ role: 'operator', foreign: true }, 'foreign', 'Another Legion', false],
    [{ role: 'operator', foreign: true, missing_home: true }, 'foreign', 'Left over', false],
    [{ role: 'operator', status: 'not active here: no key' }, 'inactive', 'Not active', true],
    [{ role: 'operator', local_only: true }, 'local_only', 'Operate', false],
  ];
  for (const [dev, kind, value, warn] of kinds) {
    const state = describeIncomingDevice(dev, { roleDescriptions, node: 'tower' });
    assert.deepEqual([state.kind, state.value, state.warn], [kind, value, warn]);
    assert.ok(!/device\.[a-z]|legion /.test(state.explain), `${kind} names a command: ${state.explain}`);
    assert.equal(Boolean(state.explain), kind !== 'ok');
    // Whether this device may choose is not known here.
    assert.ok(!/choose/i.test(state.explain), kind);
  }
});

test('roles read as a title and what it means, in the words of the machine', () => {
  assert.deepEqual(splitRoleDescription('look only (read status and files, change nothing)', 'observer'), {
    title: 'Look only',
    detail: 'Read status and files, change nothing',
  });
  assert.deepEqual(splitRoleDescription('operate (run commands — as strong as this account)', 'operator'), {
    title: 'Operate',
    detail: 'Run commands, as strong as this account',
  });
  assert.deepEqual(splitRoleDescription('', 'backup'), { title: 'Backup', detail: '' });
  assert.equal(shortAccess('owner'), 'Everything');
  assert.equal(shortAccess('nobody', { nobody: 'anything' }), 'No access');
  assert.equal(shortAccess('backup'), 'Backup');
});

test('buildDeviceSetArgs sends only what changed, and owner access only when allowed', () => {
  const device = { id: 'a'.repeat(32), name: 'phone', role: 'operator' };
  assert.equal(buildDeviceSetArgs(device, { name: 'phone', role: 'operator' }), null);
  assert.equal(buildDeviceSetArgs(device, { name: '  ', role: '' }), null);
  assert.deepEqual(buildDeviceSetArgs(device, { name: 'spare', role: 'operator' }), {
    id: device.id,
    rename: 'spare',
  });
  const owner = { name: 'phone', role: 'owner', ownerStrength: true };
  assert.deepEqual(buildDeviceSetArgs(device, owner), { id: device.id, role: 'owner' });
  assert.deepEqual(buildDeviceSetArgs(device, { ...owner, allowOwner: true }), {
    id: device.id,
    role: 'owner',
    allow_owner: true,
  });
});

test('inviteTimeLeft counts down and ends; isOwnDevice needs an identity of its own', () => {
  const now = Date.parse('2026-01-01T12:00:00Z');
  assert.equal(inviteTimeLeft('2026-01-01T12:11:10Z', now), '12 min left');
  assert.equal(inviteTimeLeft('2026-01-01T14:00:00Z', now), '2 h left');
  assert.equal(inviteTimeLeft('2026-01-01T12:00:00Z', now), null);
  assert.equal(inviteTimeLeft('', now), '');
  assert.equal(isOwnDevice({ principal: 'device:phone' }, { principal: 'device:phone' }), true);
  assert.equal(isOwnDevice({ principal: 'phone' }, { principal: 'phone' }), false);
});

test('isReservedNameConnection flags only a stored machine named local that the app marked', () => {
  const stored = { node: 'local', via: 'ssh', principal: 'device:desktop', reserved_name: true };
  assert.equal(isReservedNameConnection(stored), true);
  // The phone apps never mark one: a machine called local is just a machine there.
  assert.equal(isReservedNameConnection({ ...stored, reserved_name: undefined }), false);
  // This computer's own connection is never the stored machine.
  assert.equal(isReservedNameConnection({ ...stored, via: 'local' }), false);
  assert.equal(isReservedNameConnection({ ...stored, isLocalComputer: true }), false);
  assert.equal(isReservedNameConnection({ node: 'tower', via: 'ssh' }), false);
  assert.equal(isReservedNameConnection(null), false);
});
