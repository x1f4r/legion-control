import assert from 'node:assert/strict';
import test from 'node:test';

import { createAttentionTracker } from '../attention.js';
import {
  ATTENTION_LIVE_MS,
  ATTENTION_PAUSE_MS,
  FULL_TICK_EVERY,
  HISTORY_WINDOW_MS,
  TICK_PARTS,
  TRACE_POINTS,
  TRACE_WINDOW_MS,
  allDiskRows,
  attentionItems,
  attentionMode,
  backoffDelay,
  buildOverviewRows,
  buildTraceGeometry,
  createOverviewPoller,
  createTraceStore,
  describeUnreported,
  diskDisplayName,
  formatAttentionStrip,
  formatMachineRowState,
  formatMachineStateLine,
  formatNotReportedLine,
  formatOverviewStateLine,
  formatPendingPower,
  formatStaleLine,
  formatUsedOfTotal,
  gpuDisplayName,
  isOverviewBusy,
  isMachineOld,
  machineHeardAt,
  isSampleCurrent,
  isStorageAlmostFull,
  isStorageWatched,
  machineAttentionLabel,
  machineFigures,
  machineLook,
  mergeSysInfo,
  nextTimedOutStreaks,
  overviewTickPlan,
  programProtection,
  protectionSentence,
  recordFleetLoad,
  selectBusyPrograms,
  stopConfirmText,
  stopSnapshot,
  storageDisks,
  traceSpan,
  transientParts,
} from '../machine-monitor.js';

/** A clock with timeouts and intervals that only move when a test advances it. */
function createFakeClock(startMs = 1_000_000) {
  let nowMs = startMs;
  let nextId = 1;
  const timers = new Map();

  function add(fn, ms, repeat) {
    const id = nextId++;
    timers.set(id, { fn, ms: Math.max(0, ms), nextAt: nowMs + Math.max(0, ms), repeat });
    return id;
  }

  return {
    now: () => nowMs,
    setTimeout: (fn, ms) => add(fn, ms, false),
    clearTimeout: (id) => timers.delete(id),
    setInterval: (fn, ms) => add(fn, ms, true),
    clearInterval: (id) => timers.delete(id),
    pending: () => timers.size,
    async advance(ms) {
      const target = nowMs + ms;
      while (true) {
        await flush();
        let soonest = null;
        let soonestId = null;
        for (const [id, item] of timers) {
          if (item.nextAt <= target && (!soonest || item.nextAt < soonest.nextAt)) {
            soonest = item;
            soonestId = id;
          }
        }
        if (!soonest) break;
        nowMs = soonest.nextAt;
        if (soonest.repeat) soonest.nextAt += soonest.ms || 1;
        else timers.delete(soonestId);
        soonest.fn();
        await flush();
      }
      nowMs = target;
      await flush();
    },
  };
}

async function flush() {
  for (let i = 0; i < 6; i += 1) await Promise.resolve();
}

const TOWER = {
  node: 'tower',
  uptime_s: 3 * 86400,
  os: { family: 'linux', name: 'Ubuntu', version: '26.04' },
  cpu: { model: 'Ryzen', cores: 32, usage_pct: 34, load: [1.2, 1.1, 1.0], temperature_c: 64 },
  memory: { total: 64e9, used: 10e9, available: 54e9 },
  disks: [
    { mount: '/', total: 2.8e12, available: 0.71e12 },
    { mount: '/mnt/Photos', total: 2e12, available: 38e9 },
    { mount: '/mnt/Backup', total: 4e12, available: 1.2e12 },
    { mount: '/mnt/Scratch', total: 1e12, available: 0.9e12 },
  ],
  gpus: [
    {
      id: 'nvidia:0',
      name: 'RTX 4070',
      vendor: 'nvidia',
      memory_total: 16e9,
      memory_used: 0.5e9,
      utilization_pct: 12,
      temperature_c: 41,
      power_w: 24,
      fan_pct: 30,
    },
  ],
  sensors: { temperatures: [], fans: [{ chip: 'nct6798', label: 'CPU fan', rpm: 1150 }] },
};

const STUDIO = {
  node: 'studio',
  uptime_s: 86400,
  os: { family: 'macos', name: 'macOS', version: '26' },
  cpu: { cores: 12, usage_pct: 12 },
  memory: { total: 32e9, used: 22e9, available: 10e9 },
  disks: [{ mount: '/', total: 2e12, available: 140e9 }],
  gpus: [{ id: 'apple:0', name: 'Apple M2 Pro', vendor: 'apple', memory_shared: true, memory_used: 0.8e9, utilization_pct: 26 }],
  unreported: [
    { part: 'cpu.temperature', reason: 'not_exposed' },
    { part: 'fans', reason: 'not_exposed' },
  ],
};

function lines(sys, opts) {
  return buildOverviewRows(sys, opts).flatMap((b) => b.lines.map((l) => ({ ...l, block: b.id })));
}

function line(sys, id, opts) {
  return lines(sys, opts).find((l) => l.id === id);
}

// ── State line and words ──────────────────────────────────────────────────────────────────────

test('state line leads with Busy above 60 percent of the processor or a graphics card', () => {
  assert.equal(isOverviewBusy({ cpu: { usage_pct: 60 }, gpus: [{ utilization_pct: 60 }] }), false);
  assert.equal(isOverviewBusy({ cpu: { usage_pct: 61 }, gpus: [] }), true);
  assert.equal(isOverviewBusy({ cpu: { usage_pct: 10 }, gpus: [{ utilization_pct: 65 }] }), true);
  assert.equal(formatOverviewStateLine({ uptime_s: 3 * 86400, cpu: { usage_pct: 72 } }), 'Busy, on for 3 days');
  assert.equal(formatOverviewStateLine({ uptime_s: 3 * 86400, cpu: { usage_pct: 12 } }), 'Idle, on for 3 days');
  assert.equal(formatStaleLine(1_000_000 - 20_000, 1_000_000), 'Not answering, updated 20 s ago');
});

test('a row says one plain thing about its machine', () => {
  const now = Date.parse('2026-12-20T12:00:00Z');
  const say = (m, opts) => formatMachineRowState({ name: 'tower', reachable: true, sys: TOWER, jobs: [], busyState: 'idle', ...m }, now, opts);
  assert.equal(say({ runningJobs: 1 }), '1 thing running');
  assert.equal(say({ runningJobs: 2, busy: true, busyReasons: ['agents'] }), '2 things running');
  assert.equal(say({ busy: true, busyReasons: ['agents'] }), 'Busy with agents');
  assert.match(say({ busy: true, busyReasons: ['agents', 'build', 'sync'] }), /^Busy with agents and 2 more$/);
  assert.equal(say({ busy: true }), 'Busy');
  assert.equal(say({}), 'Idle');
  assert.equal(say({ jobs: null }), 'On', 'it did not say yet what runs there');
  assert.equal(say({ busyState: null }), 'On');
  assert.equal(say({ isLocalComputer: true }), 'This computer, idle');
  assert.equal(say({ isLocalComputer: true, name: 'This computer' }), 'Idle');
  assert.equal(say({}, { seenAt: now - 180_000 }), 'Updated 3 min ago');
  const silent = { unanswered: true, lastSeenAt: now - 90_000 };
  assert.equal(say(silent, { seenAt: now - 38_000 }), 'Not reachable', 'as its head says');
  assert.equal(say(silent, { seenAt: now - 38_000, saidWhy: true }), 'Updated 38 s ago');
  assert.equal(say(silent, { saidWhy: true }), 'Updated 2 min ago');
  assert.equal(say({ unanswered: true }, { saidWhy: true }), '');
  assert.equal(say({ reachable: false, asking: true }), 'Checking…');
  const off = { reachable: false, lastSeenAt: '2026-12-06T12:00:00Z' };
  assert.equal(say(off), '14 days ago');
  assert.equal(say(off, { wakePending: true }), 'Waking…');
  assert.equal(say({ reachable: false }), '', 'never seen here: the heading Off says it all');
  assert.equal(say({ ...off, error: { code: 'denied' } }), 'No access');
});

