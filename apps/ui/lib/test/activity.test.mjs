import assert from 'node:assert/strict';
import test from 'node:test';
import {
  awayReasons,
  machineStanding,
  combineActivity,
  describePlainPermissions,
  describeRolePlain,
  deviceTransferProblem,
  formatActivityDuration,
  formatClock,
  formatDay,
  formatDeviceTransferTitle,
  formatMachinesHeaderSubtitle,
  formatMoment,
  formatPastLine,
  formatPastTransferLine,
  formatTransferAmount,
  formatTransferEta,
  formatTransferFiles,
  friendlyDeviceTransferState,
  friendlyJobName,
  shortLine,
  friendlyJobState,
  groupActivity,
  transferProgressPct,
} from '../activity.js';

test('friendlyJobName keeps the name someone gave and else says the program, never its arguments', () => {
  assert.equal(friendlyJobName({ name: 'Photo backup', command: 'rsync -a photos/ nas:' }), 'Photo backup');
  assert.equal(friendlyJobName({ name: 'Build', command: 'cargo build --release' }), 'Build');
  assert.equal(friendlyJobName({ name: 'proj:website:tests', command: 'npm test' }), 'Tests for website');
  assert.equal(friendlyJobName({ project: 'website', task: 'tests' }), 'Tests for website');
  assert.equal(friendlyJobName({ tool: 'power.restart' }), 'Restart');
  assert.equal(friendlyJobName({ name: 'sleep', command: 'sleep 600' }), 'sleep');
  assert.equal(friendlyJobName({ command: '/usr/bin/mysql --password=secret' }), 'mysql');
  assert.equal(friendlyJobName({ name: 'TOKEN=secret', command: 'TOKEN=secret sudo deploy.sh now' }), 'deploy.sh');
  for (const command of ['for f in *; do rm $f; done', '"$SECRET" run', '$(cat secret)', '']) {
    assert.equal(friendlyJobName({ command }), 'Command');
  }
  assert.equal(friendlyJobName({ name: 'sh' }), 'sh');
  assert.equal(friendlyJobName({}), 'Command');
});

test('friendlyJobName never shows a piece of a value, neither from the command nor from the name its machine made of it', () => {
  // The machine takes the end of the first word.
  const cases = [
    ["NOTE='one", "NOTE='one two three' make"],
    ['PASS="a', 'PASS="a secret b" run'],
    ['PW=a\\', 'PW=a\\ secret make'],
    ['Secret', 'TOKEN=abc/Secret "$X"'],
    ["Secret'", "TOKEN='abc/Secret' make"],
    ['x', "TOKEN='abc/Secret/x y' make"],
    ['Secret…', `TOKEN='abc/Secret${'x'.repeat(80)} y' make`],
    ['Secret', `TOKEN='${'x'.repeat(190)}…`],
    ['X=$(cat', 'X=$(cat secret) make'],
    ['X=`cat', 'X=`cat secret` make'],
    ['PASS=abc;make', 'PASS=abc;make secret'],
    ['PASS=a', 'PASS=a\u00a0secret make'],
    ['secret', 'my-token=abc/secret run'],
    ['2FA=12', '2FA=12 secret'],
    ['PASS=', 'PASS= secret'],
  ];
  for (const [name, command] of cases) {
    assert.equal(friendlyJobName({ name, command }), 'Command', command);
    assert.equal(friendlyJobName({ command }), 'Command', command);
  }
  // What follows can be one word of several, as the machine joins the words of a call with spaces.
  assert.equal(friendlyJobName({ name: 'env', command: 'env PASS=one two make' }), 'env');
  assert.equal(friendlyJobName({ name: 'sudo', command: 'sudo -p/my/secret make' }), 'sudo');
  // A name someone gave stays, and a plain value hides nothing.
  assert.equal(friendlyJobName({ name: 'Nightly', command: "PASS='a b' run" }), 'Nightly');
  assert.equal(friendlyJobName({ name: 'backup', command: 'C:\\Tools\\backup.exe /all' }), 'backup');
  assert.equal(friendlyJobName({ name: 'A=1', command: 'A=1 B=x/y:z ~/bin/run.sh all' }), 'run.sh');
});

test('shortLine cuts a long command in the middle', () => {
  assert.equal(shortLine('make \\\n  all', 60), 'make \\ all');
  const long = shortLine(`rsync -a ${'photos/'.repeat(20)} nas:/volume1/photos/2024`, 60);
  assert.match(long, /^rsync -a photos.*….*photos\/2024$/);
  assert.ok(long.length <= 60);
});

