import assert from 'node:assert/strict';
import test from 'node:test';
import {
  agreedSends,
  buildToolDefinition,
  canJoinFleet,
  checkAction,
  checkLevel,
  describeCall,
  describeGaps,
  describePlan,
  describeTokenExpiry,
  describeTokenRights,
  describeUpdate,
  groupByDay,
  isLook,
  joinNames,
  machineProblems,
  makeSure,
  mergeHistory,
  nameFoundProjects,
  nameFromAddress,
  parseAsks,
  planRow,
  planSync,
  principalRole,
  readCopies,
  readFrom,
  readMachineEntry,
  settleCopies,
  splitHits,
  summarizeCheckups,
  summarizeSync,
  summarizeVersions,
  syncArgs,
  toolDisplayName,
  toCommandLine,
  toToolName,
  trimLine,
  unexplainedFailures,
  withPrincipalRole,
} from '../manage.js';

test('machines left out are named with the reason, and only other failures stay errors', () => {
  const machines = [
    { name: 'tower', reachable: true },
    { name: 'pi', reachable: true },
    { name: 'studio', reachable: true },
    { name: 'laptop', reachable: false },
    { name: 'nas', reachable: false, asking: true },
    { name: 'den', reachable: true },
  ];
  const reads = new Map([
    ['tower', { value: {} }],
    ['pi', { error: { code: 'unknown_tool' } }],
    ['studio', { error: { code: 'denied' } }],
    ['den', { error: { code: 'failed', message: 'No.' } }],
  ]);
  assert.deepEqual(describeGaps(machines, reads), [
    'This device may not see this on studio.',
    'pi needs a newer Legion.',
    'laptop is off.',
  ]);
  assert.deepEqual(unexplainedFailures(machines, reads).map((f) => f.machines), [['den']]);
  // Machines that failed in the same way are named once.
  reads.set('tower', { error: { ...reads.get('den').error } });
  assert.deepEqual(unexplainedFailures(machines, reads).map((f) => f.machines), [['tower', 'den']]);
  assert.equal(joinNames(['a', 'b', 'c']), 'a, b and c');
});

test('a check-up counts what is wrong and leaves standing advice out', () => {
  const advice = { id: 'policy.exec', group: 'setup', ok: true, warning: true };
  const full = { id: 'disk', group: 'health', ok: false };
  const late = { id: 'update', group: 'health', ok: true, warning: true, fix: { kind: 'update', allowed: true } };
  assert.equal(checkLevel(advice), 'ok');
  const sum = summarizeCheckups(new Map([['tower', { value: { checks: [advice, late, full] } }], ['pi', { value: { checks: [full] }, error: {} }]]));
  assert.equal(sum.machines.length, 1, 'what a machine said before its check failed does not count');
  assert.deepEqual([sum.total, sum.bad, sum.warn], [2, 1, 1]);
  assert.deepEqual(sum.machines[0].findings.map((c) => c.id), ['disk', 'update'], 'what failed comes first');
  assert.equal(checkAction(late, 'tower').tool, 'meta.update');
  assert.equal(checkAction({ ...late, fix: { kind: 'update', allowed: false } }, 'tower'), null);
  const rollback = { id: 'devices.rollback', group: 'health', ok: false };
  assert.equal(checkAction(rollback, 'tower', { owner: true }).args.acknowledge, 'devices-rollback');
  assert.equal(checkAction(rollback, 'tower').tool, undefined, 'only an owner may clear it');
});