test('the state beside a machine title names off, denied, waking and asking machines', () => {
  const now = Date.parse('2026-12-20T12:00:00Z');
  const off = { name: 'laptop', reachable: false, lastSeenAt: '2026-12-06T12:00:00Z' };
  assert.equal(formatMachineStateLine(off, now), 'Off, last on 14 days ago');
  assert.equal(formatMachineStateLine({ ...off, lastSeenAt: null }, now), 'Off');
  assert.equal(formatMachineStateLine({ ...off, lastSeenAt: now - 5000 }, now), 'Off');
  assert.equal(formatMachineStateLine(off, now, { wakePending: true }), 'Waking…');
  assert.equal(formatMachineStateLine({ ...off, error: { code: 'denied' } }, now), 'No access');
  assert.equal(formatMachineStateLine({ ...off, asking: true }, now), 'Checking…');
  assert.equal(formatMachineStateLine({ name: 'tower', reachable: true, sys: TOWER }, now), 'On for 3 days');
  assert.equal(formatMachineStateLine({ name: 'tower', reachable: true, sys: TOWER, busy: true }, now), 'Busy, on for 3 days');
});

test('a row keeps its three figures in place and marks the one that needs a look', () => {
  const pick = (sys) => machineFigures(sys).map((f) => [f.label, f.pct, f.look]);
  assert.deepEqual(pick(STUDIO), [
    ['Processor', 12, false],
    ['Memory', 69, false],
    ['Storage', 93, true],
  ]);
  assert.deepEqual(pick({ cpu: { usage_pct: 5 }, memory: {}, disks: [] }), [
    ['Processor', 5, false],
    ['Memory', null, false],
    ['Storage', null, false],
  ]);
  assert.equal(machineFigures(null), null);
  assert.equal(machineFigures({}), null);
  // A disk past 90 percent is an amber figure; without the figures it needs the words.
  assert.equal(machineLook(STUDIO), null);
  assert.equal(machineLook(STUDIO, { figures: false }), 'Storage 93%');
  assert.equal(machineLook(TOWER, { figures: false }), 'Storage almost full');
  assert.equal(machineLook({ cpu: { usage_pct: 5 } }, { figures: false }), null);
  assert.equal(isStorageWatched({ mount: '/', total: 100e9, available: 10e9 }), true);
  assert.equal(isStorageWatched({ mount: '/', total: 100e9, available: 20e9 }), false);
  assert.equal(line(STUDIO, 'disk:/').look, true);
  assert.equal(line(STUDIO, 'disk:/').amber, false, 'a figure to look at is not yet a sentence in the strip');
});

// ── Rows ──────────────────────────────────────────────────────────────────────────────────────

test('a desktop draws processor and graphics traces, bars for capacity, and fans', () => {
  const all = lines(TOWER);
  assert.deepEqual(
    all.map((l) => [l.id, l.kind, l.label, l.value, l.aside ?? null]),
    [
      ['cpu', 'trace', 'Processor', '34%', '64 °C'],
      ['memory', 'bar', 'Memory', '10 of 64 GB', null],
      ['gpu:nvidia:0:load', 'trace', 'Graphics', '12%', '41 °C'],
      ['gpu:nvidia:0:memory', 'bar', 'Graphics memory', '0.5 of 16 GB', null],
      ['disk:/', 'bar', 'Storage', '710 GB free', null],
      ['disk:/mnt/Photos', 'bar', 'Photos', '38 GB free', null],
      ['disk:/mnt/Backup', 'bar', 'Backup', '1.2 TB free', null],
      ['disk:more', 'link', '1 more disk', '', null],
      ['fans', 'plain', 'Fans', '1,150 rpm', null],
    ],
  );
  assert.equal(line(TOWER, 'cpu').aria, 'Processor, 34 percent, 64 degrees');
  assert.equal(line(TOWER, 'cpu').series, 'cpu');
  assert.equal(line(TOWER, 'disk:/mnt/Photos').amber, true);
  assert.equal(line(TOWER, 'disk:/mnt/Photos').strip, 'Storage almost full on Photos');
  assert.equal(line(TOWER, 'disk:more').opens, 'disks');
  assert.equal(line(TOWER, 'fans').aria, 'Fan, 1150 revolutions per minute');
  const twoFans = {
    sensors: {
      fans: [
        { chip: 'nct6798', label: 'CPU fan', rpm: 1150 },
        { chip: 'nct6798', label: 'Case fan', rpm: 900 },
      ],
    },
  };
  assert.equal(line(twoFans, 'fans').value, '2 fans, up to 1,150 rpm');
  assert.equal(line(twoFans, 'fans').aria, '2 fans, up to 1150 revolutions per minute');
  assert.equal(line({ sensors: { fans: [{ chip: 'x', rpm: 0 }] } }, 'fans').aria, 'Fan, stopped');
});

test('plain mode never shows jargon; technical details add the raw names and figures', () => {
  const jargon = /\b(CPU|RAM|VRAM|PID|process)\b/;
  for (const l of lines(TOWER)) {
    assert.doesNotMatch(`${l.label} ${l.value} ${l.aside || ''} ${l.note || ''} ${l.aria || ''}`, jargon, l.id);
    assert.equal(l.tech ?? null, null, `${l.id} has no technical text in plain mode`);
  }
  const tech = lines(TOWER, { technical: true });
  const gpu = tech.find((l) => l.id === 'gpu:nvidia:0:load');
  // The card's name and the core count are in About, for everyone.
  assert.equal(gpu.tech, '24 W, fan 30%');
  assert.equal(tech.find((l) => l.id === 'cpu').tech, 'load 1.2');
  assert.equal(tech.find((l) => l.id === 'disk:/mnt/Photos').tech, '/mnt/Photos');
});

test('a Mac shows shared graphics memory without a bar and names what it does not report', () => {
  const mem = line(STUDIO, 'gpu:apple:0:memory');
  assert.equal(mem.kind, 'plain');
  assert.equal(mem.value, '0.8 GB');
  assert.equal(mem.aside, 'shared');
  assert.equal(line(STUDIO, 'cpu').value, '12%');
  assert.equal(line(STUDIO, 'fans'), undefined);
  const items = describeUnreported(STUDIO, { machine: 'studio' });
  assert.equal(formatNotReportedLine(items), 'Processor temperature, fan speed');
  assert.deepEqual(
    items.map((i) => [i.title, i.sentence]),
    [
      ['Processor temperature', 'macOS does not share this with apps like Legion.'],
      ['Fan speed', 'macOS does not share this with apps like Legion.'],
    ],
  );
});

