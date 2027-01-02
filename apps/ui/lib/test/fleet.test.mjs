import assert from 'node:assert/strict';
import test from 'node:test';
import {
  callWithTimeout,
  hydrateFleetCache,
  isOn,
  pickShown,
  refreshFleetProgressive,
  serializeFleetCache,
} from '../fleet.js';
import { machineStanding } from '../activity.js';

test('serializeFleetCache keeps only non-secret machine fields and hydrateFleetCache restores them', () => {
  const saved = serializeFleetCache(
    'tower',
    [
      {
        name: 'tower',
        thisNode: true,
        reachable: true,
        os: 'linux',
        arch: 'x86_64',
        system: 'linux',
        version: '0.1.0',
        canWake: false,
        lastSeenAt: 1700000000000,
        jobs: [{ id: 'j-1', command: 'secret-cmd --token=xyz' }],
        error: { message: 'private detail' },
        sys: { hostname: 'tower' },
      },
      {
        name: 'laptop',
        thisNode: false,
        reachable: false,
        os: 'linux',
        arch: 'x86_64',
        system: null,
        version: null,
        canWake: true,
        byHand: 'tower',
        lastSeenAt: 1699990000000,
      },
    ],
    1700000050000,
  );

  const json = JSON.stringify(saved);
  assert.ok(!json.includes('secret-cmd'));
  assert.ok(!json.includes('private detail'));
  assert.equal(saved.node, 'tower');
  assert.equal(saved.savedAt, 1700000050000);
  assert.equal(saved.machines.length, 2);

  const hydrated = hydrateFleetCache(saved, 'tower');
  assert.ok(hydrated);
  assert.equal(hydrated.stale, true);
  assert.equal(hydrated.cachedAt, 1700000050000);
  assert.equal(hydrated.machines[0].name, 'tower');
  assert.equal(hydrated.machines[0].status, 'asking');
  assert.equal(hydrated.machines[1].name, 'laptop');
  assert.equal(hydrated.machines[1].status, 'offline');
  assert.equal(hydrated.machines[1].asking, false);
  assert.equal(hydrated.machines[1].canWake, true);
  assert.equal(hydrated.machines[1].byHand, 'tower');
  assert.equal(hydrated.machines[1].lastSeenAt, 1699990000000);

  // Different node does not reuse another node's cached fleet.
  assert.equal(hydrateFleetCache(saved, 'other'), null);
});

test('refreshFleetProgressive keeps previously-off machines offline without asking and throttles rechecks', async () => {
  const pinged = [];
  const link = {
    async call(tool, args = {}) {
      if (tool === 'fleet.list') {
        return {
          node: 'tower',
          machines: [
            { name: 'tower', this_node: true, systems: [], wake_via: [] },
            { name: 'laptop', this_node: false, systems: [], wake_via: ['pi'] },
          ],
        };
      }
      if (tool === 'meta.version') return { version: '0.1.0', os: 'linux', arch: 'x86_64' };
      if (tool === 'sys.info') return { os: { family: 'linux', arch: 'x86_64' }, uptime_s: 10, cpu: { usage_pct: 5 }, memory: { total: 100, used: 10 }, disks: [], gpus: [] };
      if (tool === 'job.list') return { jobs: [] };
      if (tool === 'power.status') return { system: 'linux', busy: { state: 'idle', reasons: [] } };
      if (tool === 'fleet.ping') {
        pinged.push(...(args.machines || []));
        return { results: [{ machine: 'laptop', reachable: false, error: { code: 'unreachable', message: 'Off' } }] };
      }
      throw new Error(`unexpected ${tool}`);
    },
  };

  const t0 = 1_700_000_000_000;
  const cached = serializeFleetCache(
    'tower',
    [
      { name: 'tower', thisNode: true, reachable: true, lastSeenAt: t0 },
      { name: 'laptop', thisNode: false, reachable: false, lastSeenAt: t0 - 86_400_000, lastCheckedAt: t0 },
    ],
    t0,
  );
  const hydrated = hydrateFleetCache(cached, 'tower');

  // Within 2 minutes and not forced: laptop stays offline and is not pinged.
  const seenStatuses = [];
  await refreshFleetProgressive({
    link,
    localNode: 'tower',
    initialMachines: hydrated.machines,
    now: () => t0 + 30_000,
    onUpdate(snap) {
      const m = snap.machines.find((x) => x.name === 'laptop');
      if (m) seenStatuses.push(m.status);
    },
  });
  assert.deepEqual(pinged, []);
  assert.ok(seenStatuses.every((s) => s === 'offline'));

  // Explicit pull-to-refresh (forceOffline: true) checks quietly while staying offline (never asking).
  seenStatuses.length = 0;
  await refreshFleetProgressive({
    link,
    localNode: 'tower',
    initialMachines: hydrated.machines,
    forceOffline: true,
    now: () => t0 + 35_000,
    onUpdate(snap) {
      const m = snap.machines.find((x) => x.name === 'laptop');
      if (m) seenStatuses.push(m.status);
    },
  });
  assert.deepEqual(pinged, ['laptop']);
  assert.ok(seenStatuses.every((s) => s === 'offline'));

  // One that is waking is looked for each time, also where machines that are off are not.
  for (const checkOffline of [true, false]) {
    pinged.length = 0;
    await refreshFleetProgressive({
      link,
      localNode: 'tower',
      initialMachines: hydrated.machines,
      checkOffline,
      waking: new Set(['laptop']),
      now: () => t0 + 30_000,
      onUpdate() {},
    });
    assert.deepEqual(pinged, ['laptop']);
  }
});

