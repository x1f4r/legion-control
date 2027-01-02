import assert from 'node:assert/strict';
import test from 'node:test';

import {
  mayWake,
  createWakeController,
  WAKE_POLL_INTERVAL_MS,
  WAKE_TIMEOUT_MS,
  watchWork,
} from '../wake.js';

function createFakeClock(startMs = 1_000_000) {
  let nowMs = startMs;
  let nextId = 1;
  const intervals = new Map();

  return {
    now: () => nowMs,
    setInterval(fn, ms) {
      const id = nextId++;
      intervals.set(id, { fn, ms, nextAt: nowMs + ms });
      return id;
    },
    clearInterval(id) {
      intervals.delete(id);
    },
    async advance(ms) {
      const target = nowMs + ms;
      while (true) {
        let soonest = null;
        for (const item of intervals.values()) {
          if (item.nextAt <= target && (!soonest || item.nextAt < soonest.nextAt)) {
            soonest = item;
          }
        }
        if (!soonest) break;
        nowMs = soonest.nextAt;
        soonest.nextAt += soonest.ms;
        soonest.fn();
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      }
      nowMs = target;
    },
  };
}

function makeHarness({ wakeAfterPings = 2, canWake = true, allowWake = true, onBackgroundComplete = null, onWakeFailed = null, onMachineAwake = null, wake = null } = {}) {
  const clock = createFakeClock();
  const calls = [];
  let pingCount = 0;
  let laptopReachable = false;

  const machines = () => [
    { name: 'pi', reachable: true, canWake: false },
    { name: 'laptop', reachable: laptopReachable, canWake },
  ];

  const link = {
    async call(tool, args, opts) {
      calls.push({ tool, args, opts });
      if (tool === 'power.wake') {
        if (wake) await wake();
        return { machine: args.machine, awake: false, sent_by: 'pi' };
      }
      if (tool === 'fleet.ping') {
        pingCount += 1;
        if (wakeAfterPings !== Infinity && pingCount >= wakeAfterPings) {
          laptopReachable = true;
          return { results: [{ machine: 'laptop', reachable: true }] };
        }
        return { results: [{ machine: 'laptop', reachable: false }] };
      }
      return { ok: true };
    },
  };

  const controller = createWakeController({
    link,
    clock,
    getMachines: machines,
    getLocalNode: () => 'pi',
    getAllowedSet: () => (allowWake ? new Set(['power.wake', 'fleet.ping']) : new Set(['fleet.ping'])),
    onBackgroundComplete,
    onWakeFailed,
    onMachineAwake,
  });

  return { clock, calls, controller, setReachable: (v) => { laptopReachable = v; } };
}

test('ensureAwake runs immediately when machine is already on, and declines when wake is unavailable', async () => {
  const on = makeHarness();
  on.setReachable(true);
  let ran = 0;
  const res = await on.controller.ensureAwake('laptop', {
    kind: 'screen',
    onContinue: () => { ran += 1; },
  });
  assert.deepEqual(res, { awake: true, woke: false });
  assert.equal(ran, 1);
  assert.equal(on.calls.length, 0);

  const noPerm = makeHarness({ allowWake: false });
  const denied = await noPerm.controller.ensureAwake('laptop', { kind: 'screen' });
  assert.deepEqual(denied, { awake: false, canWake: false });
  assert.equal(noPerm.controller.getState().sheet, null);

  const noWol = makeHarness({ canWake: false });
  const unconfigured = await noWol.controller.ensureAwake('laptop', { kind: 'screen' });
  assert.deepEqual(unconfigured, { awake: false, canWake: false });

  // One that refuses this device is on already.
  const refusing = { name: 'laptop', reachable: false, canWake: true, error: { code: 'denied' } };
  assert.equal(mayWake(refusing, null), false);
  assert.equal(mayWake({ ...refusing, error: null }, null), true);
  assert.equal(noWol.controller.getState().sheet, null);
});