test('bars compare used and total in one unit', () => {
  assert.equal(formatUsedOfTotal(0.5e9, 16e9), '0.5 of 16 GB');
  assert.equal(formatUsedOfTotal(9.1e9, 16e9), '9.1 of 16 GB');
  assert.equal(formatUsedOfTotal(21e9, 64e9), '21 of 64 GB');
  assert.equal(formatUsedOfTotal(40e6, 16e9), '40 MB of 16 GB');
});

test('a laptop adds battery, and short memory reads as what is left', () => {
  const laptop = {
    cpu: { cores: 8, usage_pct: 5 },
    memory: { total: 16e9, used: 15.5e9, available: 0.5e9 },
    battery: { percent: 82, state: 'discharging', on_ac: false, time_left_s: 3 * 3600 + 600 },
    disks: [
      { mount: 'C:\\', total: 512e9, available: 100e9 },
      { mount: 'D:\\', total: 1e12, available: 400e9 },
    ],
  };
  assert.equal(line(laptop, 'battery').value, '82%');
  assert.equal(line(laptop, 'battery').note, '3 h 10 min left');
  assert.equal(line(laptop, 'battery').aria, 'Battery, 82 percent, 3 h 10 min left');
  const batteryNote = (battery) => line({ battery: { percent: 50, ...battery } }, 'battery').note;
  assert.equal(batteryNote({ state: 'charging', time_left_s: 3900 }), 'charging, 1 h 5 min left');
  assert.equal(batteryNote({ state: 'charging' }), 'charging');
  assert.equal(batteryNote({ state: 'full' }), 'full');
  assert.equal(batteryNote({ on_ac: true }), 'plugged in');
  assert.equal(batteryNote({}), null);
  assert.equal(line(laptop, 'battery').amber, false);
  assert.equal(line(laptop, 'memory').value, '0.5 GB left');
  assert.equal(line(laptop, 'memory').amber, true);
  assert.deepEqual(
    lines(laptop)
      .filter((l) => l.block === 'storage')
      .map((l) => l.label),
    ['Storage', 'D:'],
  );
  const low = { ...laptop, battery: { percent: 15, state: 'discharging', on_ac: false } };
  assert.equal(line(low, 'battery').amber, true);
  assert.equal(machineAttentionLabel(low), 'Battery low');
  assert.equal(machineAttentionLabel({ battery: { percent: 10, state: 'charging', on_ac: true } }), null);
});

test('two cards are labelled by name, and a card with no figures is not drawn', () => {
  const sys = {
    cpu: { cores: 16, usage_pct: 80 },
    gpus: [
      { id: 'nvidia:0', name: 'RTX 4070', memory_total: 12e9, memory_used: 1e9, utilization_pct: 70 },
      { id: 'drm:card1', name: 'Radeon 780M', memory_shared: true, memory_used: 0.5e9 },
      { id: 'drm:card2', name: 'Silent card' },
    ],
  };
  const all = lines(sys);
  assert.equal(all.find((l) => l.id === 'gpu:nvidia:0:load').label, 'RTX 4070');
  assert.equal(all.find((l) => l.id === 'gpu:drm:card1:memory').label, 'Radeon 780M memory');
  assert.ok(!all.some((l) => l.id.startsWith('gpu:drm:card2')));
  assert.equal(formatOverviewStateLine(sys), 'Busy');
  assert.equal(formatOverviewStateLine(null), 'On', 'nothing is known yet');
});

test('built-in graphics the node names only by maker reads as built-in graphics, with no bar', () => {
  const sys = {
    gpus: [
      { id: 'nvidia:0', name: 'NVIDIA GeForce RTX 5080', memory_total: 17e9, memory_used: 0.8e9, utilization_pct: 0 },
      { id: 'drm:card1', name: 'AMD GPU', vendor: 'amd', memory_shared: true, memory_used: 31e6, utilization_pct: 0 },
    ],
  };
  const all = lines(sys);
  assert.equal(all.find((l) => l.id === 'gpu:drm:card1:load').label, 'Built-in graphics');
  const mem = all.find((l) => l.id === 'gpu:drm:card1:memory');
  assert.equal(mem.kind, 'plain');
  assert.equal(mem.pct, undefined);
  assert.equal(mem.aside, 'shared');
  assert.equal(all.find((l) => l.id === 'gpu:nvidia:0:load').label, 'RTX 5080', 'without the maker and the family');
  assert.equal(all.find((l) => l.id === 'gpu:nvidia:0:memory').label, 'RTX 5080 memory');
  assert.equal(gpuDisplayName({ name: 'Intel GPU', memory_shared: true }, 1), 'Built-in graphics');
  assert.equal(gpuDisplayName({ name: 'GPU', memory_shared: true }, 1), 'Built-in graphics');
  assert.equal(gpuDisplayName({ memory_shared: true }, 1), 'Built-in graphics');
  assert.equal(gpuDisplayName({ name: 'AMD Radeon 780M', memory_shared: true }, 1), 'AMD Radeon 780M', 'a real name stays');
  assert.equal(gpuDisplayName({ name: 'NVIDIA GPU', memory_total: 8e9 }, 0), 'NVIDIA GPU', 'a separate card keeps its name');
  assert.equal(gpuDisplayName({}, 1), 'Graphics 2');
});

test('nothing is drawn for values a machine does not report', () => {
  assert.deepEqual(buildOverviewRows({}), []);
  assert.deepEqual(buildOverviewRows({ cpu: { cores: 4 }, gpus: [{ name: 'Intel GPU' }], disks: [] }), []);
  assert.deepEqual(
    lines({ cpu: { usage_pct: 24, cores: 4 }, memory: { total: 8e9, used: 2e9 } }).map((l) => l.id),
    ['cpu', 'memory'],
  );
});

test('hot parts, full storage and short memory make amber rows and the attention strip', () => {
  const hot = { cpu: { usage_pct: 10, temperature_c: 85 }, memory: { total: 16e9, used: 15.5e9, available: 0.4e9 } };
  assert.equal(line(hot, 'cpu').amber, true);
  assert.equal(line({ cpu: { usage_pct: 10, temperature_c: 84.9 } }, 'cpu').amber, false);
  assert.equal(machineAttentionLabel({ cpu: { temperature_c: 84.9 } }), null);
  assert.equal(machineAttentionLabel({ gpus: [{ name: 'RTX', temperature_c: 85 }] }), 'Running hot');
  const items = attentionItems(buildOverviewRows(hot));
  assert.equal(formatAttentionStrip(items), 'Processor running hot and 1 more');
  assert.equal(formatAttentionStrip(attentionItems(buildOverviewRows(TOWER))), 'Storage almost full on Photos');
  assert.equal(formatAttentionStrip([]), null);
  const bothHot = { cpu: { temperature_c: 90 }, gpus: [{ name: 'RTX 4070', temperature_c: 88 }] };
  assert.equal(formatAttentionStrip(attentionItems(buildOverviewRows(bothHot))), 'Processor and graphics running hot');
});