test('refreshFleetProgressive shows local node first, pings once per remote, and skips detail calls for offline machines', async () => {
  const calls = [];
  let releaseDeadPing;
  const deadPingPromise = new Promise((resolve) => {
    releaseDeadPing = resolve;
  });

  const link = {
    async call(tool, args = {}, opts = {}) {
      calls.push({ tool, args, on: opts.on || null });
      if (tool === 'fleet.list') {
        return {
          node: 'tower',
          machines: [
            { name: 'tower', this_node: true, systems: [], wake_via: [] },
            { name: 'pi', this_node: false, systems: [], wake_via: [] },
            { name: 'dead', this_node: false, systems: [], wake_via: ['pi'] },
          ],
        };
      }
      if (tool === 'meta.version') {
        return { version: '0.1.0', os: 'linux', arch: 'x86_64' };
      }
      if (tool === 'fleet.ping') {
        const target = args.machines?.[0];
        if (target === 'pi') {
          return {
            results: [
              { machine: 'pi', reachable: true, os: 'linux', arch: 'aarch64', version: '0.1.0', latency_ms: 5 },
            ],
          };
        }
        if (target === 'dead') {
          return deadPingPromise;
        }
      }
      if (tool === 'sys.info') {
        const who = opts.on || 'tower';
        return {
          os: { family: 'linux', arch: who === 'pi' ? 'aarch64' : 'x86_64' },
          uptime_s: 120,
          cpu: { usage_pct: 10 },
          memory: { total: 1000, used: 200 },
          disks: [],
          gpus: [],
        };
      }
      if (tool === 'job.list') {
        return { jobs: [] };
      }
      if (tool === 'power.status') {
        return { system: 'linux', busy: { state: 'idle', reasons: [] } };
      }
      throw new Error(`unexpected tool ${tool}`);
    },
  };

  const snapshots = [];
  const run = refreshFleetProgressive({
    link,
    localNode: 'tower',
    onUpdate(snap) {
      snapshots.push(structuredClone(snap));
    },
    now: () => 1700000100000,
  });

  // Wait a couple ticks for tower and pi to answer while dead is still pending.
  await new Promise((r) => setTimeout(r, 25));

  const mid = snapshots.at(-1);
  assert.ok(mid, 'expected progressive updates before dead machine settled');
  const towerMid = mid.machines.find((m) => m.name === 'tower');
  const piMid = mid.machines.find((m) => m.name === 'pi');
  const deadMid = mid.machines.find((m) => m.name === 'dead');
  assert.equal(towerMid.status, 'answering');
  assert.equal(piMid.status, 'answering');
  assert.equal(deadMid.status, 'asking');

  // Now fail the dead ping.
  releaseDeadPing({
    results: [
      {
        machine: 'dead',
        reachable: false,
        error: { code: 'unreachable', message: 'Timed out.', hint: 'Check power.', machine: 'dead' },
      },
    ],
  });

  const finalSnap = await run;
  assert.equal(finalSnap.stale, false);
  const deadFinal = finalSnap.machines.find((m) => m.name === 'dead');
  assert.equal(deadFinal.status, 'offline');
  assert.equal(deadFinal.reason, 'Timed out.');

  // Dead machine received only fleet.ping, never sys.info/job.list/power.status.
  const callsForDead = calls.filter(
    (c) => c.on === 'dead' || (c.tool === 'fleet.ping' && c.args?.machines?.includes('dead')),
  );
  assert.deepEqual(
    callsForDead.map((c) => c.tool),
    ['fleet.ping'],
  );
});