test('what a dry run of meta.update means', () => {
  const version = { version: '0.2.0' };
  const run = (installed_version) => ({ previous_version: '0.2.0', installed_version });
  assert.deepEqual(describeUpdate(version, run('0.3.0')), { state: 'new', current: '0.2.0', next: '0.3.0' });
  assert.equal(describeUpdate(version, run('0.2.0')).state, 'current');
  assert.equal(describeUpdate(version, null, { message: 'Refusing to downgrade to 0.1.0' }).state, 'current');
  assert.equal(describeUpdate(version, null, { code: 'unsupported', details: { managed_by: 'deb' } }).manager, 'apt');
  assert.equal(describeUpdate(version, null, { code: 'denied' }).state, 'denied');
  assert.equal(describeUpdate(version, { strange: true }).state, 'unknown', 'an answer it cannot read is not a wait');
  assert.equal(describeUpdate(version).state, 'checking');
  assert.deepEqual(
    describeUpdate({ version: '0.3.0' }, run('0.3.0'), { code: 'timeout' }),
    { state: 'unknown', current: '0.3.0', problem: { code: 'timeout' } },
    'an update found before a look that failed is not offered',
  );

  const rows = (...states) => states.map((state) => ({ state }));
  assert.equal(summarizeVersions(rows('new', 'current'), '0.3.0'), 'Legion 0.3.0 is ready');
  assert.equal(summarizeVersions(rows('current', 'current')), 'Every machine has the newest Legion');
  assert.equal(summarizeVersions(rows('current'), null, false), 'Every machine that answered has the newest Legion');
  assert.equal(summarizeVersions(rows('current', 'package')), 'Nothing to update');
  assert.equal(summarizeVersions(rows('denied', 'denied')), 'This device may not update Legion');
  assert.equal(summarizeVersions(rows('current', 'checking')), 'Looking for a newer Legion…');
  assert.equal(summarizeVersions(rows('unknown', 'unknown')), 'Could not look for a newer Legion');
  assert.equal(summarizeVersions(rows('current', 'unknown')), 'Could not look for a newer Legion everywhere');
});

test('shared settings: what differs, which way it goes and what that gives away', () => {
  const gone = { status: 'error', error: { code: 'unreachable', message: 'No.' } };
  const sum = summarizeSync({
    node: 'tower',
    results: {
      pi: { 'projects.toml': { status: 'changed_here' }, 'fleet.toml': { status: 'same' } },
      studio: { 'policy.toml': { status: 'both' }, 'tools.d/lamp.toml': { status: 'only_there' } },
      den: { 'fleet.toml': { status: 'same' } },
      nas: { 'fleet.toml': gone, 'policy.toml': gone },
      attic: { 'fleet.toml': { status: 'error', error: { code: 'timeout', message: 'No.' } } },
    },
  });
  assert.deepEqual(sum.same, ['den']);
  assert.deepEqual(sum.unreachable, ['attic', 'nas']);
  assert.deepEqual(sum.slow, ['attic'], 'a slow machine is not called off');
  assert.equal(sum.open, 3);
  assert.deepEqual(
    sum.machines.flatMap((m) => m.rows.map((r) => [r.title, r.text, r.move])),
    [
      ['Projects', 'Newer on tower', 'send'],
      ['Roles', 'Changed on both', 'choose'],
      ['lamp', 'Not on tower yet', 'get'],
    ],
  );
  assert.deepEqual(syncArgs('pi', ['fleet.toml'], 'send'), { direction: 'push', machines: ['pi'], documents: ['fleet.toml'] });
  assert.deepEqual(syncArgs('pi', ['fleet.toml'], 'get', { force: true }), { direction: 'pull', from: 'pi', documents: ['fleet.toml'], force: true });
});

const syncOf = (results, node_names) =>
  summarizeSync({
    node: 'tower',
    results: Object.fromEntries(
      Object.entries(results).map(([m, docs]) => [m, Object.fromEntries(Object.entries(docs).map(([d, status]) => [d, { status }]))]),
    ),
    node_names,
  });