// ── Storage ───────────────────────────────────────────────────────────────────────────────────

test('storage is almost full under 5 percent free, or under 2 GB on a disk that is also nearly full', () => {
  assert.equal(isStorageAlmostFull({ mount: '/', total: 100e9, available: 4.9e9 }), true);
  assert.equal(isStorageAlmostFull({ mount: '/', total: 100e9, available: 5.1e9 }), false);
  assert.equal(isStorageAlmostFull({ mount: '/x', total: 100e9, available: 1.9 * 1024 ** 3 }), true);
  // A small disk with under 2 GB but a fair share free is not "almost full".
  assert.equal(isStorageAlmostFull({ mount: '/x', total: 8e9, available: 1.9 * 1024 ** 3 }), false);
  assert.equal(isStorageAlmostFull({ mount: '/x', total: 0, available: 0 }), false);
});

test('disks are named from the mount, the system disk first, then the fullest', () => {
  assert.equal(diskDisplayName('/'), null);
  assert.equal(diskDisplayName('C:\\'), null);
  assert.equal(diskDisplayName('D:\\'), 'D:');
  assert.equal(diskDisplayName('/Volumes/Photos'), 'Photos');
  assert.equal(diskDisplayName('/Volumes/Backup Drive'), 'Backup Drive');
  assert.deepEqual(
    storageDisks(TOWER.disks).map((d) => d.mount),
    ['/', '/mnt/Photos', '/mnt/Backup', '/mnt/Scratch'],
  );
  const sheet = allDiskRows(TOWER);
  assert.equal(sheet.length, 4);
  assert.equal(sheet[1].value, '38 GB free of 2 TB');
  assert.equal(sheet[1].amber, true);
  const fiveDisks = { disks: [...TOWER.disks, { mount: '/mnt/Music', total: 1e12, available: 0.5e12 }] };
  assert.equal(line(fiveDisks, 'disk:more').label, '2 more disks');
});

// ── Not reported ──────────────────────────────────────────────────────────────────────────────

test('the not-reported line keeps the node order, lists three, then counts the rest', () => {
  const nas = {
    gpus: [{ id: 'nvidia:0', vendor: 'nvidia', name: 'GPU' }],
    unreported: [
      { part: 'cpu.temperature', reason: 'no_sensor' },
      { part: 'gpu.load', reason: 'needs_vendor_tool' },
      { part: 'gpu.memory', reason: 'needs_vendor_tool' },
      { part: 'gpu.temperature', reason: 'asleep' },
      { part: 'fans', reason: 'not_permitted' },
    ],
  };
  const items = describeUnreported(nas, { machine: 'nas' });
  assert.equal(
    formatNotReportedLine(items),
    'Processor temperature, graphics load, graphics memory and 2 more',
  );
  assert.deepEqual(
    items.map((i) => i.sentence),
    [
      'nas has no sensor for this that Legion can read.',
      "Install the graphics driver's tools on nas to see this.",
      "Install the graphics driver's tools on nas to see this.",
      'The graphics card is asleep to save power. Legion does not wake it just to look.',
      'The account Legion uses on nas is not allowed to read this.',
    ],
  );
  assert.equal(items[1].tech, 'nvidia-smi was not found.');
  assert.equal(formatNotReportedLine([]), null);
  const win = { os: { family: 'windows' }, unreported: [{ part: 'fans', reason: 'not_exposed' }] };
  assert.equal(describeUnreported(win, { machine: 'laptop' })[0].sentence, 'Windows does not share this with apps like Legion.');
  const gpuFan = { gpus: [{ name: 'RTX', fan_pct: 30 }], unreported: [{ part: 'fans', reason: 'no_sensor' }] };
  assert.equal(describeUnreported(gpuFan, { machine: 'tower' })[0].words, 'mainboard fans');
});

test('a timed-out part is listed only after three ticks in a row', () => {
  const sys = { gpus: [{ name: 'RTX' }], unreported: [{ part: 'gpu.temperature', reason: 'timed_out' }] };
  let streaks = null;
  const counts = [];
  for (let i = 0; i < 3; i += 1) {
    streaks = nextTimedOutStreaks(streaks, sys.unreported, TICK_PARTS);
    counts.push(describeUnreported(sys, { machine: 'tower', timedOutStreaks: streaks }).length);
  }
  assert.deepEqual(counts, [0, 0, 1]);
  assert.equal(describeUnreported(sys, { machine: 'tower', timedOutStreaks: streaks })[0].sentence, 'This took too long to answer.');
  // A tick that did not ask for graphics keeps the count; one that asked and got an answer resets it.
  assert.equal(nextTimedOutStreaks(streaks, [], ['cpu']).get('gpu.temperature'), 3);
  assert.equal(nextTimedOutStreaks(streaks, [], ['gpus']).get('gpu.temperature'), 0);
});

test('a busy probe is listed like a slow one, only after three ticks in a row', () => {
  const sys = { unreported: [{ part: 'fans', reason: 'busy' }] };
  let streaks = null;
  for (let i = 0; i < 2; i += 1) streaks = nextTimedOutStreaks(streaks, sys.unreported, TICK_PARTS);
  assert.equal(describeUnreported(sys, { machine: 'tower', timedOutStreaks: streaks }).length, 0);
  streaks = nextTimedOutStreaks(streaks, sys.unreported, TICK_PARTS);
  assert.equal(
    describeUnreported(sys, { machine: 'tower', timedOutStreaks: streaks })[0].sentence,
    'Another request was reading this each time Legion asked.',
  );
});

// ── Merging and pending power ─────────────────────────────────────────────────────────────────

test('a part missed for a moment keeps its last value instead of blinking out', () => {
  const tick = {
    node: 'tower',
    cpu: { cores: 32, usage_pct: 40 },
    memory: TOWER.memory,
    unreported: [
      { part: 'cpu.temperature', reason: 'busy' },
      { part: 'gpu.load', reason: 'timed_out' },
      { part: 'fans', reason: 'busy' },
    ],
  };
  const streaks = nextTimedOutStreaks(null, tick.unreported, TICK_PARTS);
  const carry = transientParts(tick.unreported, streaks);
  assert.deepEqual([...carry].sort(), ['cpu.temperature', 'fans', 'gpu.load']);
  const merged = mergeSysInfo(TOWER, tick, TICK_PARTS, { carry });
  assert.equal(merged.cpu.usage_pct, 40, 'what did answer is new');
  assert.equal(merged.cpu.temperature_c, 64, 'the temperature stays');
  assert.deepEqual(merged.gpus, TOWER.gpus, 'the card stays');
  assert.deepEqual(merged.sensors.fans, TOWER.sensors.fans, 'the fans stay');

  // From the third tick in a row the gap is real: nothing is carried and the line names it.
  let three = null;
  for (let i = 0; i < 3; i += 1) three = nextTimedOutStreaks(three, tick.unreported, TICK_PARTS);
  assert.equal(transientParts(tick.unreported, three).size, 0);
  const gone = mergeSysInfo(TOWER, tick, TICK_PARTS, { carry: transientParts(tick.unreported, three) });
  assert.equal(gone.gpus, undefined);
  assert.equal(gone.cpu.temperature_c, undefined);
  // A card that did answer is kept as it answered; only the missing one is carried, in its place.
  const partial = mergeSysInfo(
    { gpus: [{ id: 'nvidia:0', utilization_pct: 10 }, { id: 'drm:card1', utilization_pct: 5 }] },
    {
      gpus: [
        { id: 'drm:card1', utilization_pct: 9 },
        { id: 'drm:card2', utilization_pct: 1 },
      ],
      unreported: [{ part: 'gpu.load', reason: 'busy' }],
    },
    ['gpus'],
    { carry: new Set(['gpu.load']) },
  );
  assert.deepEqual(
    partial.gpus.map((g) => [g.id, g.utilization_pct]),
    [
      ['nvidia:0', 10],
      ['drm:card1', 9],
      ['drm:card2', 1],
    ],
    'the cards keep their order, and a new one comes last',
  );
});