test('friendlyJobState uses plain words by default and exit codes in technical mode', () => {
  assert.deepEqual(friendlyJobState({ state: 'running' }, false), { label: 'Running', cls: 'running' });
  assert.deepEqual(friendlyJobState({ state: 'succeeded', exit_code: 0 }, false), { label: 'Finished', cls: 'done' });
  assert.deepEqual(friendlyJobState({ state: 'failed', exit_code: 1 }, false), { label: 'Failed', cls: 'failed' });
  assert.deepEqual(friendlyJobState({ state: 'cancelled' }, false), { label: 'Stopped', cls: '' });
  assert.deepEqual(friendlyJobState({ state: 'interrupted' }, false), { label: 'Interrupted', cls: '' });

  assert.deepEqual(friendlyJobState({ state: 'succeeded', exit_code: 0 }, true), { label: 'exit 0', cls: 'done' });
  assert.deepEqual(friendlyJobState({ state: 'failed', exit_code: 1 }, true), { label: 'exit 1', cls: 'failed' });
  assert.deepEqual(friendlyJobState({ state: 'cancelled' }, true), { label: 'cancelled', cls: '' });
});

test('groupActivity puts what runs first and the past under its day', () => {
  const now = new Date('2026-06-15T14:00:00').getTime(); // a Monday
  const at = (iso) => new Date(iso).toISOString();
  const groups = groupActivity(
    [
      { id: 'old', state: 'failed', finished: at('2026-05-03T09:00:00') },
      { id: 'run', state: 'running', created: at('2026-06-14T13:00:00') },
      { id: 'noon', state: 'succeeded', finished: at('2026-06-15T12:00:00') },
      { id: 'one', state: 'succeeded', finished: at('2026-06-15T13:00:00') },
      { id: 'yesterday', state: 'succeeded', finished: at('2026-06-14T18:00:00') },
      { id: 'week', state: 'failed', finished: at('2026-06-10T09:00:00') },
      { id: 'year', state: 'succeeded', finished: at('2025-06-10T09:00:00') },
      // A machine whose clock runs ahead has done nothing tomorrow.
      { id: 'ahead', state: 'succeeded', finished: at('2026-06-16T09:00:00') },
    ],
    now,
  );
  assert.deepEqual(
    groups.map((g) => [g.label, g.items.map((i) => i.id)]),
    [
      ['Running now', ['run']],
      ['Today', ['ahead', 'one', 'noon']],
      ['Yesterday', ['yesterday']],
      ['Wednesday', ['week']],
      ['3 May', ['old']],
      ['10 June 2025', ['year']],
    ],
  );
  assert.deepEqual(groupActivity([], now), []);
});

test('this device\'s own transfers join the list in the words of a job', () => {
  const rows = combineActivity(
    [{ id: 'j', state: 'running' }],
    ['queued', 'paused', 'cancelling', 'done', 'failed', 'cancelled'].map((state) => ({ id: state, state })),
  );
  assert.deepEqual(
    rows.map((r) => r.state),
    ['running', 'running', 'running', 'running', 'succeeded', 'failed', 'cancelled'],
  );
  assert.equal(rows[1]._transfer.id, 'queued');
});

test('a past row says when, where, and how long only when that is worth saying', () => {
  assert.equal(formatActivityDuration(3.1, false), 'took 3 s');
  assert.equal(formatActivityDuration(0.2, false), 'took under 1 s');
  assert.equal(formatActivityDuration(3.1, true), '3.1 s');
  assert.equal(formatActivityDuration(124, false), 'took 2 min');
  assert.equal(formatActivityDuration(124, true), '2 min 4 s');

  const job = { machine: 'studio', state: 'succeeded', created: '2026-06-15T12:00:00Z', finished: '2026-06-15T12:00:03.100Z', duration_s: 3.1 };
  const clock = formatClock(job.finished);
  assert.equal(formatPastLine(job), `${clock} on studio`);
  assert.equal(formatPastLine(job, { technical: true }), `${clock} on studio, 3.1 s`);
  assert.equal(formatPastLine({ ...job, duration_s: 124 }), `${clock} on studio, took 2 min`);
  assert.equal(formatPastLine({ ...job, duration_s: 124 }, { includeMachine: false }), `${clock}, took 2 min`);
  assert.equal(formatPastLine({ ...job, state: 'cancelled', duration_s: 124 }), `${clock} on studio`);
  assert.equal(formatPastLine({ ...job, kind: 'transfer' }), `${clock} from studio`);
});