test('making all the same says every machine something reaches, also by way of this one', () => {
  const sum = syncOf({
    den: { 'policy.toml': 'same', 'devices.toml': 'same', 'projects.toml': 'same' },
    pi: { 'policy.toml': 'changed_there', 'devices.toml': 'changed_there', 'projects.toml': 'changed_there' },
  });
  assert.deepEqual(describePlan(planSync(sum), sum), [
    'Every device paired with pi gets the same access to tower and den.',
    'A device that was removed on one of them is removed on all.',
    'tower and den follow the roles set on pi.',
    'Projects from pi also go to den.',
  ]);
  // Getting one document brings nothing to the others.
  assert.deepEqual(describePlan(planRow(sum, 'pi', sum.machines[0].rows[0]), sum), ['tower follows the roles set on pi.']);
});

test('only what was agreed to is sent, also when more turned up meanwhile', () => {
  const before = syncOf({ pi: { 'projects.toml': 'changed_here' }, den: { 'projects.toml': 'changed_here' } });
  const now = syncOf(
    { pi: { 'projects.toml': 'changed_here', 'policy.toml': 'changed_here' }, den: { 'projects.toml': 'changed_here' } },
    { den: { status: 'name_mismatch', source: 'host', reported: 'cave' } },
  );
  assert.deepEqual(agreedSends(planSync(before), before, now), [{ machine: 'pi', documents: ['projects.toml'] }]);
});

test('two different newer copies are left to the person, and lists are joined both ways', () => {
  const two = syncOf({ den: { 'policy.toml': 'changed_there' }, pi: { 'policy.toml': 'changed_there' } });
  assert.deepEqual(planSync(two), []);
  const both = syncOf({ pi: { 'devices.toml': 'both', 'favorites.toml': 'both', 'policy.toml': 'both' } });
  assert.deepEqual(both.machines[0].rows.map((r) => r.move), ['join', 'join', 'choose']);
  assert.deepEqual(describePlan(planSync(both), both), [
    'Every device paired with pi gets the same access to tower.',
    'Every device paired with tower gets the same access to pi.',
    'A device that was removed on one of them is removed on all.',
  ]);
});

test('a copy that did not come is not sent on, and is named for everyone it was meant for', () => {
  const before = syncOf({ studio: { 'policy.toml': 'changed_there' }, pi: { 'policy.toml': 'changed_here', 'favorites.toml': 'changed_here' } });
  const said = readCopies({ direction: 'pull', node: 'tower', results: { studio: { 'policy.toml': { status: 'error', error: { code: 'denied', message: 'No.' } } } } });
  assert.deepEqual(agreedSends(planSync(before), before, before, said), [{ machine: 'pi', documents: ['favorites.toml'] }]);
  assert.deepEqual(settleCopies(said, before).map((r) => r.title), ['Roles from studio did not reach tower and pi']);
  // Of the devices only the removals came, and nothing went on to pi.
  const devices = syncOf({ studio: { 'devices.toml': 'changed_there' }, pi: {} });
  const some = readCopies({ direction: 'pull', node: 'tower', results: { studio: { 'devices.toml': { status: 'partial' } } } });
  assert.deepEqual(agreedSends(planSync(devices), devices, devices, some), []);
  assert.deepEqual(settleCopies(some, devices).map((r) => r.title), ['Paired devices from studio did not all reach tower and pi']);

  // Without an answer the next look decides, and where there is none, nobody knows.
  const lost = readCopies({ direction: 'push', node: 'tower', results: { pi: { 'favorites.toml': { status: 'error', error: { code: 'timeout' } } } } });
  assert.deepEqual(settleCopies(lost, syncOf({ pi: { 'policy.toml': 'changed_here' } })), []);
  assert.deepEqual(settleCopies(lost, null).map((r) => r.title), ['Favourites from tower may not have reached pi']);
});