test('a part that has no sensor stays named while its probe is busy for a moment', () => {
  const before = { ...TOWER, unreported: [{ part: 'fans', reason: 'no_sensor' }] };
  const tick = { cpu: TOWER.cpu, unreported: [{ part: 'fans', reason: 'busy' }] };
  const streaks = nextTimedOutStreaks(null, tick.unreported, TICK_PARTS);
  const merged = mergeSysInfo(before, tick, TICK_PARTS, { carry: transientParts(tick.unreported, streaks) });
  assert.deepEqual(merged.unreported, [{ part: 'fans', reason: 'no_sensor' }]);
  assert.equal(
    formatNotReportedLine(describeUnreported(merged, { machine: 'tower', timedOutStreaks: streaks })),
    'Fan speed',
  );
  // Busy three times in a row is a gap of its own, and says so.
  let three = null;
  for (let i = 0; i < 3; i += 1) three = nextTimedOutStreaks(three, tick.unreported, TICK_PARTS);
  const busy = mergeSysInfo(before, tick, TICK_PARTS, { carry: transientParts(tick.unreported, three) });
  assert.deepEqual(busy.unreported, [{ part: 'fans', reason: 'busy' }]);
});

test('disks missed by a busy or slow listing stay, and count only on the full refreshes', () => {
  const full = { ...TOWER, disks: [TOWER.disks[0]], unreported: [{ part: 'disks', reason: 'timed_out' }] };
  let streaks = nextTimedOutStreaks(null, full.unreported);
  const merged = mergeSysInfo(TOWER, full, null, { carry: transientParts(full.unreported, streaks) });
  assert.deepEqual(
    merged.disks.map((d) => d.mount).sort(),
    TOWER.disks.map((d) => d.mount).sort(),
    'the disks the listing missed keep their last answer',
  );
  // The five-second ticks never ask for disks, so they leave the count alone.
  for (let i = 0; i < 11; i += 1) streaks = nextTimedOutStreaks(streaks, [], TICK_PARTS);
  assert.equal(streaks.get('disks'), 1);
  streaks = nextTimedOutStreaks(streaks, full.unreported);
  assert.equal(describeUnreported(full, { machine: 'tower', timedOutStreaks: streaks }).length, 0);
  streaks = nextTimedOutStreaks(streaks, full.unreported);
  const items = describeUnreported(full, { machine: 'tower', timedOutStreaks: streaks });
  assert.deepEqual(
    items.map((i) => [i.words, i.sentence]),
    [['storage', 'This took too long to answer.']],
  );
  assert.equal(transientParts(full.unreported, streaks).size, 0, 'from the third refresh the gap is real');
});

test('a partial reply replaces only the sections it was asked for', () => {
  const tick = { node: 'tower', uptime_s: 3 * 86400 + 5, cpu: { cores: 32, usage_pct: 90 }, memory: TOWER.memory };
  const merged = mergeSysInfo(TOWER, tick, TICK_PARTS);
  assert.equal(merged.cpu.usage_pct, 90);
  assert.equal(merged.uptime_s, 3 * 86400 + 5);
  assert.deepEqual(merged.disks, TOWER.disks, 'disks stay from the last full reply');
  assert.deepEqual(merged.os, TOWER.os);
  assert.equal(merged.gpus, undefined, 'an asked section the reply left out is cleared');
  assert.equal(merged.sensors, undefined);
  const full = mergeSysInfo(TOWER, { node: 'tower', cpu: { usage_pct: 1 } }, null);
  assert.equal(full.disks, undefined, 'a full reply replaces everything');
});

test('a pending restart reads as words with the time left', () => {
  const since = new Date(1_000_000).toISOString();
  assert.equal(
    formatPendingPower({ action: 'restart', delay_s: 120, since }, { fetchedAt: 1_000_000, nowMs: 1_010_000 }),
    'Restarting in 2 min',
  );
  assert.equal(formatPendingPower({ action: 'shutdown', in_s: 30 }, { fetchedAt: 0, nowMs: 0 }), 'Shutting down in 30 s');
  assert.equal(formatPendingPower({ action: 'sleep' }, {}), 'Going to sleep soon');
  assert.equal(formatPendingPower({ action: 'restart', in_s: 5 }, { fetchedAt: 0, nowMs: 9_000 }), 'Restarting now');
});

// ── Programs ──────────────────────────────────────────────────────────────────────────────────

test('busy programs: 5 percent of the processor, 5 percent of memory, or 256 MB of graphics memory, five at most', () => {
  const sys = { cpu: { cores: 32 }, memory: { total: 64e9 }, gpus: [{ name: 'RTX 4070', memory_total: 16e9 }] };
  const rows = [
    { name: 'idle-daemon', user: 'me', count: 1, cpu_pct: 50, memory: 100e6, members: [] },
    { name: 'rustc', user: 'me', count: 12, cpu_pct: 1984, memory: 2e9, members: [{ pid: 10, start_time: '2026-11-25T05:00:00Z' }] },
    { name: 'python3', user: 'me', count: 1, cpu_pct: 20, memory: 2e9, gpu_memory: 9.1e9, members: [] },
    { name: 'chrome', user: 'me', count: 8, cpu_pct: 32, memory: 6.4e9, members: [] },
    { name: 'p4', user: 'me', count: 1, cpu_pct: 320, memory: 1e9, members: [] },
    { name: 'p5', user: 'me', count: 1, cpu_pct: 256, memory: 1e9, members: [] },
    { name: 'p6', user: 'me', count: 1, cpu_pct: 192, memory: 1e9, members: [] },
  ];
  const picked = selectBusyPrograms(rows, sys);
  assert.equal(picked.length, 5);
  assert.equal(picked[0].name, 'rustc');
  assert.equal(picked[0].primaryText, '62% of the processor');
  assert.equal(picked[1].name, 'python3');
  assert.equal(picked[1].primaryText, '9.1 GB of graphics memory');
  assert.ok(!picked.some((p) => p.name === 'idle-daemon'));
  assert.deepEqual(
    selectBusyPrograms(rows, sys, { order: 'reply' }).map((p) => p.name),
    ['rustc', 'python3', 'chrome', 'p4', 'p5'],
  );
});