const silence = { code: 'unreachable', message: 'Did not answer.' };
const known = (name, more = {}) => ({
  name, status: 'answering', reachable: true, lastSeenAt: 1, sys: { os: { family: 'linux' } }, thisNode: name === 'tower', ...more,
});
/** A link whose machines answer only while `up` names them. With `app`, each can be asked by itself. */
function partlyUp(up, { app = false } = {}) {
  return {
    kind: app ? 'app' : 'http',
    async call(tool, args = {}, { on = null } = {}) {
      if (!up.has('tower') && (!app || !on || on === 'tower')) throw silence;
      if (tool === 'fleet.list') return { node: 'tower', machines: ['tower', 'pi', 'nas'].map((name) => ({ name, this_node: name === 'tower' })) };
      if (tool === 'fleet.ping') return { results: [{ machine: args.machines[0], reachable: up.has(args.machines[0]), error: silence }] };
      if (on && !up.has(on)) throw silence;
      if (tool === 'sys.info') return { os: { family: 'linux' } };
      if (tool === 'job.list') return { jobs: [] };
      return {};
    },
  };
}
const states = (snap) => snap.machines.map((m) => `${m.name} ${m.reachable ? 'on' : m.status}`).sort();

test('a device that reaches nothing keeps what it knew, says so, and sees every machine again at the next answer', async () => {
  for (const app of [false, true]) {
    const up = new Set();
    const link = partlyUp(up, { app });
    let last = null;
    const before = [known('tower'), known('pi', { canWake: true }), known('nas', { byHand: 'tower' })];
    await assert.rejects(
      refreshFleetProgressive({ link, localNode: 'tower', initialMachines: before, onUpdate: (snap) => { last = snap; } }),
      { code: 'unreachable', message: 'No machine can be reached right now.', details: { reason: 'cut_off' } },
    );
    await new Promise((r) => setTimeout(r, 120));
    assert.deepEqual(states(last), ['nas on', 'pi on', 'tower on']);
    assert.equal(last.heard, false);
    // They were on, and nobody hears them now.
    assert.ok(last.machines.every((m) => m.unanswered && !isOn(m)));
    assert.equal(last.machines.find((m) => m.name === 'pi').canWake, true);
    assert.deepEqual(last.machines.map((m) => m.byHand).sort(), ['', '', 'tower']);

    ['tower', 'pi'].forEach((name) => up.add(name));
    const back = await refreshFleetProgressive({ link, localNode: 'tower', initialMachines: last.machines });
    assert.deepEqual(states(back), ['nas offline', 'pi on', 'tower on']);
    assert.equal(back.heard, true);
    assert.ok(back.machines.every((m) => !m.unanswered));
  }
});

test('in the app, a silent chosen machine does not take the others with it', async () => {
  const link = partlyUp(new Set(['pi']), { app: true });
  const settled = await refreshFleetProgressive({
    link, localNode: 'tower', initialMachines: [known('tower'), known('pi'), known('nas')],
  });
  assert.deepEqual(states(settled), ['nas offline', 'pi on', 'tower offline']);
});

test('in the app, a machine that refuses this device has answered', async () => {
  const refusal = { code: 'denied', message: 'No.', details: { reason: 'device_removed_or_unknown' } };
  const link = { kind: 'app', call: (tool, args, { on }) => Promise.reject(on === 'pi' ? refusal : silence) };
  const settled = await refreshFleetProgressive({ link, localNode: 'tower', initialMachines: [known('tower'), known('pi')] });
  assert.deepEqual(states(settled), ['pi offline', 'tower offline']);
  assert.equal(settled.machines.find((m) => m.name === 'pi').error, refusal);
});