test('a lost answer is looked up, and only a refusal is believed at once', async () => {
  const lost = async () => {
    throw { code: 'timeout' };
  };
  const sure = (work, look) => makeSure('pi', work, look).catch((error) => error);
  assert.equal(await sure(async () => 'made', lost), 'made');
  assert.deepEqual(await sure(async () => Promise.reject({ code: 'denied' }), async () => true), { code: 'denied' });
  assert.equal(await sure(lost, async () => 'found'), 'found');
  // The reason stays: it can also be the machine's own, about another one it did not reach.
  assert.deepEqual(await sure(lost, async () => false), { code: 'timeout' });
  assert.equal((await sure(lost, lost)).unsure, true);
  // One that says nothing at all is looked up too, in the end.
  const never = () => new Promise(() => {});
  assert.equal(await makeSure('pi', never, async () => 'found', 5), 'found');
});

test('a machine that never answers is waited for only so long, and the call is called off', async () => {
  let given = null;
  const link = { call: (tool, args, options) => ((given = options), new Promise(() => {})) };
  const error = await readFrom(link, 'pi', 'fs.list', {}, { ms: 5 }).catch((err) => err);
  assert.deepEqual([error.code, error.machine, given.on, given.signal.aborted], ['timeout', 'pi', 'pi', true]);
});

test('a machine that gets another name is told before and after, and only when something is sent', () => {
  const names = {
    pi: { status: 'name_mismatch', source: 'host', reported: 'raspberrypi' },
    den: { status: 'name_mismatch', source: 'explicit', reported: 'cave' },
  };
  const send = syncOf({ pi: { 'favorites.toml': 'changed_here' } }, names);
  assert.deepEqual(describePlan(planSync(send), send), ['raspberrypi is renamed to pi, its name in your list.']);
  assert.deepEqual(send.oddNames, ['den calls itself cave.']);
  const get = syncOf({ pi: { 'favorites.toml': 'changed_there' } }, names);
  assert.deepEqual(describePlan(planSync(get), get), []);
  const said = readCopies({
    direction: 'push',
    node: 'tower',
    results: { pi: { 'fleet.toml': { status: 'conflict' }, 'favorites.toml': { status: 'pushed' } } },
    node_names: { pi: { status: 'set', source: 'host', reported: 'raspberrypi', conflicts: [{ project: 'site', old_path: '/a' }] } },
  });
  assert.deepEqual(settleCopies(said, null).map((r) => [Boolean(r.bad), r.title]), [
    [true, 'Machines from tower did not reach pi'],
    [false, 'raspberrypi is now called pi'],
  ]);
  assert.equal(said[1].hint, 'These still have the old name: site.');
});

test('adding a machine: names, addresses and what fleet.add would lose', () => {
  assert.equal(nameFromAddress('me@Studio-2.example'), 'studio-2');
  assert.equal(nameFromAddress('me@192.0.2.4'), '');
  assert.deepEqual(machineProblems({ name: 'desk', address: 'me@desk.example', mac: '' }, ['pi']), {});
  assert.deepEqual(Object.keys(machineProblems({ name: 'pi', address: ' ', mac: 'nope' }, ['pi'])), ['name', 'address', 'mac']);
  assert.equal(canJoinFleet({ name: 'desk', os: 'linux' }), true);
  assert.equal(canJoinFleet({ name: 'phone', os: 'android' }), false);
  assert.equal(canJoinFleet({ name: 'desk', os: 'linux', already_listed: true }), false);

  const toml = ['[machines.pi]', 'ssh = "pi.example"', 'program = "/opt/legion" # here', '', '[machines."tower"]', 'ssh = "t"', '[[machines.tower.systems]]', 'name = "linux"'].join('\n');
  assert.deepEqual(readMachineEntry(toml, 'pi'), { found: true, simple: true, keep: { program: '/opt/legion' } });
  assert.equal(readMachineEntry(toml, 'tower').simple, false, 'several systems do not fit one address field');
  assert.equal(readMachineEntry(toml, 'den').found, false);
});