test('stop wording counts a group, and protected programs explain why', () => {
  assert.deepEqual(stopConfirmText({ name: 'rustc', count: 12 }, 'tower'), {
    question: 'Stop all 12 rustc programs on tower? Anything unsaved in them is lost.',
    button: 'Stop all 12',
  });
  assert.deepEqual(stopConfirmText({ name: 'python3', count: 1 }, 'tower'), {
    question: 'Stop python3 on tower? Anything unsaved in it is lost.',
    button: 'Stop python3',
  });
  // Only members with a known start time are stopped, and the question says so when that is fewer.
  const snap = stopSnapshot({
    name: 'rustc',
    count: 70,
    members: [
      { pid: 10, start_time: '2026-12-04T10:00:00Z' },
      { pid: 11 },
      { pid: 12, start_time: '' },
      { pid: 13, start_time: '2026-12-04T10:00:01Z' },
    ],
  });
  assert.deepEqual(snap.targets.map((t) => t.pid), [10, 13]);
  assert.deepEqual(stopConfirmText(snap, 'tower'), {
    question: 'Stop 2 of the 70 rustc programs on tower? Anything unsaved in them is lost.',
    button: 'Stop 2',
  });
  assert.deepEqual(stopSnapshot({ name: 'x', count: 1, members: [{ pid: 4 }] }).targets, []);
  assert.equal(programProtection({ protected: 'system' }), 'system');
  assert.equal(programProtection({ self: true }), 'self');
  assert.equal(programProtection({ protected: 'unknown' }), null);
  assert.equal(protectionSentence('self', { machine: 'tower' }).title, 'Legion cannot stop this program.');
  assert.equal(
    protectionSentence('system', { machine: 'tower' }).title,
    'tower needs this program to run, so Legion will not stop it.',
  );
  assert.match(protectionSentence('other_user', { machine: 'tower', user: 'root' }).title, /another account \(root\)/);
  assert.equal(
    protectionSentence('other_user', { machine: 'laptop', user: 'me', osFamily: 'windows' }).title,
    'This program runs as administrator or under another account, so Legion is not allowed to stop it.',
    'Windows marks an elevated program of the same account this way too',
  );
});

// ── Traces ────────────────────────────────────────────────────────────────────────────────────

test('traces keep 24 points from the last two minutes for the three latest machines', () => {
  const store = createTraceStore();
  for (let i = 0; i < 40; i += 1) store.push('tower', 'cpu', i * 5_000, i);
  const kept = store.get('tower', 'cpu', 39 * 5_000);
  assert.equal(kept.length, TRACE_POINTS);
  assert.equal(kept[kept.length - 1].v, 39);
  assert.ok(39 * 5_000 - kept[0].t <= TRACE_WINDOW_MS);
  // Nothing new for three minutes: everything ages out.
  assert.equal(store.get('tower', 'cpu', 39 * 5_000 + 180_000).length, 0);
  // Out-of-order samples are ignored.
  store.push('tower', 'cpu', 1_000, 5);
  store.push('tower', 'cpu', 500, 9);
  assert.equal(store.get('tower', 'cpu').length, 1);

  for (const m of ['pi', 'nas', 'laptop']) store.push(m, 'cpu', 1_000, 1);
  assert.deepEqual(store.machines(), ['pi', 'nas', 'laptop']);
  store.touch('pi');
  store.push('studio', 'cpu', 1_000, 1);
  assert.deepEqual(store.machines(), ['laptop', 'pi', 'studio']);
});

test('trace geometry puts the newest sample at the right edge and never bridges a gap', () => {
  assert.deepEqual(buildTraceGeometry([]), {
    lines: [],
    areas: [],
    gaps: [[0, 100]],
    dotX: null,
    dotY: null,
  });
  const one = buildTraceGeometry([{ t: 0, v: 50, gapMs: 15_000 }]);
  assert.deepEqual(one.lines, ['M95.83,14L100,14'], 'a first sample is a short level stroke into the dot');
  assert.deepEqual(one.areas, []);
  assert.equal(one.dotY, 14);
  const samples = [0, 5, 10, 15, 40, 45].map((s, i) => ({ t: s * 1000, v: i * 10, gapMs: 15_000 }));
  const geo = buildTraceGeometry(samples);
  assert.equal(geo.lines.length, 2, 'the 25 s gap splits the line');
  const island = buildTraceGeometry([0, 40, 45].map((s) => ({ t: s * 1000, v: 20, gapMs: 15_000 })));
  assert.equal(island.lines.length, 2, 'a sample alone between gaps is its own short stroke');
  assert.match(island.lines[0], /^M58\.33,21\.2L62\.5,21\.2$/);
  assert.match(geo.lines[1], /L100,/);
  assert.equal(geo.dotY, buildTraceGeometry([{ t: 0, v: 50 }]).dotY - (50 - 50));
  const full = buildTraceGeometry([
    { t: 0, v: 100 },
    { t: 5_000, v: 0 },
  ]);
  assert.match(full.lines[0], /,2L100,26$/, 'y runs from 0 to 100 percent inside the inset');
});

test('a trace names the time it saw nothing in: before, between and after its samples', () => {
  const at = (list) => list.map((s) => ({ t: s * 1000, v: 50, gapMs: 15_000 }));
  assert.deepEqual(buildTraceGeometry(at([0, 60, 120])).gaps.length, 2);
  const middle = buildTraceGeometry(at([0, 5, 10, 60, 65, 70, 75, 80, 85, 90, 95, 100, 105, 110, 115, 120]));
  assert.deepEqual(middle.gaps, [[8.33, 50]], 'the line starts at the left edge and breaks once');
  assert.equal(middle.dotX, 100);
  const late = buildTraceGeometry(at([60, 65, 70]), { nowMs: 72_000 });
  assert.equal(late.dotX, 100, 'a sample that is still current sits at the edge');
  const old = buildTraceGeometry(at([0, 5, 10]), { nowMs: 70_000 });
  assert.equal(old.dotX, 50, 'an old one stays where it was');
  assert.deepEqual(old.gaps.at(-1), [50, 100], 'and the time since is a gap');
});

test('traces side by side share one stretch of time, from two minutes up to ten', () => {
  const series = (from, to) => [from, to].map((t) => ({ t: t * 1000, v: 1, gapMs: 15_000 }));
  assert.equal(traceSpan([], 0), TRACE_WINDOW_MS);
  assert.equal(traceSpan([series(0, 30)], 30_000), TRACE_WINDOW_MS);
  assert.equal(traceSpan([series(0, 300), series(200, 300)], 300_000), 300_000);
  assert.equal(traceSpan([series(0, 5_000)], 5_000_000), HISTORY_WINDOW_MS);
  assert.equal(traceSpan([series(0, 100)], 200_000), 200_000, 'an old trace reaches from its start to now');
});