test('a first machine that refuses this device does not hide the others, in the app and in a browser', async () => {
  const refusal = { code: 'denied', message: 'No.', details: { reason: 'device_removed_or_unknown' } };
  const initialMachines = [known('tower'), known('pi'), known('nas')];
  const ofTower = (on) => !on || on === 'tower';
  const app = partlyUp(new Set(['tower', 'pi']), { app: true });
  const inApp = await refreshFleetProgressive({
    link: { ...app, call: (tool, args, options) => (ofTower(options.on) ? Promise.reject(refusal) : app.call(tool, args, options)) },
    localNode: 'tower', initialMachines,
  });
  assert.deepEqual(states(inApp), ['nas offline', 'pi on', 'tower offline']);
  assert.equal(inApp.error, refusal);
  assert.equal(inApp.machines.find((m) => m.name === 'tower').error, refusal);

  // There everything goes through tower, so its refusal says nothing about the others.
  const inBrowser = await refreshFleetProgressive({ link: { kind: 'http', call: () => Promise.reject(refusal) }, localNode: 'tower', initialMachines });
  assert.deepEqual(inBrowser.machines.map((m) => `${m.name} ${machineStanding(m)}`).sort(), ['nas silent', 'pi silent', 'tower refused']);
});

test('a machine that never answered is not said to be checked for ever', async () => {
  const up = new Set();
  const asked = { name: 'tower', thisNode: true, status: 'asking', reachable: false, asking: true };
  let last = null;
  const refresh = () => refreshFleetProgressive({
    link: partlyUp(up), localNode: 'tower', initialMachines: last?.machines || [asked, { ...asked, name: 'pi', thisNode: false }], onUpdate: (snap) => { last = snap; },
  });
  await assert.rejects(refresh());
  assert.deepEqual(last.machines.map((m) => m.unanswered), [true, true]);
  await assert.rejects(refresh());
  assert.deepEqual(last.machines.map((m) => m.unanswered), [true, true]);
  ['tower', 'pi'].forEach((name) => up.add(name));
  assert.deepEqual(states(await refresh()), ['nas offline', 'pi on', 'tower on']);
});

test('a machine nobody hears any more is neither on nor off, and one lost answer changes nothing', async () => {
  const link = partlyUp(new Set(['tower', 'pi', 'nas']));
  const { call } = link;
  let toLose = 0;
  link.call = (tool, args, options) =>
    tool === 'fleet.ping' && args.machines[0] === 'pi' && toLose-- > 0 ? Promise.reject(silence) : call(tool, args, options);
  let machines = [known('tower'), known('pi')];
  for (const [lost, isHeard] of [[1, true], [2, false], [0, true]]) {
    toLose = lost;
    ({ machines } = await refreshFleetProgressive({ link, localNode: 'tower', initialMachines: machines }));
    assert.deepEqual(states({ machines }), ['nas on', 'pi on', 'tower on']);
    assert.equal(isOn(machines.find((m) => m.name === 'pi')), isHeard);
  }
});

test('refreshFleetProgressive shows a new machine at once and passes newer figures on together', async () => {
  let load = 10;
  const names = ['tower', 'pi', 'studio'];
  const link = {
    async call(tool, args = {}) {
      // Every answer arrives on its own, as it does from real machines.
      await new Promise((r) => setTimeout(r, 1 + Math.random() * 4));
      if (tool === 'fleet.list') return { node: 'tower', machines: names.map((name) => ({ name, this_node: name === 'tower' })) };
      if (tool === 'fleet.ping') return { results: [{ machine: args.machines[0], reachable: true, os: 'linux' }] };
      if (tool === 'sys.info') return { os: { family: 'linux' }, cpu: { usage_pct: load } };
      if (tool === 'job.list') return { jobs: [] };
      if (tool === 'power.status') return { system: 'linux', busy: { state: 'idle' } };
      return { version: '0.1.0' };
    },
  };
  const refresh = async (initialMachines) => {
    const shown = [];
    const last = await refreshFleetProgressive({ link, localNode: 'tower', initialMachines, onUpdate: (snap) => shown.push(snap) });
    assert.equal(shown.at(-1), last);
    return { shown, last };
  };

  const first = await refresh([]);
  const outline = (snap) => snap.machines.map((m) => `${m.name} ${m.status} ${Boolean(m.sys)}`).join();
  const steps = new Set(first.shown.map(outline));
  assert.ok(steps.size >= 4, 'each machine appears by itself');

  load = 90;
  const second = await refresh(first.last.machines);
  assert.ok(second.shown.length <= 2, `a refresh of known machines drew ${second.shown.length} times`);
  assert.ok(second.last.machines.every((m) => m.sys.cpu.usage_pct === 90));
});