test('two waiters share one wake and one sheet, and each continues exactly once', async () => {
  const { clock, calls, controller } = makeHarness({ wakeAfterPings: 2 });
  let firstRan = 0;
  let secondRan = 0;

  const p1 = controller.ensureAwake('laptop', {
    kind: 'screen',
    label: 'open laptop',
    onContinue: () => { firstRan += 1; },
  });
  const p2 = controller.ensureAwake('laptop', {
    kind: 'transfer',
    onContinue: () => { secondRan += 1; },
  });

  // Still waiting for human confirmation: no power.wake sent yet.
  assert.equal(calls.length, 0);
  const sheet = controller.getState().sheet;
  assert.equal(sheet.machineName, 'laptop');
  assert.equal(sheet.phase, 'prompt');
  assert.equal(sheet.continueText, 'Then: open laptop');

  // Person clicks "Wake it and continue".
  await controller.confirmWake('laptop');
  assert.equal(calls.filter((c) => c.tool === 'power.wake').length, 1);
  assert.equal(controller.getState().sheet.phase, 'waking');

  // After 3 seconds: first ping still off; elapsed shows 3s.
  await clock.advance(WAKE_POLL_INTERVAL_MS);
  assert.equal(calls.filter((c) => c.tool === 'fleet.ping').length, 1);
  assert.equal(controller.getState().sheet.elapsedS, 3);
  assert.equal(firstRan, 0);

  // After 6 seconds: second ping answers -> both waiters run exactly once and sheet closes.
  await clock.advance(WAKE_POLL_INTERVAL_MS);
  const [r1, r2] = await Promise.all([p1, p2]);
  assert.deepEqual(r1, { awake: true, woke: true });
  assert.deepEqual(r2, { awake: true, woke: true });
  assert.equal(firstRan, 1);
  assert.equal(secondRan, 1);
  assert.equal(calls.filter((c) => c.tool === 'power.wake').length, 1);
  assert.equal(controller.getState().sheet, null);
});

test('timeout after 3 minutes shows timeout state and Try again restarts polling', async () => {
  const { clock, calls, controller } = makeHarness({ wakeAfterPings: Infinity });
  const p = controller.ensureAwake('laptop', { kind: 'action' });
  await controller.confirmWake('laptop');

  await clock.advance(WAKE_TIMEOUT_MS);
  const sheet = controller.getState().sheet;
  assert.equal(sheet.phase, 'timeout');
  assert.equal(sheet.machineName, 'laptop');

  // Retrying sends a fresh power.wake and returns to waking phase.
  await controller.retry('laptop');
  assert.equal(calls.filter((c) => c.tool === 'power.wake').length, 2);
  assert.equal(controller.getState().sheet.phase, 'waking');

  controller.dismiss('laptop');
  // Since 'action' is non-forgettable, dismissing while waking keeps it in background; stop cleanly.
  controller.dispose();
  assert.ok(p);
});

test('leaving screen forgets opening a screen or files, but keeps transfers and commands running', async () => {
  const { clock, controller } = makeHarness({ wakeAfterPings: 2 });
  let screenOpened = 0;
  let transferStarted = 0;

  const pScreen = controller.ensureAwake('laptop', {
    kind: 'screen',
    onContinue: () => { screenOpened += 1; },
  });
  const pTransfer = controller.ensureAwake('laptop', {
    kind: 'transfer',
    onContinue: () => { transferStarted += 1; },
  });

  await controller.confirmWake('laptop');
  // User navigates away while waking.
  controller.leaveScreen();
  assert.equal(controller.getState().sheet, null, 'sheet hides when leaving screen');
  const screenResult = await pScreen;
  assert.deepEqual(screenResult, { awake: false, forgotten: true });

  // Machine wakes up 6 seconds later: transfer still runs once, screen stays forgotten.
  await clock.advance(WAKE_POLL_INTERVAL_MS * 2);
  const transferResult = await pTransfer;
  assert.deepEqual(transferResult, { awake: true, woke: true });
  assert.equal(screenOpened, 0);
  assert.equal(transferStarted, 1);
});