test('a fleet refresh adds one sample per reply, however often it is seen', () => {
  const store = createTraceStore({ maxMachines: 200, windowMs: HISTORY_WINDOW_MS, maxPoints: 180 });
  const sys = { cpu: { usage_pct: 30 }, gpus: [{ id: 'nvidia:0', utilization_pct: 12 }, { name: 'no load' }] };
  const fleet = [
    { name: 'tower', reachable: true, sys },
    { name: 'laptop', reachable: false, sys: { cpu: { usage_pct: 1 } } },
    { name: 'pi', reachable: true, sys: null },
  ];
  recordFleetLoad(fleet, { refreshMs: 10_000, at: 1_000, store });
  recordFleetLoad(fleet, { refreshMs: 10_000, at: 2_000, store });
  assert.deepEqual(store.machines(), ['tower'], 'a machine that did not answer has no load');
  assert.deepEqual(store.get('tower', 'cpu', 2_000), [{ t: 1_000, v: 30, gapMs: 30_000 }]);
  assert.equal(store.get('tower', 'gpu:nvidia:0', 2_000).length, 1);
  recordFleetLoad([{ ...fleet[0], sys: { ...sys } }], { refreshMs: 10_000, at: 11_000, store });
  assert.equal(store.get('tower', 'cpu', 11_000).length, 2);
  const [, last] = store.get('tower', 'cpu', 11_000);
  assert.equal(isSampleCurrent(last, 41_000), true);
  assert.equal(isSampleCurrent(last, 42_000), false, 'three missed refreshes');
  // "Only when you refresh": a figure is not old just because nothing asks.
  recordFleetLoad([{ ...fleet[0], sys: { ...sys } }], { refreshMs: 0, at: 50_000, store });
  assert.equal(isSampleCurrent(store.get('tower', 'cpu', 50_000).at(-1), 110_000), true);
});

test('a sample from an open Overview ends no wait that the refresh before it allowed', () => {
  const store = createTraceStore();
  store.push('tower', 'cpu', 0, 10, 180_000);
  store.push('tower', 'cpu', 5_000, 10, 15_000);
  const newest = store.get('tower', 'cpu').at(-1);
  assert.equal(isSampleCurrent(newest, 180_000), true);
  assert.equal(isSampleCurrent(newest, 180_001), false);
});

test('the figures shown of a machine are as old as its newest sample, and old once that is', () => {
  const store = createTraceStore({ windowMs: HISTORY_WINDOW_MS });
  const tower = { name: 'tower', reachable: true, lastSeenAt: 20_000 };
  store.push('tower', 'cpu', 10_000, 30, 15_000);
  assert.equal(machineHeardAt(tower, { store }), 10_000, 'an answer without figures makes them no newer');
  assert.equal(machineHeardAt(tower, { store, freshAt: 30_000 }), 30_000);
  assert.equal(isMachineOld(tower, 25_000, { store }), false);
  assert.equal(isMachineOld(tower, 26_000, { store }), true);
  assert.equal(isMachineOld({ ...tower, unanswered: true }, 11_000, { store }), true);

  store.get('tower', 'cpu', 10_001 + HISTORY_WINDOW_MS); // the sample has gone by then
  assert.equal(machineHeardAt(tower, { store }), 20_000);
  assert.equal(isMachineOld(tower, 20_001 + HISTORY_WINDOW_MS, { store }), true, 'and is not taken for a fresh one');
  assert.equal(isMachineOld({ name: 'pi', reachable: true, lastSeenAt: null }, 1e9, { store }), false);
});

// ── Polling ───────────────────────────────────────────────────────────────────────────────────

test('the tick plan asks for moving parts every 5 s, jobs every other tick, everything every minute', () => {
  const first = overviewTickPlan(0);
  assert.equal(first.full, true);
  assert.equal(first.infoParts, null);
  assert.equal(first.power, true);
  const second = overviewTickPlan(1);
  assert.deepEqual(second.infoParts, TICK_PARTS);
  assert.ok(!second.infoParts.includes('disks'));
  assert.ok(!second.infoParts.includes('os'));
  assert.equal(second.jobs, false);
  assert.equal(second.power, false);
  assert.equal(overviewTickPlan(2).jobs, true);
  assert.equal(overviewTickPlan(FULL_TICK_EVERY).full, true);
  assert.equal(overviewTickPlan(5, { full: true }).infoParts, null);
});

test('attention modes and backoff follow the schedule', () => {
  assert.equal(attentionMode(10_000, 0), 'live');
  assert.equal(attentionMode(ATTENTION_LIVE_MS, 0), 'relaxed');
  assert.equal(attentionMode(ATTENTION_PAUSE_MS, 0), 'paused');
  assert.deepEqual([0, 1, 2, 3, 4, 9].map(backoffDelay), [0, 5_000, 10_000, 20_000, 30_000, 30_000]);
});

function makePoller(clock, opts = {}) {
  const state = { visible: true, calls: [], resolvers: [], stale: [], modes: [], catchUps: [], rechecks: 0, input: clock.now() };
  const poller = createOverviewPoller({
    clock,
    isVisible: () => state.visible,
    lastInputAt: () => state.input,
    onStaleChange: (s) => state.stale.push(s),
    onModeChange: (m) => state.modes.push(m),
    onCatchUpChange: (v) => state.catchUps.push(v),
    onRepeatedFailure: () => {
      state.rechecks += 1;
    },
    fetchTick(plan) {
      state.calls.push({ at: clock.now(), plan });
      if (opts.answer) return opts.answer(plan, state);
      return new Promise((resolve) => state.resolvers.push(resolve));
    },
  });
  return { poller, state };
}

test('the poller never overlaps, goes stale after 15 s, and asks nothing while hidden', async () => {
  const clock = createFakeClock();
  const { poller, state } = makePoller(clock);
  poller.start({ immediate: true });
  assert.equal(state.calls.length, 1);
  assert.equal(state.calls[0].plan.full, true);

  await clock.advance(16_000);
  assert.equal(state.calls.length, 1, 'no second tick while the first is out');
  assert.equal(poller.getState().stale, true);

  state.resolvers.shift()(true);
  await flush();
  assert.equal(poller.getState().stale, false);

  // The next tick waits for the interval since the last one started, never sooner.
  await clock.advance(1);
  assert.equal(state.calls.length, 2);
  state.resolvers.shift()(true);
  await flush();
  await clock.advance(5_000);
  assert.equal(state.calls.length, 3);
  assert.equal(state.calls[2].at - state.calls[1].at, 5_000, 'five seconds from one tick to the next');
  assert.deepEqual(state.calls[2].plan.infoParts, TICK_PARTS);
  state.resolvers.shift()(true);
  await flush();

  state.visible = false;
  poller.onVisibilityChange();
  assert.equal(poller.getState().timersRunning, false);
  assert.equal(clock.pending(), 0, 'no timer is left running while hidden');
  await clock.advance(120_000);
  assert.equal(state.calls.length, 3, 'a hidden screen asks nothing');

  state.visible = true;
  poller.onVisibilityChange();
  poller.onVisibilityChange();
  assert.equal(state.calls.length, 4, 'coming back asks once, even when told twice');
  poller.stop();
  assert.equal(clock.pending(), 0);
});

test('a minute of live values wakes the page for the ticks and little else', async () => {
  const clock = createFakeClock();
  let wakes = 0;
  const counting = {
    ...clock,
    setTimeout: (fn, ms) =>
      clock.setTimeout(() => {
        wakes += 1;
        fn();
      }, ms),
  };
  const { poller, state } = makePoller(counting, { answer: () => true });
  poller.start({ immediate: true });
  await clock.advance(60_000);
  assert.equal(state.calls.length, 13);
  assert.ok(wakes <= 20, `${wakes} wake-ups`);

  // Back from relaxed to live, a machine that stops answering is old after the live limit again.
  await clock.advance(140_000);
  assert.equal(poller.getState().mode, 'relaxed');
  state.input = clock.now();
  poller.noteInput();
  await clock.advance(5_000);
  assert.equal(poller.getState().mode, 'live');
  assert.equal(poller.getState().stale, false);
  poller.stop();
  assert.equal(clock.pending(), 0);
});