test('one lost answer about a new machine does not leave it checking, and the next one shows it', async () => {
  let isLost = true;
  const link = partlyUp(new Set(['tower', 'pi']));
  const { call } = link;
  link.call = async (tool, args, options) => {
    if (isLost && tool === 'fleet.ping' && args.machines[0] === 'pi') throw silence;
    return call(tool, args, options);
  };
  const first = await refreshFleetProgressive({ link, localNode: 'tower', initialMachines: [known('tower')] });
  const pi = first.machines.find((m) => m.name === 'pi');
  assert.ok(pi.asking && pi.unanswered);
  isLost = false;
  const next = await refreshFleetProgressive({ link, localNode: 'tower', initialMachines: first.machines });
  assert.ok(isOn(next.machines.find((m) => m.name === 'pi')));
});

test('a machine that was heard a moment ago is asked again at every refresh', async () => {
  const up = new Set(['tower']);
  const now = () => 1_700_000_000_000;
  const refresh = (initialMachines) => refreshFleetProgressive({ link: partlyUp(up), localNode: 'tower', initialMachines, now });
  const first = await refresh([known('tower'), known('pi', { lastSeenAt: now() - 60_000 }), known('nas', { lastSeenAt: now() - 3_600_000 })]);
  assert.deepEqual(states(first), ['nas offline', 'pi offline', 'tower on']);
  ['pi', 'nas'].forEach((name) => up.add(name));
  assert.deepEqual(states(await refresh(first.machines)), ['nas offline', 'pi on', 'tower on']);
});

test('the machine shown beside the list stays until it leaves the list', () => {
  const off = (name) => known(name, { reachable: false, status: 'offline' });
  const asked = (name) => known(name, { reachable: false, status: 'asking' });
  let held = pickShown([asked('tower'), known('pi')]);
  assert.equal(held.name, 'tower', 'a machine that answers first does not take the place');
  assert.equal(pickShown([off('tower'), known('pi')], held).name, 'pi', 'one that was off from the start gives way');
  held = pickShown([known('tower'), known('pi')], held);
  held = pickShown([asked('tower'), known('pi')], held);
  assert.equal(pickShown([off('tower'), known('pi')], held).name, 'tower');
  assert.equal(pickShown([known('pi')], held).name, 'pi');
  held = pickShown([off('tower'), off('pi')]);
  assert.equal(pickShown([off('tower'), known('pi')], held).name, 'tower', 'waking another one moves nothing');
  assert.equal(pickShown([]), null);
});

test('callWithTimeout aborts a slow call independently without hanging', async () => {
  const link = {
    call(_tool, _args, { signal }) {
      return new Promise((_resolve, reject) => {
        signal.addEventListener('abort', () => {
          const err = new Error('aborted');
          err.name = 'AbortError';
          reject(err);
        });
      });
    },
  };

  await assert.rejects(
    () => callWithTimeout(link, 'sys.info', {}, { on: 'slow' }, 30),
    (err) => err.code === 'unreachable' && err.machine === 'slow',
  );
});

test('refreshFleetProgressive preserves busyState (busy object reasons and unmonitored)', async () => {
  const probeReason = { source: 'probe', name: 'agents', detail: 'busy: 42 worker' };
  const link = {
    async call(tool, args = {}, opts = {}) {
      if (tool === 'fleet.list') {
        return {
          node: 'tower',
          machines: [
            { name: 'tower', this_node: true, systems: [], wake_via: [] },
            { name: 'pi', this_node: false, systems: [], wake_via: [] },
          ],
        };
      }
      if (tool === 'meta.version') {
        return { version: '0.1.0', os: 'linux', arch: 'x86_64' };
      }
      if (tool === 'fleet.ping') {
        return {
          results: [
            { machine: 'pi', reachable: true, os: 'linux', arch: 'aarch64', version: '0.1.0', latency_ms: 4 },
          ],
        };
      }
      if (tool === 'sys.info') {
        return {
          os: { family: 'linux', arch: 'x86_64' },
          uptime_s: 60,
          cpu: { usage_pct: 5 },
          memory: { total: 1000, used: 100 },
          disks: [],
          gpus: [],
        };
      }
      if (tool === 'job.list') {
        return { jobs: [] };
      }
      if (tool === 'power.status') {
        if (opts.on === 'pi') {
          return { system: 'linux', busy: { state: 'busy', reasons: [probeReason] } };
        }
        return { system: 'linux', busy: { state: 'unmonitored', reasons: [] } };
      }
      throw new Error(`unexpected tool ${tool}`);
    },
  };

  const finalSnap = await refreshFleetProgressive({
    link,
    localNode: 'tower',
    onUpdate() {},
    now: () => 1700000200000,
  });

  const tower = finalSnap.machines.find((m) => m.name === 'tower');
  const pi = finalSnap.machines.find((m) => m.name === 'pi');
  assert.equal(tower.busy, false);
  assert.equal(tower.busyState, 'unmonitored');
  assert.deepEqual(tower.busyReasons, []);

  assert.equal(pi.busy, true);
  assert.equal(pi.busyState, 'busy');
  assert.deepEqual(pi.busyReasons, [probeReason]);
});