test('only work that started behind another screen is announced', async () => {
  const announced = [];
  const { clock, controller } = makeHarness({ onBackgroundComplete: ({ kind }) => announced.push(kind) });
  const transfer = controller.ensureAwake('laptop', { kind: 'transfer', key: 't', onContinue: () => {} });
  const refused = controller.ensureAwake('laptop', { kind: 'command', key: 'c', onContinue: () => false });

  await controller.confirmWake('laptop');
  controller.leaveScreen();
  await clock.advance(WAKE_POLL_INTERVAL_MS * 2);
  await Promise.all([transfer, refused]);
  assert.deepEqual(announced, ['transfer']);
});

test('immediate wake starts directly in waking state, fires onWakeSent', async () => {
  const clock = createFakeClock();
  const calls = [];
  const sent = [];
  let laptopReachable = false;

  const link = {
    async call(tool, args) {
      calls.push({ tool, args });
      if (tool === 'power.wake') return { machine: args.machine, awake: false, sent_by: 'pi' };
      if (tool === 'fleet.ping') return { results: [{ machine: 'laptop', reachable: laptopReachable }] };
      return { ok: true };
    },
  };

  const controller = createWakeController({
    link,
    clock,
    getMachines: () => [
      { name: 'pi', reachable: true, canWake: false },
      { name: 'laptop', reachable: laptopReachable, canWake: true },
    ],
    getLocalNode: () => 'pi',
    getAllowedSet: () => new Set(['power.wake', 'fleet.ping']),
    onWakeSent: (name) => sent.push(name),
  });

  const p = controller.ensureAwake('laptop', { kind: 'wake', immediate: true, forgettable: true });
  await new Promise((done) => setImmediate(done));
  assert.equal(controller.getState().sheet.phase, 'waking');
  assert.equal(calls.filter((c) => c.tool === 'power.wake').length, 1);
  assert.deepEqual(sent, ['laptop']);

  controller.dismiss('laptop');
  assert.equal(controller.getState().sheet, null);
  const res = await p;
  assert.deepEqual(res, { awake: false, forgotten: true });
});

test('wake controller pauses polling and tick timers when hidden and resumes with one ping on return', async () => {
  const clock = createFakeClock();
  const calls = [];
  let visible = true;
  let laptopReachable = false;

  const link = {
    async call(tool, args) {
      calls.push({ tool, args });
      if (tool === 'power.wake') return { machine: args.machine, awake: false, sent_by: 'pi' };
      if (tool === 'fleet.ping') return { results: [{ machine: 'laptop', reachable: laptopReachable }] };
      return { ok: true };
    },
  };

  const controller = createWakeController({
    link,
    clock,
    isVisible: () => visible,
    getMachines: () => [
      { name: 'pi', reachable: true, canWake: false },
      { name: 'laptop', reachable: laptopReachable, canWake: true },
    ],
    getLocalNode: () => 'pi',
    getAllowedSet: () => new Set(['power.wake', 'fleet.ping']),
  });

  const p = controller.ensureAwake('laptop', { kind: 'action', immediate: true });
  await Promise.resolve();
  assert.equal(calls.filter((c) => c.tool === 'power.wake').length, 1);

  // Hide before any ping fires: advancing 30s makes zero fleet.ping calls.
  visible = false;
  controller.onVisibilityChange();
  await clock.advance(30_000);
  assert.equal(calls.filter((c) => c.tool === 'fleet.ping').length, 0, 'hidden wake must send zero pings');

  // Return to foreground: runs exactly one immediate ping and catches up elapsed time.
  laptopReachable = true;
  visible = true;
  controller.onVisibilityChange();
  controller.onVisibilityChange();
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(calls.filter((c) => c.tool === 'fleet.ping').length, 1, 'resuming must send exactly one immediate ping');
  const result = await p;
  assert.deepEqual(result, { awake: true, woke: true });

  // Back after the time is over: it is asked before it is said not to answer.
  laptopReachable = false;
  const late = controller.ensureAwake('laptop', { kind: 'action', immediate: true });
  await Promise.resolve();
  visible = false;
  controller.onVisibilityChange();
  await clock.advance(WAKE_TIMEOUT_MS + 60_000);
  laptopReachable = true;
  visible = true;
  controller.onVisibilityChange();
  assert.deepEqual(await late, { awake: true, woke: true });

  // The same with a question from before it was hidden that is never answered.
  laptopReachable = false;
  const lost = controller.ensureAwake('laptop', { kind: 'action', immediate: true });
  await Promise.resolve();
  const { call } = link;
  link.call = () => new Promise(() => {});
  await clock.advance(WAKE_POLL_INTERVAL_MS);
  visible = false;
  controller.onVisibilityChange();
  await clock.advance(WAKE_TIMEOUT_MS);
  link.call = call;
  laptopReachable = true;
  visible = true;
  controller.onVisibilityChange();
  assert.deepEqual(await lost, { awake: true, woke: true });
  controller.dispose();
});