test('a machine that goes quiet right after relaxing ends is shown as old within seconds', async () => {
  const clock = createFakeClock();
  let quiet = false;
  const { poller, state } = makePoller(clock, { answer: () => (quiet ? new Promise(() => {}) : true) });
  poller.start({ immediate: true });
  await clock.advance(200_000);
  assert.equal(poller.getState().mode, 'relaxed');
  quiet = true;
  state.input = clock.now();
  poller.noteInput();
  await clock.advance(16_000);
  assert.equal(poller.getState().stale, true);
  poller.stop();
});

test('the poller relaxes after three idle minutes, pauses after fifteen, and wakes on input', async () => {
  const clock = createFakeClock();
  const { poller, state } = makePoller(clock, { answer: () => true });
  poller.start({ immediate: true });
  await clock.advance(ATTENTION_LIVE_MS);
  const liveCalls = state.calls.length;
  assert.equal(liveCalls, 1 + ATTENTION_LIVE_MS / 5_000);
  assert.equal(poller.getState().mode, 'relaxed');

  await clock.advance(60_000);
  assert.equal(state.calls.length - liveCalls, 2, 'one tick every 30 s while relaxed');
  assert.equal(poller.getState().stale, false);

  await clock.advance(ATTENTION_PAUSE_MS);
  assert.equal(poller.getState().mode, 'paused');
  const pausedAt = state.calls.length;
  await clock.advance(10 * 60_000);
  assert.equal(state.calls.length, pausedAt, 'nothing is asked while paused');
  assert.equal(poller.getState().stale, false, 'paused is not "not answering"');
  assert.equal(clock.pending(), 0, 'no timer runs while paused');

  state.input = clock.now();
  poller.noteInput();
  await flush();
  assert.equal(state.calls.length, pausedAt + 1, 'input resumes with one tick at once');
  assert.equal(poller.getState().mode, 'live');
  assert.deepEqual(state.modes, ['relaxed', 'paused', 'live']);
  poller.stop();
});

test('waking from a pause keeps old values dimmed until a full tick answers, and stale if it fails', async () => {
  const clock = createFakeClock();
  const { poller, state } = makePoller(clock);
  poller.start({ immediate: true });
  state.resolvers.shift()(true);
  await flush();
  const freshAt = poller.getState().lastFreshAt;
  // Answer every tick until the screen pauses, then nothing for a while.
  while (poller.getState().mode !== 'paused') {
    await clock.advance(1_000);
    while (state.resolvers.length > 0) state.resolvers.shift()(true);
    await flush();
  }
  const lastAnswer = poller.getState().lastFreshAt;
  assert.ok(lastAnswer > freshAt);
  await clock.advance(5 * 60_000);

  state.input = clock.now();
  poller.noteInput();
  const resume = state.calls[state.calls.length - 1];
  assert.equal(resume.plan.full, true, 'waking asks for everything');
  assert.equal(poller.getState().catchingUp, true);
  assert.equal(poller.getState().lastFreshAt, lastAnswer, 'nothing counts as fresh before the answer');
  await clock.advance(3_000);
  assert.equal(poller.getState().stale, false, 'not "not answering" while the first answer is out');

  state.resolvers.shift()(false);
  await flush();
  assert.equal(poller.getState().catchingUp, false);
  assert.equal(poller.getState().stale, true, 'a failed wake shows stale at once');
  assert.deepEqual(state.catchUps, [true, false]);
  poller.stop();
});

test('coming back after a minute away asks for everything; a short glance away does not', async () => {
  const clock = createFakeClock();
  const { poller, state } = makePoller(clock, { answer: () => true });
  poller.start({ immediate: true });
  await clock.advance(5_000);
  state.visible = false;
  poller.onVisibilityChange();
  await clock.advance(10_000);
  state.visible = true;
  poller.onVisibilityChange();
  await flush();
  assert.equal(state.calls[state.calls.length - 1].plan.full, false, 'ten seconds away: the usual tick');
  assert.equal(poller.getState().catchingUp, false);

  state.visible = false;
  poller.onVisibilityChange();
  await clock.advance(90_000);
  state.visible = true;
  poller.onVisibilityChange();
  assert.equal(state.calls[state.calls.length - 1].plan.full, true, 'ninety seconds away: everything');
  poller.stop();
});

test('failures back off 5, 10, 20, 30 s, ask for a re-check after three, and reset on success', async () => {
  const clock = createFakeClock();
  let ok = false;
  const { poller, state } = makePoller(clock, { answer: () => ok });
  poller.start({ immediate: true });
  await clock.advance(5_000 + 10_000 + 20_000 + 30_000 + 30_000);
  const gaps = state.calls.slice(1).map((c, i) => c.at - state.calls[i].at);
  assert.deepEqual(gaps, [5_000, 10_000, 20_000, 30_000, 30_000]);
  assert.equal(state.rechecks, 1, 'the fleet is asked to re-check once, after the third failure');
  assert.equal(poller.getState().stale, true);

  ok = true;
  await clock.advance(30_000);
  assert.equal(poller.getState().failures, 0);
  assert.equal(poller.getState().stale, false);
  const n = state.calls.length;
  await clock.advance(5_000);
  assert.equal(state.calls.length, n + 1, 'back to every 5 s');
  poller.stop();
});

test('a refresh asked for while a tick is out runs once, right after it', async () => {
  const clock = createFakeClock();
  const { poller, state } = makePoller(clock);
  poller.start({ immediate: true });
  poller.refreshNow({ full: false });
  poller.refreshNow({ full: true });
  assert.equal(state.calls.length, 1);
  state.resolvers.shift()(true);
  await flush();
  assert.equal(state.calls.length, 2);
  assert.equal(state.calls[1].plan.full, true, 'a queued full refresh wins over a plain one');
  state.resolvers.shift()(true);
  await flush();
  assert.equal(state.calls.length, 2);
  poller.stop();
});

test('the attention tracker records input with passive listeners and stops cleanly', () => {
  const added = [];
  const removed = [];
  const target = {
    addEventListener: (type, fn, opts) => added.push({ type, fn, opts }),
    removeEventListener: (type, fn, opts) => removed.push({ type, fn, opts }),
  };
  let now = 100;
  const tracker = createAttentionTracker({ target, now: () => now });
  const seen = [];
  tracker.subscribe((t) => seen.push(t));
  tracker.start();
  tracker.start();
  assert.equal(added.length, 5, 'one listener per event, added once');
  assert.ok(added.every((a) => a.opts.passive === true && a.opts.capture === true));
  now = 250;
  added[0].fn();
  assert.equal(tracker.lastInputAt(), 250);
  assert.deepEqual(seen, [250]);
  tracker.stop();
  assert.equal(removed.length, 5);
});