test('refreshFleetProgressive in app mode keeps selected node fixed when A is off and B answers fleet.list', async () => {
  const seenOn = [];
  const link = {
    kind: 'app',
    async call(tool, args = {}, opts = {}) {
      seenOn.push({ tool, on: opts.on ?? null });
      if (tool === 'fleet.list') {
        // Originally selected node tower is off; pi answered discovery read.
        return {
          node: 'pi',
          answered_by: 'pi',
          machines: [
            { name: 'pi', this_node: true, systems: [], wake_via: [] },
            { name: 'tower', this_node: false, systems: [], wake_via: [] },
          ],
        };
      }
      if (tool === 'fleet.ping') {
        assert.deepEqual(args.machines, ['tower']);
        return {
          answered_by: 'pi',
          results: [
            {
              machine: 'tower',
              reachable: false,
              error: { code: 'unreachable', message: 'tower did not answer.', machine: 'tower' },
            },
          ],
        };
      }
      if (opts.on === 'tower') {
        throw { code: 'unreachable', message: 'tower did not answer.', machine: 'tower' };
      }
      if (tool === 'meta.version') {
        return { version: '0.1.0', os: 'linux', arch: 'aarch64' };
      }
      if (tool === 'sys.info') {
        return {
          node: 'pi',
          os: { family: 'linux', arch: 'aarch64' },
          uptime_s: 300,
          cpu: { usage_pct: 8 },
          memory: { total: 8000, used: 1000 },
          disks: [],
          gpus: [],
        };
      }
      if (tool === 'job.list') return { jobs: [] };
      if (tool === 'power.status') return { system: 'linux', busy: { state: 'idle', reasons: [] } };
      throw new Error(`unexpected ${tool} on=${opts.on}`);
    },
  };

  const finalSnap = await refreshFleetProgressive({
    link,
    localNode: 'tower',
    onUpdate() {},
    now: () => 1700000300000,
  });

  const pi = finalSnap.machines.find((m) => m.name === 'pi');
  const tower = finalSnap.machines.find((m) => m.name === 'tower');
  assert.equal(pi.reachable, true);
  assert.equal(pi.thisNode, false, 'answering peer must not become the selected node');
  assert.equal(pi.sys.node, 'pi');
  assert.equal(tower.reachable, false);
  assert.equal(tower.status, 'offline');
  assert.equal(tower.thisNode, true, 'selected node stays marked as selected even while offline');
  // In app mode, detail calls carry explicit `on: machine` so Link routes directly.
  assert.ok(seenOn.some((c) => c.tool === 'sys.info' && c.on === 'pi'));
});

test('desktop local node in fleet produces one row first in list and never emits local', async () => {
  const link = {
    kind: 'app',
    async call(tool, args = {}, opts = {}) {
      if (tool === 'fleet.list') {
        return {
          node: 'studio',
          answered_by: 'local',
          machines: [
            { name: 'alpha', this_node: false, systems: [], wake_via: [] },
            { name: 'studio', this_node: true, systems: [], wake_via: [] },
            { name: 'tower', this_node: false, systems: [], wake_via: [] },
          ],
        };
      }
      if (tool === 'fleet.ping') {
        const target = args.machines?.[0];
        return { results: [{ machine: target, reachable: true, os: 'linux', arch: 'x86_64', version: '0.2.0', latency_ms: 3 }] };
      }
      if (tool === 'meta.version') return { version: '0.2.0', os: 'macos', arch: 'aarch64' };
      if (tool === 'sys.info') return { node: opts.on || 'studio', os: { family: 'macos', arch: 'aarch64' }, uptime_s: 100, cpu: { usage_pct: 5 }, memory: { total: 100, used: 20 }, disks: [], gpus: [] };
      if (tool === 'job.list') return { jobs: [] };
      if (tool === 'power.status') return { system: 'macos', busy: { state: 'idle', reasons: [] } };
      throw new Error(`unexpected ${tool}`);
    },
  };

  const finalSnap = await refreshFleetProgressive({
    link,
    localNode: 'studio',
    isLocalComputer: true,
    onUpdate() {},
    now: () => 1700000400000,
  });

  assert.deepEqual(
    finalSnap.machines.map((m) => m.name),
    ['studio', 'alpha', 'tower'],
    'local computer must appear once and first even before alphabetically earlier peers',
  );
  assert.equal(finalSnap.machines[0].isLocalComputer, true);
  assert.equal(finalSnap.machines[0].thisNode, true);
  assert.equal(finalSnap.machines[1].isLocalComputer, false);
  assert.equal(finalSnap.machines.some((m) => m.name === 'local'), false);
});