test('Stop waiting calls off everything for that machine', async () => {
  const { clock, controller } = makeHarness({ wakeAfterPings: 2 });
  const ran = [];
  const command = controller.ensureAwake('laptop', { kind: 'command', key: 'c', onContinue: () => { ran.push('command'); } });
  const transfer = controller.ensureAwake('laptop', { kind: 'transfer', onContinue: () => { ran.push('transfer'); } });
  await controller.confirmWake('laptop');
  assert.equal(controller.waitingWork('c').machineName, 'laptop');

  controller.stop('laptop');
  assert.deepEqual(await Promise.all([command, transfer]), Array(2).fill({ awake: false, cancelled: true }));
  assert.equal(controller.waitingWork('c'), null);
  await clock.advance(WAKE_POLL_INTERVAL_MS * 3);
  assert.deepEqual(ran, []);
});

test('work with a key waits once, in sight of whoever shows it, until it runs or is called off', async () => {
  const announced = [];
  const backgrounds = [];
  const { clock, controller } = makeHarness({
    onBackgroundComplete: ({ kind }) => announced.push(kind),
    // Reading the list of machines again can take long, and nothing waits for it.
    onMachineAwake: () => new Promise(() => {}),
  });
  const work = (key) => ({ kind: 'command', key, onContinue: ({ inBackground }) => { backgrounds.push([key, inBackground]); } });
  const seen = controller.ensureAwake('laptop', work('seen'));
  assert.equal(controller.waitingWork('seen'), null, 'nothing waits before the person said yes');
  await controller.confirmWake('laptop');
  const left = controller.ensureAwake('laptop', work('left'));
  const late = controller.ensureAwake('laptop', work('late'));
  const unwatch = watchWork('seen', () => {});

  controller.dismiss('laptop');
  assert.equal(controller.getState().sheet, null);
  assert.deepEqual(await controller.ensureAwake('laptop', work('seen')), { awake: false, waiting: true });

  controller.cancel('late');
  assert.deepEqual(await late, { awake: false, cancelled: true });
  await clock.advance(WAKE_POLL_INTERVAL_MS * 2);
  await Promise.all([seen, left]);
  assert.deepEqual(backgrounds, [['seen', false], ['left', true]]);
  assert.deepEqual(announced, ['command']);
  assert.equal(controller.waitingWork('seen'), null);
  unwatch();
});

test('a wake that fails after its sheet was closed is told', async () => {
  const failed = [];
  let fail;
  const { controller } = makeHarness({
    onWakeFailed: (name) => failed.push(name),
    wake: () => new Promise((_, reject) => { fail = () => reject(new Error('no')); }),
  });
  // With work that waits, the sheet comes back.
  controller.ensureAwake('laptop', { kind: 'command', key: 'k', immediate: true });
  controller.dismiss('laptop');
  assert.equal(controller.getState().sheet, null);
  fail();
  await new Promise(setImmediate);
  assert.equal(controller.getState().sheet.phase, 'error');
  assert.deepEqual(failed, []);
  controller.dismiss('laptop');
  assert.equal(controller.waitingWork('k'), null);

  // Without, one sentence says it, and it does not touch what was started since.
  controller.ensureAwake('laptop', { kind: 'wake', immediate: true });
  const first = fail;
  controller.dismiss('laptop');
  controller.ensureAwake('laptop', { kind: 'command', key: 'k' });
  first();
  await new Promise(setImmediate);
  assert.deepEqual(failed, ['laptop']);
  assert.equal(controller.getState().sheet.phase, 'prompt');
});