test('days and moments read as a person says them', () => {
  const now = new Date('2026-06-15T14:00:00').getTime();
  const clock = formatClock(new Date('2026-06-15T09:30:00').getTime());
  assert.equal(formatDay(new Date('2026-06-14T23:59:00').getTime(), now), 'Yesterday');
  assert.equal(formatMoment(new Date('2026-06-15T09:30:00').getTime(), now), clock);
  assert.equal(formatMoment(new Date('2026-06-14T09:30:00').getTime(), now), `yesterday ${clock}`);
  assert.equal(formatMoment(new Date('2026-06-10T09:30:00').getTime(), now), `Wednesday ${clock}`);
  assert.equal(formatMoment(new Date('2026-05-03T09:30:00').getTime(), now), `3 May, ${clock}`);
  assert.equal(formatMoment('nonsense', now), '');
});

test('why nothing comes from machines is said for each reason, and a refusal is never called off', () => {
  const off = { status: 'offline', reachable: false };
  const machines = [
    { ...off, name: 'laptop' }, { ...off, name: 'nas' }, { ...off, name: 'pi', error: { code: 'denied' } },
    { name: 'attic', reachable: true, unanswered: true }, { name: 'tower', reachable: true }, { name: 'studio', status: 'asking', asking: true },
  ];
  assert.deepEqual(machines.map(machineStanding), ['off', 'off', 'refused', 'silent', 'on', 'asking']);
  assert.deepEqual(awayReasons(machines), ['laptop and nas are off', 'attic is not reachable', 'pi refused this device']);
});

test('the header subtitle reads in plain words', () => {
  assert.equal(
    formatMachinesHeaderSubtitle([
      { reachable: true },
      { reachable: true },
      { reachable: true },
      { reachable: false },
    ]),
    '3 are on, 1 is off',
  );
});

test('describePlainPermissions summarizes cleanly', () => {
  const tools = [
    { name: 'sys.info', effect: 'read' },
    { name: 'fs.write', effect: 'write' },
    { name: 'exec.run', effect: 'exec' },
    { name: 'power.restart', effect: 'power' },
    { name: 'device.invite', effect: 'admin' },
  ];
  assert.equal(
    describePlainPermissions(
      { role: 'operator', tools: ['sys.info', 'fs.write', 'exec.run', 'power.restart'] },
      tools,
    ),
    'May do everything except change permissions',
  );
  assert.equal(
    describePlainPermissions({ role: 'observer', tools: ['sys.info'] }, tools),
    'Look only',
  );
  assert.equal(
    describePlainPermissions(
      { role: 'owner', tools: tools.map((t) => t.name) },
      tools,
    ),
    'May do everything',
  );
  // Before the list of tools is read, only the role says something.
  const names = tools.map((t) => t.name);
  assert.equal(describePlainPermissions({ role: 'owner', tools: names }, []), 'May do everything');
  assert.equal(describePlainPermissions({ role: 'operator', tools: names }, []), '');
});

test('roles read plainly', () => {
  assert.equal(describeRolePlain('owner'), 'do everything on this machine');
  assert.equal(describeRolePlain('operator'), 'do everything except change permissions');
  assert.equal(describeRolePlain('observer'), 'look only');
});