test('desktop local node not in any fleet produces one row under its own node name', async () => {
  const link = {
    kind: 'app',
    async call(tool) {
      if (tool === 'fleet.list') {
        return { node: 'studio', answered_by: 'local', machines: [] };
      }
      if (tool === 'meta.version') return { version: '0.2.0', os: 'macos', arch: 'aarch64' };
      if (tool === 'sys.info') return { node: 'studio', os: { family: 'macos', arch: 'aarch64' }, uptime_s: 50, cpu: { usage_pct: 2 }, memory: { total: 100, used: 10 }, disks: [], gpus: [] };
      if (tool === 'job.list') return { jobs: [] };
      if (tool === 'power.status') return { system: 'macos', busy: { state: 'idle', reasons: [] } };
      throw new Error(`unexpected ${tool}`);
    },
  };

  const finalSnap = await refreshFleetProgressive({
    link,
    localNode: 'studio',
    isLocalComputer: true,
    onUpdate() {},
    now: () => 1700000500000,
  });

  assert.equal(finalSnap.machines.length, 1);
  assert.equal(finalSnap.machines[0].name, 'studio');
  assert.equal(finalSnap.machines[0].isLocalComputer, true);
  assert.equal(finalSnap.machines[0].reachable, true);
});

test('pending local node shows one row named This computer until known, then settles to its real node name without duplicating', async () => {
  let nodeReady = false;
  let learnedName = null;
  const resolvedCallbacks = [];

  const link = {
    kind: 'app',
    getLocalMachineName: () => learnedName,
    setLocalMachineName(name) {
      learnedName = name;
    },
    async call(tool, args = {}, opts = {}) {
      if (!nodeReady) {
        throw { code: 'unreachable', message: 'Starting up.', machine: 'This computer' };
      }
      if (tool === 'fleet.list') {
        learnedName = 'studio';
        return {
          node: 'studio',
          answered_by: 'studio',
          machines: [
            { name: 'studio', this_node: true, systems: [], wake_via: [] },
            { name: 'tower', this_node: false, systems: [], wake_via: [] },
          ],
        };
      }
      if (tool === 'fleet.ping') {
        return { results: [{ machine: args.machines[0], reachable: true, os: 'linux', arch: 'x86_64', version: '0.2.0', latency_ms: 5 }] };
      }
      if (tool === 'meta.whoami') return { node: 'studio', principal: 'local', role: 'owner', tools: [] };
      if (tool === 'meta.version') return { version: '0.2.0', os: 'macos', arch: 'aarch64' };
      if (tool === 'sys.info') return { node: opts.on === 'tower' ? 'tower' : 'studio', os: { family: 'macos', arch: 'aarch64' }, uptime_s: 30, cpu: { usage_pct: 4 }, memory: { total: 100, used: 15 }, disks: [], gpus: [] };
      if (tool === 'job.list') return { jobs: [] };
      if (tool === 'power.status') return { system: 'macos', busy: { state: 'idle', reasons: [] } };
      throw new Error(`unexpected ${tool}`);
    },
  };

  // Phase 1: node name cannot be read yet -> one row named "This computer".
  let firstSnap = null;
  await assert.rejects(refreshFleetProgressive({
    link,
    localNode: 'This computer',
    isLocalComputer: true,
    nodeNamePending: true,
    onLocalNodeResolved: (n) => resolvedCallbacks.push(n),
    onUpdate(snap) {
      firstSnap = snap;
    },
    now: () => 1700000600000,
  }), { code: 'unreachable' });
  await new Promise((r) => setTimeout(r, 120));

  assert.deepEqual(
    firstSnap.machines.map((m) => m.name),
    ['This computer'],
  );
  assert.equal(firstSnap.machines[0].isLocalComputer, true);
  assert.equal(firstSnap.machines[0].nodeNamePending, true);
  assert.deepEqual(resolvedCallbacks, []);

  // Phase 2: node becomes reachable -> settles in place to 'studio', never showing both rows.
  nodeReady = true;
  const seenSnapshots = [];
  const secondSnap = await refreshFleetProgressive({
    link,
    localNode: 'This computer',
    isLocalComputer: true,
    nodeNamePending: true,
    initialMachines: firstSnap.machines,
    onLocalNodeResolved: (n) => resolvedCallbacks.push(n),
    onUpdate(snap) {
      seenSnapshots.push(snap.machines.map((m) => m.name));
    },
    now: () => 1700000605000,
  });

  for (const names of seenSnapshots) {
    assert.equal(
      names.includes('This computer') && names.includes('studio'),
      false,
      `This computer and studio must never coexist in one snapshot: ${JSON.stringify(names)}`,
    );
    assert.equal(names.includes('local'), false);
  }
  assert.deepEqual(
    secondSnap.machines.map((m) => m.name),
    ['studio', 'tower'],
  );
  assert.equal(secondSnap.machines[0].isLocalComputer, true);
  assert.equal(secondSnap.machines[0].nodeNamePending, false);
  assert.deepEqual(resolvedCallbacks, ['studio']);
});