test('a command does not start on the screen that another one is about to replace', async () => {
  const { clock, controller } = makeHarness({ wakeAfterPings: 1 });
  const ran = [];
  const unwatch = watchWork('c', () => {});
  const command = controller.ensureAwake('laptop', {
    kind: 'command', key: 'c', immediate: true, onContinue: ({ inBackground }) => { ran.push(inBackground); },
  });
  controller.ensureAwake('laptop', { kind: 'screen', onContinue: () => { ran.push('open'); } });
  await Promise.resolve();
  await clock.advance(WAKE_POLL_INTERVAL_MS);
  await command;
  assert.deepEqual(ran, [true, 'open']);
  unwatch();
});

test('a wake without an answer holds nothing up', async () => {
  let answer = null;
  const { clock, controller } = makeHarness({ wakeAfterPings: 1, wake: () => new Promise((done) => { answer = done; }) });
  const woke = controller.ensureAwake('laptop', { kind: 'wake', immediate: true });
  await clock.advance(1_000);
  assert.equal(controller.getState().sheet.elapsedS, 1);
  await clock.advance(WAKE_POLL_INTERVAL_MS);
  assert.deepEqual(await woke, { awake: true, woke: true });
  answer();
});

test('a wake whose answer is lost goes on asking, and the cause is kept for the end', async () => {
  const lost = { code: 'timeout', unsure: true, message: 'pi stopped answering' };
  const { clock, controller } = makeHarness({ wakeAfterPings: Infinity, wake: () => Promise.reject(lost) });
  controller.ensureAwake('laptop', { kind: 'command', key: 'k', immediate: true });
  await new Promise(setImmediate);
  assert.equal(controller.getState().sheet.phase, 'waking');
  await clock.advance(WAKE_TIMEOUT_MS + WAKE_POLL_INTERVAL_MS);
  assert.deepEqual([controller.getState().sheet.phase, controller.getState().sheet.error], ['timeout', lost]);
});

test('what waits for a machine that is still asked goes on, asks to wake it, or ends, as it turns out', async () => {
  const asking = { name: 'laptop', canWake: true, reachable: false, asking: true, status: 'asking' };
  const off = { name: 'laptop', canWake: true, reachable: false, status: 'offline' };
  let machine = asking;
  const ran = [];
  const controller = createWakeController({ link: { call: async () => ({}) }, clock: createFakeClock(), getMachines: () => [machine] });
  const turnsOut = (next) => { machine = next; controller.onMachinesChange(); };
  const run = () => controller.ensureAwake('laptop', { kind: 'command', key: 'k', onContinue: () => { ran.push('command'); } });

  let command = run();
  assert.equal(controller.getState().sheet, null);
  assert.ok(controller.waitingWork('k'));
  turnsOut({ ...off, reachable: true, status: 'answering' });
  await command;
  assert.deepEqual(ran, ['command']);

  machine = asking;
  command = run();
  turnsOut({ ...asking, unanswered: true });
  assert.deepEqual(await command, { awake: false, canWake: false, silent: true });
  assert.equal((await run()).silent, true);

  machine = asking;
  command = run();
  turnsOut(off);
  assert.equal(controller.getState().sheet.phase, 'prompt');
  turnsOut({ ...off, reachable: true, status: 'answering' });
  await command;
  assert.deepEqual(ran, ['command', 'command']);
  assert.equal(controller.getState().sheet, null);

  // A screen says itself how its machine stands.
  machine = asking;
  await controller.ensureAwake('laptop', { kind: 'screen', onContinue: () => { ran.push('screen'); } });
  assert.equal(ran.at(-1), 'screen');
});