test('a role is set in policy.toml without touching anything else', () => {
  const toml = '# mine\ndefault = "owner"\n\n[principals."agent:claude"]\nrole = "observer" # look only\n\n[principals.phone]\ndevice = true\nrole = "owner"\n';
  assert.equal(withPrincipalRole(toml, 'agent:claude', 'editor'), toml.replace('role = "observer"', 'role = "editor"'));
  assert.equal(withPrincipalRole(toml, 'agent:claude', 'observer'), toml);
  assert.equal(withPrincipalRole(toml, 'agent:codex', 'editor'), `${toml}\n[principals."agent:codex"]\nrole = "editor"\n`);
  assert.equal(withPrincipalRole('a = 1\r\n', 'agent:codex', 'editor'), 'a = 1\r\n\r\n[principals."agent:codex"]\r\nrole = "editor"\r\n');
  assert.equal(withPrincipalRole(toml, 'phone', 'editor'), null, 'a paired device is changed where the device is');
  assert.equal(withPrincipalRole('principals = {}\n', 'agent:codex', 'editor'), null);
  assert.equal(withPrincipalRole('[principals]\n"agent:codex" = { role = "owner" }\n', 'agent:codex', 'editor'), null);
  assert.equal(withPrincipalRole(toml, 'agent:x"]\n[roles.owner', 'editor'), null, 'a name cannot write into the file');
  assert.equal(principalRole(toml, 'agent:claude'), 'observer');
  assert.equal(principalRole(toml, 'agent:codex'), null);
  assert.equal(principalRole(toml, 'phone'), '', 'named, and not to be changed from here');
});

test('tokens say when they end and what they may do', () => {
  const now = Date.parse('2026-03-01T12:00:00Z');
  assert.equal(describeTokenExpiry({}, now), 'Never expires');
  assert.equal(describeTokenExpiry({ expires: '2026-03-02T11:00:00Z' }, now), 'Expires tomorrow');
  const late = new Date(2026, 2, 1, 23, 0).getTime();
  assert.equal(describeTokenExpiry({ expires: new Date(late + 1_800_000).toISOString() }, late), 'Expires today');
  assert.equal(describeTokenExpiry({ expires: new Date(late + 7_200_000).toISOString() }, late), 'Expires tomorrow');
  assert.equal(describeTokenExpiry({ expires: '2026-03-13T12:00:00Z' }, now), 'Expires in 12 days');
  assert.equal(describeTokenExpiry({ expires: '2026-02-01T12:00:00Z' }, now), 'Expired');
  assert.equal(describeTokenRights({ name: 'tv', principal: 'token:tv' }), '');
  assert.equal(describeTokenRights({ name: 'tv', principal: 'phone' }), 'acts as phone');
  assert.equal(describeTokenRights({ name: 'tv', principal: 'owner' }), 'may do everything');
});

test('history shows changes in words, merges repeats, and leaves out what the app asks by itself', () => {
  const at = (minute) => `2026-03-01T12:${String(minute).padStart(2, '0')}:00Z`;
  const entry = (minute, tool, args = {}, more = {}) => ({ time: at(minute), principal: 'owner', tool, outcome: 'ok', args, ...more });
  const effects = new Map([['sys.info', 'read'], ['meta.update', 'admin'], ['fleet.sync', 'admin'], ['exec.run', 'exec']]);
  const log = [
    entry(1, 'sys.info'),
    entry(2, 'meta.update', { dry_run: true }, { outcome: 'failed' }),
    entry(3, 'fleet.sync', {}),
    entry(4, 'config.write.applied', { document: 'policy.toml' }),
    entry(5, 'exec.run', { cmd: 'npm test' }, { principal: 'agent:claude' }),
    entry(6, 'exec.run', { cmd: 'npm test' }, { principal: 'agent:claude' }),
    entry(7, 'fleet.sync', { direction: 'push' }),
  ];
  const rows = mergeHistory(new Map([['tower', log]]), { effects });
  assert.deepEqual(rows.map((r) => [r.title, r.who, r.object, r.count]), [
    ['Shared settings', 'Owner', '', 1],
    ['Ran a command', 'Claude Code', 'npm test', 2],
  ]);
  assert.deepEqual(mergeHistory(new Map([['tower', log]]), { show: 'failed', effects }), [], 'looking for an update is not a failure');
  assert.equal(mergeHistory(new Map([['tower', log]]), { show: 'all', effects }).length, 6);
  assert.equal(isLook(entry(1, 'custom.lamp'), effects), false, 'a tool nobody knows may have changed something');
  assert.equal(describeCall(entry(1, 'ext.define', { name: 'custom.free_the_gpu', cmd: 'x' })).object, 'Free the gpu');

  const now = Date.parse('2026-03-02T12:00:00');
  const days = groupByDay([{ at: now }, { at: now - 86_400_000 }, { at: now - 5 * 86_400_000 }], now, 'en-US');
  assert.deepEqual(days.map((d) => d.label), ['Today', 'Yesterday', 'Wednesday, February 25']);
});