test('transfer job and device transfer formatting uses plain words by default and paths in technical mode', () => {
  assert.equal(transferProgressPct({ bytes_done: 498_000_000, bytes_total: 1_200_000_000 }), 42);
  assert.equal(formatTransferEta(498_000_000, 1_200_000_000, 12_000_000), '1 min left');
  assert.equal(formatTransferEta(0, 220, 10), '25 s left');
  assert.equal(formatTransferEta(0, 20, 10), 'Almost done');
  assert.equal(formatTransferEta(0, 48_000, 10), '1 h 20 min left');
  assert.equal(formatTransferEta(0, 220, 0), '');

  const runningTransfer = {
    kind: 'transfer',
    title: 'Copying Arrival.mp4 to pi',
    machine: 'tower',
    state: 'running',
    progress: { bytes_done: 498_000_000, bytes_total: 1_200_000_000, rate: 12_000_000 },
  };
  assert.equal(friendlyJobName(runningTransfer), 'Copying Arrival.mp4 to pi');
  assert.equal(formatTransferAmount(runningTransfer.progress), '498 MB of 1.2 GB');
  assert.equal(formatTransferAmount(runningTransfer.progress, true), '498000000 of 1200000000 B');
  assert.equal(formatTransferAmount({ bytes_done: 498_000_000 }), '498 MB');
  assert.equal(formatTransferFiles({ files_done: 2, files_total: 6 }), '2 of 6 files');
  assert.equal(formatTransferFiles({ files_done: 0, files_total: 1 }), '');

  const doneDl = {
    id: 'dt-1',
    direction: 'download',
    machine: 'tower',
    path: '/home/me/Tickets.pdf',
    localPath: 'Downloads/Legion/Tickets.pdf',
    name: 'Tickets.pdf',
    state: 'done',
    bytes_done: 310_000,
    bytes_total: 310_000,
    hash: 'blake3:88f12c09aa7b34e2c51d0e89',
    canOpen: true,
  };
  assert.equal(formatDeviceTransferTitle(doneDl, false), 'Downloaded Tickets.pdf');
  const clock = formatClock('2026-06-15T12:00:00Z');
  const finished = { ...doneDl, finished: '2026-06-15T12:00:00Z' };
  assert.equal(formatPastTransferLine(finished), `${clock} from tower, 310 KB`);
  assert.equal(formatPastTransferLine({ ...finished, direction: 'upload' }), `${clock}, 310 KB`);
  assert.equal(deviceTransferProblem(doneDl), '');
  // What simply finished has no word.
  assert.deepEqual(friendlyDeviceTransferState(doneDl, false), { label: '', cls: 'done' });
  assert.match(formatDeviceTransferTitle(doneDl, true), /tower:\/home\/me\/Tickets\.pdf/);
  assert.match(formatPastTransferLine(finished, true), /310000 B/);

  const runningDl = {
    direction: 'download',
    name: 'Beach.mp4',
    state: 'running',
    bytes_done: 210_000_000,
    bytes_total: 840_000_000,
  };
  assert.equal(formatDeviceTransferTitle(runningDl, false), 'Downloading Beach.mp4');
  assert.deepEqual(friendlyDeviceTransferState(runningDl, false), { label: '25%', cls: 'running' });
  assert.equal(friendlyDeviceTransferState({ ...runningDl, machine: 'tower', waiting: true }).label, 'Waiting for tower');

  const cancellingDl = {
    direction: 'download',
    name: 'Beach.mp4',
    state: 'cancelling',
    error: { code: 'failed', message: 'Could not remove Beach.mp4: file in use.' },
  };
  assert.equal(formatDeviceTransferTitle(cancellingDl, false), 'Download Beach.mp4');
  assert.equal(
    deviceTransferProblem(cancellingDl, { deviceNoun: 'computer', technical: false }),
    'Could not remove Beach.mp4: file in use.',
  );
  assert.deepEqual(friendlyDeviceTransferState(cancellingDl, false), { label: 'Cancelling', cls: 'failed' });
  assert.deepEqual(friendlyDeviceTransferState({ ...cancellingDl, error: null }, false), {
    label: 'Cancelling',
    cls: '',
  });
  assert.equal(
    deviceTransferProblem({ ...cancellingDl, error: null }, { deviceNoun: 'phone', technical: false }),
    'Removing what was copied.',
  );
  assert.equal(deviceTransferProblem({ ...cancellingDl, direction: 'upload', error: null }), '', 'what was sent stays');
  const unread = { code: 'failed', message: 'The file to upload could no longer be read.' };
  const failedUl = { direction: 'upload', name: 'a', machine: 'tower', state: 'failed', error: unread };
  assert.equal(deviceTransferProblem(failedUl), unread.message, 'the file is not on tower');
  const inPart = { direction: 'upload', name: 'Trip', finished: '2026-07-01T14:16:00', unsent: { names: [], count: 22, total: 40 } };
  for (const state of ['cancelled', 'failed']) assert.match(formatPastTransferLine({ ...inPart, state }), /, 18 of 40 sent$/);
  assert.match(formatPastTransferLine({ ...inPart, state: 'failed', unsure: true }), /, at least 18 of 40 sent$/);
  assert.match(formatPastTransferLine({ ...inPart, state: 'cancelled', unsent: null, unsure: true }), /, may have arrived$/);
  const cancellingProtocolErr = {
    ...cancellingDl,
    error: { code: 'unknown_tool', message: 'Unknown tool: fs.remove', machine: 'studio' },
  };
  const plainCancelErr = deviceTransferProblem(cancellingProtocolErr, {
    deviceNoun: 'phone',
    technical: false,
  });
  assert.ok(!plainCancelErr.includes('fs.remove'), `Cancelling error must use plain formatting: ${plainCancelErr}`);
  assert.match(
    deviceTransferProblem(cancellingProtocolErr, { deviceNoun: 'phone', technical: true }),
    /fs\.remove/,
  );
});