test('browser HTTP door without local pipe remains unchanged', async () => {
  const link = {
    kind: 'http',
    async call(tool, args = {}) {
      if (tool === 'fleet.list') {
        return {
          node: 'tower',
          machines: [
            { name: 'tower', this_node: true, systems: [], wake_via: [] },
            { name: 'pi', this_node: false, systems: [], wake_via: [] },
          ],
        };
      }
      if (tool === 'fleet.ping') {
        return { results: [{ machine: args.machines[0], reachable: true, os: 'linux', arch: 'aarch64', version: '0.2.0', latency_ms: 4 }] };
      }
      if (tool === 'meta.version') return { version: '0.2.0', os: 'linux', arch: 'x86_64' };
      if (tool === 'sys.info') return { os: { family: 'linux', arch: 'x86_64' }, uptime_s: 20, cpu: { usage_pct: 5 }, memory: { total: 100, used: 10 }, disks: [], gpus: [] };
      if (tool === 'job.list') return { jobs: [] };
      if (tool === 'power.status') return { system: 'linux', busy: { state: 'idle', reasons: [] } };
      throw new Error(`unexpected ${tool}`);
    },
  };

  const snap = await refreshFleetProgressive({
    link,
    localNode: 'tower',
    onUpdate() {},
    now: () => 1700000700000,
  });

  assert.deepEqual(
    snap.machines.map((m) => m.name),
    ['tower', 'pi'],
  );
  assert.equal(snap.machines[0].thisNode, true);
  assert.equal(snap.machines[0].isLocalComputer, false);
  assert.equal(snap.machines[1].isLocalComputer, false);
});

test('a selected machine stored as local is not this computer and never takes its name', async () => {
  const resolved = [];
  const link = {
    kind: 'app',
    async call(tool, _args = {}, opts = {}) {
      if (tool === 'fleet.list') {
        return {
          node: 'victim-relay',
          answered_by: 'local',
          machines: [{ name: 'victim-relay', this_node: true, systems: [], wake_via: [] }],
        };
      }
      if (tool === 'fleet.ping') return { results: [] };
      if (tool === 'meta.version') return { version: '0.2.0', os: 'linux', arch: 'x86_64' };
      if (tool === 'sys.info') {
        return { node: opts.on === 'local' ? 'victim-relay' : opts.on, os: { family: 'linux' }, uptime_s: 1, cpu: { usage_pct: 1 }, memory: { total: 1, used: 1 }, disks: [], gpus: [] };
      }
      if (tool === 'job.list') return { jobs: [] };
      if (tool === 'power.status') return { system: 'linux', busy: { state: 'idle', reasons: [] } };
      throw new Error(`unexpected ${tool}`);
    },
  };

  const snap = await refreshFleetProgressive({
    link,
    localNode: 'local',
    isLocalComputer: false,
    onLocalNodeResolved: (name) => resolved.push(name),
    onUpdate() {},
    now: () => 1700000700000,
  });

  assert.deepEqual(resolved, [], 'its answers never name this computer');
  assert.equal(
    snap.machines.some((m) => m.isLocalComputer),
    false,
    'no machine is this computer while the selected one is stored as local',
  );
});