test('a found folder keeps the name its project already has', () => {
  const known = [{ name: 'alpha' }, { name: 'site', repo: 'https://git.example/me/site.git' }, { name: 'beta', path: '/p/beta' }];
  const found = [
    { path: '/p/alpha', name: 'alpha-2' },
    { path: '/p/www', name: 'www', repo: 'https://git.example/me/site.git' },
    { path: '/q/beta', name: 'beta-2' },
  ];
  assert.deepEqual(nameFoundProjects(found, known).map((p) => p.name), ['alpha', 'site', 'beta-2']);
  assert.equal(found[0].name, 'alpha-2');
  // Since the look, someone else gave one name to another folder, and added the other folder.
  const since = [{ name: 'www', path: '/else/www' }, { name: 'docs', path: '/q/beta' }];
  assert.deepEqual(nameFoundProjects(found, since).map((p) => p.name), ['alpha-2', 'www-2']);
});

test('a custom tool is built from plain words and keeps what the form does not show', () => {
  assert.equal(toToolName('Free the GPU'), 'custom.free_the_gpu');
  assert.equal(toToolName('gpu.free'), 'gpu.free');
  assert.equal(toToolName('!'), '');
  assert.equal(toolDisplayName('custom.free_the_gpu'), 'Free the gpu');
  assert.deepEqual(parseAsks('Branch, commit message,, branch'), ['branch', 'commit_message']);
  const typed = { name: 'custom.x', description: ' Does it. ', command: 'run me', effect: 'exec', asks: 'who' };
  assert.deepEqual(buildToolDefinition(typed), {
    name: 'custom.x',
    description: 'Does it.',
    effect: 'exec',
    cmd: 'run me',
    params: { who: { type: 'string', required: true } },
  });
  const shown = { name: 'custom.x', run: ['run', 'me'], timeout_s: 9, cwd: '/srv', params: { who: { type: 'integer' } } };
  const again = buildToolDefinition(typed, shown);
  assert.deepEqual([again.run, again.cmd, again.timeout_s, again.cwd, again.replace], [['run', 'me'], undefined, 9, '/srv', true]);
  assert.deepEqual(again.params, { who: { type: 'integer' } });
});

test('a command saved as separate words keeps them apart when it is edited', () => {
  const run = ['say', "it's two words", '$HOME', ''];
  const line = toCommandLine(run);
  assert.equal(line, `say 'it'\\''s two words' '$HOME' ''`);
  assert.equal(toCommandLine(['C:\\tools\\a.exe', '-v']), 'C:\\tools\\a.exe -v');
  assert.deepEqual(buildToolDefinition({ name: 'x', description: 'x', command: line, effect: 'exec', asks: [] }, { run }).run, run);
});

test('found words are marked as typed, signs and all', () => {
  assert.deepEqual(splitHits('a (b) A (B)', '(b)').filter((p) => p.hit).map((p) => p.text), ['(b)', '(B)']);
  assert.equal(trimLine(`${'x'.repeat(80)}menu`, 'menu'), `…${'x'.repeat(24)}menu`);
  assert.equal(trimLine('   menu', 'menu'), 'menu');
});
