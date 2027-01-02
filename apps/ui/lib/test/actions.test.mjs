import assert from 'node:assert/strict';
import test from 'node:test';
import { findActionById, jumpIndex, powerChoices, resolveActions, searchJump } from '../actions.js';

const SAMPLE_TOOLS = [
  { name: 'power.sleep', effect: 'power' },
  { name: 'power.wake', effect: 'power' },
  { name: 'power.restart', effect: 'power' },
  { name: 'power.shutdown', effect: 'power' },
  { name: 'fs.list', effect: 'read' },
  { name: 'fs.transfer', effect: 'write' },
  { name: 'exec.run', effect: 'exec' },
  { name: 'meta.update', effect: 'admin' },
  { name: 'proj.list', effect: 'read' },
  { name: 'svc.list', effect: 'read' },
  { name: 'meta.doctor', effect: 'read' },
  { name: 'fleet.ping', effect: 'read' },
  { name: 'fleet.add', effect: 'admin' },
];
const ALL = new Set(SAMPLE_TOOLS.map((t) => t.name));
const TOWER = {
  name: 'tower',
  reachable: true,
  power: { targets: [{ name: 'Windows' }], pending: null },
};
const PI = { name: 'pi', reachable: false, canWake: true };
const titles = (entries) => entries.map((e) => e.title);

test('actions follow the live catalogue and say plainly why one is refused', () => {
  const allowed = new Set(['power.sleep', 'power.wake', 'power.restart', 'power.shutdown', 'fs.list', 'exec.run']);
  const actions = resolveActions({ tools: SAMPLE_TOOLS, allowedSet: allowed, whoami: { role: 'operator' } });
  const update = actions.find((a) => a.id === 'update');
  assert.equal(update.allowed, false);
  assert.equal(update.reason, 'Only an owner can do this');
  assert.equal(actions.find((a) => a.id === 'sleep').allowed, true);

  const none = resolveActions({
    tools: SAMPLE_TOOLS,
    allowedSet: new Set(['meta.whoami']),
    whoami: { role: 'guest' },
  });
  assert.equal(none.some((a) => a.allowed), false);

  const older = SAMPLE_TOOLS.filter((t) => t.name !== 'meta.update');
  assert.equal(findActionById('update', older), null, 'A tool the node lacks is not offered');
  assert.equal(findActionById('sleep', SAMPLE_TOOLS)?.tool, 'power.sleep');
});

test('every action the Actions page had is found by "Jump to"', () => {
  const index = jumpIndex({ machines: [TOWER, PI], tools: SAMPLE_TOOLS, allowedSet: ALL });
  for (const [query, title] of [
    ['sleep tower', 'Sleep tower'],
    ['wake pi', 'Wake pi'],
    ['tower reboot', 'Restart tower'],
    ['restart tower', 'Restart tower'],
    ['windows', 'Restart tower into Windows'],
    ['shut down tower', 'Shut down tower'],
    ['tower files', 'Files on tower'],
    ['command tower', 'Run a command on tower'],
    ['services tower', 'Services on tower'],
    ['projects tower', 'Projects on tower'],
    ['copy', 'Files'],
    ['update legion', 'Update your machines'],
    ['update your machines', 'Update your machines'],
    ['ping', 'Check machines'],
    ['add a machine', 'Add a machine'],
  ]) {
    assert.ok(titles(searchJump(index, query)).includes(title), `"${query}" finds "${title}"`);
  }
  assert.equal(searchJump(index, 'restart tower')[0].title, 'Restart tower');
  assert.deepEqual(searchJump(index, 'xyznoresult'), []);
});

test('"Jump to" lists only what this device may do', () => {
  const index = jumpIndex({
    machines: [TOWER, PI],
    tools: SAMPLE_TOOLS,
    allowedSet: new Set(['fs.list']),
    whoami: { role: 'guest' },
  });
  assert.equal(index.some((e) => e.power), false);
  assert.equal(index.some((e) => e.group === 'Actions'), false);
  assert.ok(titles(index).includes('Files on tower'));
});

test('tool names are searchable in technical mode only', () => {
  const source = { machines: [TOWER], tools: SAMPLE_TOOLS, allowedSet: ALL };
  assert.deepEqual(searchJump(jumpIndex(source), 'meta.update'), []);
  assert.ok(!titles(jumpIndex(source)).includes('Copy between machines'));
  const tech = searchJump(jumpIndex({ ...source, technical: true }), 'meta.update');
  assert.equal(tech[0].href, '#/actions/all/meta.update');
});

test('powerChoices offers the verbs that apply and gives a reason only for a refusal', () => {
  const on = powerChoices(TOWER, { allowedSet: ALL });
  assert.deepEqual(on.items.map((i) => i.label), ['Sleep', 'Restart', 'Restart into Windows', 'Shut down']);
  assert.equal(on.items.some((i) => i.reason), false);

  const refused = powerChoices(TOWER, { allowedSet: new Set(), whoami: { role: 'guest' } });
  assert.ok(refused.items.every((i) => i.reason === 'Power controls are not allowed on this device'));

  assert.deepEqual(powerChoices(PI, { allowedSet: ALL }).items.map((i) => [i.label, i.reason]), [['Wake', null]]);
  assert.match(powerChoices({ ...PI, canWake: false }, { allowedSet: ALL }).items[0].reason, /not set up/);
  assert.deepEqual(powerChoices(PI, { allowedSet: ALL, wakePending: true }).items, []);

  const pending = powerChoices(
    { ...TOWER, power: { targets: [], pending: { action: 'restart' } } },
    { allowedSet: new Set(['power.cancel']) },
  );
  assert.deepEqual(pending.items, [], 'A second action is not offered while one is pending');
  assert.equal(pending.canCancel, true);
});
