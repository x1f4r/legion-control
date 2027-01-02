// Pure helpers and the polling controller for the Machine Overview screen and Machines list warnings.
//
// Everything a threshold decides lives here, so the Overview, the Machines list and the check-up
// agree on what "almost full", "running hot" and "battery low" mean.

import {
  busyReasonLabel,
  clampPct,
  diskUsagePct,
  formatBytePair,
  formatBytes,
  formatDuration,
  formatRelativeTime,
  machineMetrics,
  osLabel,
  realDisks,
  shortName,
} from './format.js';
import { formatFriendlyUptime, machineRefused } from './activity.js';

export const OVERVIEW_POLL_MS = 5_000;
export const OVERVIEW_RELAXED_MS = 30_000;
export const OVERVIEW_STALE_MS = 15_000;
/** Input in the last three minutes keeps the screen live; after fifteen it pauses. */
export const ATTENTION_LIVE_MS = 3 * 60_000;
export const ATTENTION_PAUSE_MS = 15 * 60_000;
/** Waits after one, two, three and more failed ticks in a row. */
export const OVERVIEW_BACKOFF_MS = [5_000, 10_000, 20_000, 30_000];
export const FAILURES_BEFORE_RECHECK = 3;
/** Sections asked every tick; disks and os only on the full tick (listing disks touches every mount). */
export const TICK_PARTS = ['cpu', 'memory', 'gpus', 'sensors', 'battery'];
export const FULL_TICK_EVERY = 12;
export const JOBS_TICK_EVERY = 2;
export const OVERVIEW_PROCS_LIMIT = 12;
export const ALL_PROGRAMS_LIMIT = 30;
export const RUNNING_JOBS_LIMIT = 20;

export const BUSY_PCT_THRESHOLD = 60;
export const STORAGE_LOW_FREE_PCT = 5;
/** From here on a disk's figure is amber, before it is almost full and gets a sentence. */
export const STORAGE_WATCH_PCT = 90;
export const STORAGE_SMALL_FREE_BYTES = 2 * 1024 ** 3;
export const STORAGE_SMALL_GUARD_PCT = 20;
export const TEMP_AMBER_C = 85;
export const BATTERY_AMBER_PCT = 15;
export const MEMORY_SHORT_PCT = 5;
export const PROC_MIN_CPU_PCT = 5;
export const PROC_MIN_MEM_PCT = 5;
/** The same bar where the machine did not say how much memory it has. */
export const PROC_MIN_MEM_BYTES = 1e9;
export const PROC_MIN_GPU_BYTES = 256 * 1000 * 1000;
export const MAX_USING_NOW_ROWS = 5;
export const MAX_STORAGE_ROWS = 3;
export const NOT_REPORTED_LINE_ITEMS = 3;
export const TIMED_OUT_STREAK = 3;

export const TRACE_WINDOW_MS = 120_000;
export const TRACE_POINTS = 24;
export const TRACE_GAP_MS = 15_000;
export const TRACE_MACHINES = 3;
/** Without automatic refreshing a sample counts as current for this long. */
export const MANUAL_GAP_MS = 60_000;
/** The shared history: as long as a trace ever reaches, for every machine of a large fleet. */
export const HISTORY_WINDOW_MS = 10 * 60_000;
export const HISTORY_POINTS = 180;
export const HISTORY_MACHINES = 200;

// ── Thresholds ────────────────────────────────────────────────────────────────────────────────

/** "0.8 GB" from a tenth of a gigabyte up, so a short memory figure reads like the bars beside it. */
export function formatBytesInGb(bytes) {
  if (Number.isFinite(bytes) && bytes >= 0.1e9 && bytes < 1e9) return `${Math.round(bytes / 1e8) / 10} GB`;
  return formatBytes(bytes);
}

/**
 * "10 of 64 GB" and "0.5 of 16 GB": the used figure in the total's unit, so a bar's two numbers
 * compare at a glance. Below a twentieth of that unit it falls back to "40 MB of 16 GB".
 */
export function formatUsedOfTotal(used, total) {
  if (!Number.isFinite(used) || !Number.isFinite(total) || total <= 0) return formatBytePair(used, total);
  const units = ['B', 'KB', 'MB', 'GB', 'TB', 'PB'];
  let scale = 1;
  let unit = 0;
  while (total / scale >= 1000 && unit < units.length - 1) {
    scale *= 1000;
    unit += 1;
  }
  const u = used / scale;
  if (unit > 0 && u < 0.05) return formatBytePair(used, total);
  const fmt = (v) => (v >= 10 ? String(Math.round(v)) : String(Math.round(v * 10) / 10));
  return `${fmt(u)} of ${fmt(total / scale)} ${units[unit]}`;
}

/** Almost full: under 5% free, or under 2 GiB free while under 20% free (a small system disk). */
export function isStorageAlmostFull(disk) {
  if (!disk || !Number.isFinite(disk.total) || disk.total <= 0) return false;
  if (!Number.isFinite(disk.available)) return false;
  const available = Math.max(0, disk.available);
  const freePct = (available / disk.total) * 100;
  if (freePct < STORAGE_LOW_FREE_PCT) return true;
  return available < STORAGE_SMALL_FREE_BYTES && freePct < STORAGE_SMALL_GUARD_PCT;
}

/** A disk whose figure deserves a look: almost full, or 90% used and up. */
export function isStorageWatched(disk) {
  return isStorageAlmostFull(disk) || diskUsagePct(disk) >= STORAGE_WATCH_PCT;
}

export function isTemperatureAmber(tempC) {
  return Number.isFinite(tempC) && tempC >= TEMP_AMBER_C;
}

export function isBatteryAmber(battery) {
  if (!battery || !Number.isFinite(battery.percent)) return false;
  if (battery.state === 'charging') return false;
  return battery.percent <= BATTERY_AMBER_PCT;
}

/** Memory is short when what is still available is under 5% of the total. */
export function isMemoryShort(memory) {
  if (!memory || !Number.isFinite(memory.total) || memory.total <= 0) return false;
  if (!Number.isFinite(memory.available)) return false;
  return (Math.max(0, memory.available) / memory.total) * 100 < MEMORY_SHORT_PCT;
}

/**
 * Returns true when processor or any graphics card utilization is strictly above 60%.
 */
export function isOverviewBusy(sysInfo) {
  if (!sysInfo || typeof sysInfo !== 'object') return false;
  if (Number.isFinite(sysInfo.cpu?.usage_pct) && sysInfo.cpu.usage_pct > BUSY_PCT_THRESHOLD) {
    return true;
  }
  if (Array.isArray(sysInfo.gpus)) {
    for (const gpu of sysInfo.gpus) {
      if (Number.isFinite(gpu?.utilization_pct) && gpu.utilization_pct > BUSY_PCT_THRESHOLD) {
        return true;
      }
    }
  }
  return false;
}

/**
 * The state line of the Overview: "Busy, on for 3 days" or "Idle, on for 3 days". `busy` is what
 * the machine says about itself (jobs, agents), which counts as much as its load. Without `isKnown`
 * it did not say that yet.
 */
export function formatOverviewStateLine(sysInfo, { busy = false, isKnown = true } = {}) {
  // Without figures all that is known is that it answers, as its row in the list says too.
  const status = busy || isOverviewBusy(sysInfo) ? 'Busy' : sysInfo && isKnown ? 'Idle' : 'On';
  if (sysInfo && Number.isFinite(sysInfo.uptime_s) && sysInfo.uptime_s >= 0) {
    const up = formatFriendlyUptime(sysInfo.uptime_s);
    if (up) return status === 'On' ? `On for ${up}` : `${status}, on for ${up}`;
  }
  return status;
}

// ── A machine in words ────────────────────────────────────────────────────────────────────────

function isAsking(machine) {
  return machine.status === 'asking' || Boolean(machine.asking);
}

/** Whether a machine said what it does: nobody is idle before that. */
export const isWorkKnown = (machine) => Array.isArray(machine.jobs) && Boolean(machine.busyState);

function formatMachineWork(machine) {
  if (machine.runningJobs > 0) {
    return `${machine.runningJobs} ${machine.runningJobs === 1 ? 'thing' : 'things'} running`;
  }
  const labels = (Array.isArray(machine.busyReasons) ? machine.busyReasons : []).map(busyReasonLabel).filter(Boolean);
  if (labels.length === 1) return `Busy with ${labels[0]}`;
  if (labels.length > 1) return `Busy with ${labels[0]} and ${labels.length - 1} more`;
  if (machine.busy || isOverviewBusy(machine.sys)) return 'Busy';
  return isWorkKnown(machine) ? 'Idle' : 'On';
}

/**
 * One plain state for a machine's row: "2 things running", "Busy with agents", "Idle", "Waking…",
 * "14 days ago". Under the heading Off the last one is when it was last on; a machine never seen
 * there has nothing to add and gives ''. `seenAt` is when what is shown was true, if that is old,
 * and `saidWhy`: the screen already says that no machine is heard.
 */
export function formatMachineRowState(machine, nowMs = Date.now(), { wakePending = false, seenAt = null, saidWhy = false } = {}) {
  if (!machine) return '';
  if (machine.unanswered) {
    return saidWhy ? formatStaleLine(seenAt || machine.lastSeenAt, nowMs, { saidWhy }) : 'Not reachable';
  }
  if (isAsking(machine)) return 'Checking…';
  if (!machine.reachable) {
    if (wakePending) return 'Waking…';
    if (machineRefused(machine)) return 'No access';
    return machine.lastSeenAt ? formatRelativeTime(machine.lastSeenAt, nowMs) || '' : '';
  }
  // What it was doing back then is not what it is doing: say how old the figures are instead.
  const text = seenAt ? formatStaleLine(seenAt, nowMs, { saidWhy: true }) : formatMachineWork(machine);
  if (!machine.isLocalComputer || machine.name === 'This computer') return text;
  return `This computer, ${text.charAt(0).toLowerCase()}${text.slice(1)}`;
}

/** The state beside a machine's own title: "Busy, on for 11 hours", "Off, last on 14 days ago". */
export function formatMachineStateLine(machine, nowMs = Date.now(), { wakePending = false } = {}) {
  if (!machine) return '';
  if (machine.unanswered) return 'Not reachable';
  if (isAsking(machine)) return 'Checking…';
  if (!machine.reachable) {
    if (wakePending) return 'Waking…';
    if (machineRefused(machine)) return 'No access';
    const seen = machine.lastSeenAt ? formatRelativeTime(machine.lastSeenAt, nowMs) : '';
    return seen && seen !== 'just now' ? `Off, last on ${seen}` : 'Off';
  }
  return formatOverviewStateLine(machine.sys, { busy: machine.busy, isKnown: isWorkKnown(machine) });
}

/**
 * The three figures of a machine's row, in the order its legend names them. A figure the machine
 * does not report is null, so the others keep their place. `look` marks one that needs a look.
 */
export function machineFigures(sysInfo) {
  const metrics = machineMetrics(sysInfo);
  if (!metrics) return null;
  const memory = sysInfo.memory;
  const figures = [
    {
      id: 'cpu',
      label: 'Processor',
      pct: Number.isFinite(sysInfo.cpu?.usage_pct) ? metrics.cpuPct : null,
      look: false,
    },
    {
      id: 'memory',
      label: 'Memory',
      pct: Number.isFinite(memory?.total) && memory.total > 0 ? metrics.memPct : null,
      look: isMemoryShort(memory),
    },
    {
      id: 'storage',
      label: 'Storage',
      pct: metrics.disk ? metrics.diskPct : null,
      look: realDisks(sysInfo.disks).some(isStorageWatched),
    },
  ];
  return figures.some((f) => f.pct !== null) ? figures : null;
}

/**
 * The amber words of a machine's row, or null. With the figures shown, a disk that is filling up
 * is already an amber figure; without them it needs the words: "Storage 93%".
 */
export function machineLook(sysInfo, { figures = true } = {}) {
  const words = machineAttentionLabel(sysInfo);
  if (words || figures) return words;
  const storage = (machineFigures(sysInfo) || []).find((f) => f.id === 'storage');
  return storage?.look ? `Storage ${storage.pct}%` : null;
}

/** How old the figures shown of a machine are, in its row, its head and its Overview: "Updated 20 s ago". */
export function formatStaleLine(heardAt, nowMs = Date.now(), { saidWhy = false } = {}) {
  let age = null;
  if (Number.isFinite(heardAt) && heardAt > 0) {
    const s = Math.max(0, Math.round((nowMs - heardAt) / 1000));
    age = s < 60 ? `${s} s ago` : formatRelativeTime(heardAt, nowMs);
  }
  if (saidWhy) return age ? `Updated ${age}` : '';
  return age ? `Not answering, updated ${age}` : 'Not answering';
}

/** The hottest reported part, processor or a graphics card, or null. */
export function maxTemperature(sysInfo) {
  if (!sysInfo || typeof sysInfo !== 'object') return null;
  let hottest = null;
  if (Number.isFinite(sysInfo.cpu?.temperature_c)) {
    hottest = { tempC: sysInfo.cpu.temperature_c, source: 'cpu' };
  }
  if (Array.isArray(sysInfo.gpus)) {
    for (const gpu of sysInfo.gpus) {
      if (!Number.isFinite(gpu?.temperature_c)) continue;
      if (!hottest || gpu.temperature_c > hottest.tempC) {
        hottest = { tempC: gpu.temperature_c, source: 'gpu' };
      }
    }
  }
  return hottest;
}

// ── Disks ─────────────────────────────────────────────────────────────────────────────────────

/** The system disk: "/" on Linux and macOS, "C:\" on Windows. */
export function isSystemMount(mount) {
  if (typeof mount !== 'string') return false;
  return mount === '/' || /^c:[\\/]?$/i.test(mount);
}

/**
 * A disk's name for a person: null for the system disk (it is "Storage"), the drive letter on
 * Windows ("D:"), otherwise the last path segment ("/Volumes/Photos" is "Photos").
 */
export function diskDisplayName(mount) {
  if (typeof mount !== 'string' || !mount) return null;
  if (isSystemMount(mount)) return null;
  const drive = mount.match(/^([a-z]):[\\/]?$/i);
  if (drive) return `${drive[1].toUpperCase()}:`;
  const parts = mount.split(/[\\/]+/).filter(Boolean);
  return parts.length > 0 ? parts[parts.length - 1] : mount;
}

/** Real disks with free space reported: the system disk first, then the fullest first. */
export function storageDisks(disks) {
  const list = realDisks(disks).filter((d) => Number.isFinite(d.available));
  return [...list].sort((a, b) => {
    const sa = isSystemMount(a.mount) ? 1 : 0;
    const sb = isSystemMount(b.mount) ? 1 : 0;
    if (sa !== sb) return sb - sa;
    return diskUsagePct(b) - diskUsagePct(a);
  });
}

function diskLabel(disk, sole) {
  const name = diskDisplayName(disk.mount);
  if (name === null || sole) return 'Storage';
  return name;
}

/**
 * Returns the single amber attention phrase for the Machines list, derived from `sys.info` already
 * held by the list, or null when nothing needs attention.
 */
export function machineAttentionLabel(sysInfo) {
  if (!sysInfo || typeof sysInfo !== 'object') return null;
  const hottest = maxTemperature(sysInfo);
  if (hottest && isTemperatureAmber(hottest.tempC)) return 'Running hot';
  if (isBatteryAmber(sysInfo.battery)) return 'Battery low';
  if (realDisks(sysInfo.disks).some((d) => isStorageAlmostFull(d))) return 'Storage almost full';
  if (isMemoryShort(sysInfo.memory)) return 'Memory almost full';
  return null;
}

// ── Rows ──────────────────────────────────────────────────────────────────────────────────────

/** What the battery is doing, in words, or null: "charging, 1 h 5 min left", "3 h 10 min left". */
function formatBatteryNote(battery) {
  const time =
    Number.isFinite(battery.time_left_s) && battery.time_left_s > 0
      ? `${formatDuration(battery.time_left_s)} left`
      : null;
  if (battery.state === 'charging') return time ? `charging, ${time}` : 'charging';
  if (battery.state === 'full') return 'full';
  if (battery.state === 'discharging') return time;
  return battery.on_ac === true ? 'plugged in' : null;
}

function formatRpm(rpm) {
  return `${Math.round(rpm).toLocaleString('en-US')} rpm`;
}

function degrees(tempC) {
  return `${Math.round(tempC)} °C`;
}

/** The series key a card's trace is kept under. */
export function gpuSeriesKey(gpu, idx) {
  return `gpu:${gpu?.id || gpu?.name || idx}`;
}

function gpuHasMemory(gpu) {
  if (!Number.isFinite(gpu?.memory_used)) return false;
  if (gpu.memory_shared === true) return true;
  return Number.isFinite(gpu.memory_total) && gpu.memory_total > 0;
}

// What a node calls a card it can name only by maker ("AMD GPU", "Intel GPU", "GPU").
const GENERIC_GPU_NAME = /^(?:[a-z]+ )?gpu$/i;

/**
 * The name a card is shown under when there are two or more. A card that shares the system's
 * memory and has no real model name is the processor's built-in graphics, and reads as that.
 */
export function gpuDisplayName(gpu, idx) {
  const raw = typeof gpu?.name === 'string' ? gpu.name.trim() : '';
  if (gpu?.memory_shared === true && (!raw || GENERIC_GPU_NAME.test(raw))) return 'Built-in graphics';
  return raw || `Graphics ${idx + 1}`;
}

/** A card is drawn only when it reports a figure: load, memory or temperature. */
export function reportableGpus(sysInfo) {
  if (!Array.isArray(sysInfo?.gpus)) return [];
  return sysInfo.gpus.filter(
    (gpu) =>
      gpu &&
      typeof gpu === 'object' &&
      (Number.isFinite(gpu.utilization_pct) || gpuHasMemory(gpu) || Number.isFinite(gpu.temperature_c)),
  );
}

function joinParts(parts) {
  return parts.filter(Boolean).join(', ');
}

/** The name people know a card by: "RTX 4070", not "NVIDIA GeForce RTX 4070". */
function gpuShortName(name) {
  const short = name
    .replace(/\((?:R|TM)\)/gi, '')
    .replace(/^(?:nvidia|amd|intel)\s+/i, '')
    .replace(/^geforce\s+/i, '')
    .replace(/\s+/g, ' ')
    .trim();
  return short && !GENERIC_GPU_NAME.test(short) ? short : name;
}

/**
 * Builds the Overview's readings strictly from values the machine reports. Each block is one part;
 * each line is a label, a value with an optional quieter `aside`, and either a trace (activity), a
 * bar (capacity) or nothing. Nothing is emitted for a missing value: no empty rows, no dashes.
 * `amber` also earns a sentence in the attention strip; `look` only colours the figure.
 */
export function buildOverviewRows(sysInfo, { technical = false } = {}) {
  if (!sysInfo || typeof sysInfo !== 'object') return [];
  const blocks = [];

  // Processor: load as a trace, temperature on the same row.
  const cpu = sysInfo.cpu || {};
  const hasLoad = Number.isFinite(cpu.usage_pct);
  const hasTemp = Number.isFinite(cpu.temperature_c);
  if (hasLoad || hasTemp) {
    const pct = hasLoad ? clampPct(cpu.usage_pct) : null;
    const amber = hasTemp && isTemperatureAmber(cpu.temperature_c);
    const tech =
      technical && Array.isArray(cpu.load) && Number.isFinite(cpu.load[0]) ? `load ${cpu.load[0].toFixed(1)}` : null;
    blocks.push({
      id: 'cpu',
      lines: [
        {
          id: 'cpu',
          label: 'Processor',
          techLabel: technical ? 'cpu' : null,
          value: pct != null ? `${pct}%` : degrees(cpu.temperature_c),
          aside: pct != null && hasTemp ? degrees(cpu.temperature_c) : null,
          kind: hasLoad ? 'trace' : 'plain',
          series: hasLoad ? 'cpu' : null,
          sample: pct,
          amber,
          tech,
          aria: joinParts([
            'Processor',
            pct != null ? `${pct} percent` : null,
            hasTemp ? `${Math.round(cpu.temperature_c)} degrees` : null,
          ]),
          strip: amber ? 'Processor running hot' : null,
        },
      ],
    });
  }

  // Memory: how full, as a bar.
  const mem = sysInfo.memory || {};
  if (Number.isFinite(mem.total) && mem.total > 0 && Number.isFinite(mem.used)) {
    const used = Math.max(0, mem.used);
    const pct = clampPct((used / mem.total) * 100);
    const short = isMemoryShort(mem);
    const value = short ? `${formatBytesInGb(mem.available)} left` : formatUsedOfTotal(used, mem.total);
    const tech =
      technical && Number.isFinite(mem.swap_used) && mem.swap_used > 0
        ? Number.isFinite(mem.swap_total) && mem.swap_total > 0
          ? `swap ${formatBytePair(mem.swap_used, mem.swap_total)}`
          : `swap ${formatBytes(mem.swap_used)}`
        : null;
    blocks.push({
      id: 'memory',
      lines: [
        {
          id: 'memory',
          label: 'Memory',
          techLabel: technical ? 'ram' : null,
          value,
          kind: 'bar',
          pct,
          amber: short,
          tech,
          aria: short ? `Memory, ${value}` : `Memory, ${pct} percent used`,
          strip: short ? 'Memory almost full' : null,
        },
      ],
    });
  }

  // Graphics: one block per card that reports a figure.
  const cards = reportableGpus(sysInfo);
  const multi = cards.length > 1;
  cards.forEach((gpu, idx) => {
    const key = gpuSeriesKey(gpu, idx);
    const name = gpuShortName(gpuDisplayName(gpu, idx));
    const label = multi ? name : 'Graphics';
    const hasUtil = Number.isFinite(gpu.utilization_pct);
    const hasGpuTemp = Number.isFinite(gpu.temperature_c);
    const amber = hasGpuTemp && isTemperatureAmber(gpu.temperature_c);
    const lines = [];
    if (hasUtil || hasGpuTemp) {
      const pct = hasUtil ? clampPct(gpu.utilization_pct) : null;
      const fan = Number.isFinite(gpu.fan_pct)
        ? `fan ${clampPct(gpu.fan_pct)}%`
        : Number.isFinite(gpu.fan_rpm)
          ? `fan ${formatRpm(gpu.fan_rpm)}`
          : null;
      lines.push({
        id: `${key}:load`,
        label,
        techLabel: technical && !multi ? 'gpu' : null,
        value: pct != null ? `${pct}%` : degrees(gpu.temperature_c),
        aside: pct != null && hasGpuTemp ? degrees(gpu.temperature_c) : null,
        kind: hasUtil ? 'trace' : 'plain',
        series: hasUtil ? key : null,
        sample: pct,
        amber,
        tech: technical
          ? joinParts([
              Number.isFinite(gpu.power_w) ? `${Math.round(gpu.power_w)} W` : null,
              fan,
            ]) || null
          : null,
        aria: joinParts([
          label,
          pct != null ? `${pct} percent` : null,
          hasGpuTemp ? `${Math.round(gpu.temperature_c)} degrees` : null,
        ]),
        strip: amber ? `${label} running hot` : null,
      });
    }
    if (gpuHasMemory(gpu)) {
      const used = Math.max(0, gpu.memory_used);
      const memLabel = multi ? `${name} memory` : 'Graphics memory';
      if (gpu.memory_shared === true) {
        lines.push({
          id: `${key}:memory`,
          label: memLabel,
          techLabel: technical ? 'vram' : null,
          value: formatBytesInGb(used),
          aside: 'shared',
          kind: 'plain',
          amber: false,
          tech: null,
          aria: `${memLabel}, ${formatBytesInGb(used)} in use, shared with the system`,
          strip: null,
        });
      } else {
        const pct = clampPct((used / gpu.memory_total) * 100);
        lines.push({
          id: `${key}:memory`,
          label: memLabel,
          techLabel: technical ? 'vram' : null,
          value: formatUsedOfTotal(used, gpu.memory_total),
          kind: 'bar',
          pct,
          amber: false,
          tech: null,
          aria: `${memLabel}, ${pct} percent used`,
          strip: null,
        });
      }
    }
    if (lines.length > 0) blocks.push({ id: key, lines });
  });

  // Storage: one row per real disk, system disk first, then the fullest; at most three.
  const disks = storageDisks(sysInfo.disks);
  if (disks.length > 0) {
    const sole = disks.length === 1;
    const lines = disks.slice(0, MAX_STORAGE_ROWS).map((disk, idx) => {
      const amber = isStorageAlmostFull(disk);
      const label = diskLabel(disk, sole);
      const name = diskDisplayName(disk.mount);
      const pct = diskUsagePct(disk);
      const free = `${formatBytes(Math.max(0, disk.available))} free`;
      return {
        id: `disk:${disk.mount}`,
        label,
        techLabel: null,
        value: free,
        kind: 'bar',
        pct,
        amber,
        look: isStorageWatched(disk),
        tech: technical ? joinParts([disk.mount, disk.fs || null]) : null,
        aria: `${label}, ${free}, ${pct} percent used`,
        strip: amber ? (name && !sole ? `Storage almost full on ${name}` : 'Storage almost full') : null,
        index: idx,
      };
    });
    const more = disks.length - MAX_STORAGE_ROWS;
    if (more > 0) {
      lines.push({
        id: 'disk:more',
        label: `${more} more ${more === 1 ? 'disk' : 'disks'}`,
        value: '',
        kind: 'link',
        opens: 'disks',
        amber: false,
        tech: null,
        aria: null,
        strip: null,
      });
    }
    blocks.push({ id: 'storage', lines });
  }

  // Fans: the fastest; several are counted. Zero rpm is a real reading.
  const fans = Array.isArray(sysInfo.sensors?.fans)
    ? sysInfo.sensors.fans.filter((f) => f && Number.isFinite(f.rpm) && f.rpm >= 0)
    : [];
  if (fans.length > 0) {
    const fastest = Math.max(...fans.map((f) => f.rpm));
    const speed = fastest > 0 ? formatRpm(fastest) : 'stopped';
    const value = fans.length > 1 ? `${fans.length} fans, ${fastest > 0 ? `up to ${speed}` : speed}` : speed;
    blocks.push({
      id: 'fans',
      lines: [
        {
          id: 'fans',
          label: 'Fans',
          techLabel: null,
          value,
          kind: 'plain',
          amber: false,
          tech:
            technical && fans.length > 1
              ? fans.map((f) => `${f.label || f.chip} ${formatRpm(f.rpm)}`).join(', ')
              : technical
                ? fans[0].label || fans[0].chip || null
                : null,
          aria:
            fastest > 0
              ? `${fans.length > 1 ? `${fans.length} fans, up to` : 'Fan,'} ${Math.round(fastest)} revolutions per minute`
              : fans.length > 1
                ? `${fans.length} fans, stopped`
                : 'Fan, stopped',
          strip: null,
        },
      ],
    });
  }

  // Battery.
  if (sysInfo.battery && Number.isFinite(sysInfo.battery.percent)) {
    const pct = clampPct(sysInfo.battery.percent);
    const amber = isBatteryAmber(sysInfo.battery);
    const note = formatBatteryNote(sysInfo.battery);
    blocks.push({
      id: 'battery',
      lines: [
        {
          id: 'battery',
          label: 'Battery',
          techLabel: null,
          value: `${pct}%`,
          note,
          kind: 'bar',
          pct,
          amber,
          tech: null,
          aria: joinParts([`Battery, ${pct} percent`, note]),
          strip: amber ? 'Battery low' : null,
        },
      ],
    });
  }

  return blocks;
}

/** Amber phrases in screen order, for the attention strip. */
export function attentionItems(blocks) {
  const out = [];
  for (const block of blocks || []) {
    for (const line of block.lines || []) {
      if (line.amber && line.strip) out.push({ id: line.id, text: line.strip });
    }
  }
  return out;
}

export function formatAttentionStrip(items) {
  if (!Array.isArray(items) || items.length === 0) return null;
  if (items.length === 1) return items[0].text;
  const hot = items.filter((i) => i.text.endsWith(' running hot')).map((i) => i.text.slice(0, -' running hot'.length));
  if (items.length === 2 && hot.length === 2) return `${hot[0]} and ${hot[1].replace(/^Graphics/, 'graphics')} running hot`;
  return `${items[0].text} and ${items.length - 1} more`;
}

/** Every disk for the "more disks" sheet, in the same order and words as the rows. */
export function allDiskRows(sysInfo, { technical = false } = {}) {
  const disks = storageDisks(sysInfo?.disks);
  const sole = disks.length === 1;
  return disks.map((disk) => ({
    id: `disk:${disk.mount}`,
    label: diskLabel(disk, sole),
    value: `${formatBytes(Math.max(0, disk.available))} free of ${formatBytes(disk.total)}`,
    pct: diskUsagePct(disk),
    amber: isStorageAlmostFull(disk),
    look: isStorageWatched(disk),
    tech: technical ? joinParts([disk.mount, disk.fs || null]) : null,
  }));
}

// ── What the machine does not report ──────────────────────────────────────────────────────────

const UNREPORTED_PART_SECTION = {
  'cpu.temperature': 'cpu',
  'gpu.load': 'gpus',
  'gpu.memory': 'gpus',
  'gpu.temperature': 'gpus',
  fans: 'sensors',
  disks: 'disks',
};

const UNREPORTED_PART_WORDS = {
  'cpu.temperature': 'processor temperature',
  'gpu.load': 'graphics load',
  'gpu.memory': 'graphics memory',
  'gpu.temperature': 'graphics temperature',
  fans: 'fan speed',
  disks: 'storage',
};

/** Reasons that pass: a probe that was slow, or already answering another call. */
export const TRANSIENT_REASONS = new Set(['timed_out', 'busy']);

/**
 * Counts, per part, how many ticks in a row reported `timed_out` or `busy`. A part whose section
 * was not asked for keeps its count; an asked section without either resets it.
 */
export function nextTimedOutStreaks(prev, unreported, askedParts = null) {
  const next = new Map(prev instanceof Map ? prev : []);
  const asked = askedParts ? new Set(askedParts) : null;
  const timedOut = new Set(
    (Array.isArray(unreported) ? unreported : [])
      .filter((u) => u && TRANSIENT_REASONS.has(u.reason))
      .map((u) => u.part),
  );
  for (const part of Object.keys(UNREPORTED_PART_SECTION)) {
    const section = UNREPORTED_PART_SECTION[part];
    if (asked && !asked.has(section)) continue;
    next.set(part, timedOut.has(part) ? (next.get(part) || 0) + 1 : 0);
  }
  return next;
}

function notExposedSentence(osFamily) {
  const name = osFamily ? osLabel(osFamily) : 'The system';
  return `${name} does not share this with apps like Legion.`;
}

/**
 * One item per part the machine says it cannot report, in the node's order, with the sentence
 * that explains why. `timed_out` and `busy` count only once they happened on three ticks in a row.
 */
export function describeUnreported(sysInfo, { machine = 'This machine', timedOutStreaks = null } = {}) {
  const list = Array.isArray(sysInfo?.unreported) ? sysInfo.unreported : [];
  const osFamily = sysInfo?.os?.family || null;
  const gpus = Array.isArray(sysInfo?.gpus) ? sysInfo.gpus : [];
  const hasGpuFan = gpus.some((g) => Number.isFinite(g?.fan_pct) || Number.isFinite(g?.fan_rpm));
  const hasNvidia = gpus.some((g) => String(g?.vendor || '').toLowerCase() === 'nvidia');
  const seen = new Set();
  const items = [];
  for (const entry of list) {
    if (!entry || typeof entry.part !== 'string' || !UNREPORTED_PART_WORDS[entry.part]) continue;
    if (seen.has(entry.part)) continue;
    if (TRANSIENT_REASONS.has(entry.reason)) {
      const streak = timedOutStreaks instanceof Map ? timedOutStreaks.get(entry.part) || 0 : 0;
      if (streak < TIMED_OUT_STREAK) continue;
    }
    let sentence;
    let tech = null;
    switch (entry.reason) {
      case 'not_exposed':
        sentence = notExposedSentence(osFamily);
        break;
      case 'no_sensor':
        sentence = `${shortName(machine)} has no sensor for this that Legion can read.`;
        break;
      case 'needs_vendor_tool':
        sentence = `Install the graphics driver's tools on ${shortName(machine)} to see this.`;
        tech = hasNvidia ? 'nvidia-smi was not found.' : null;
        break;
      case 'asleep':
        sentence = 'The graphics card is asleep to save power. Legion does not wake it just to look.';
        break;
      case 'not_permitted':
        sentence = `The account Legion uses on ${shortName(machine)} is not allowed to read this.`;
        break;
      case 'timed_out':
        sentence = 'This took too long to answer.';
        break;
      case 'busy':
        sentence = 'Another request was reading this each time Legion asked.';
        break;
      default:
        continue;
    }
    seen.add(entry.part);
    const words =
      entry.part === 'fans' && hasGpuFan ? 'mainboard fans' : UNREPORTED_PART_WORDS[entry.part];
    items.push({
      part: entry.part,
      reason: entry.reason,
      words,
      title: words.charAt(0).toUpperCase() + words.slice(1),
      sentence,
      tech,
    });
  }
  return items;
}

/** "Fan speed, processor temperature" and "and 2 more" past three, for the row Not reported. */
export function formatNotReportedLine(items) {
  if (!Array.isArray(items) || items.length === 0) return null;
  const shown = items.slice(0, NOT_REPORTED_LINE_ITEMS).map((i) => i.words).join(', ');
  const rest = items.length - NOT_REPORTED_LINE_ITEMS;
  return `${shown.charAt(0).toUpperCase()}${shown.slice(1)}${rest > 0 ? ` and ${rest} more` : ''}`;
}

// ── Merging a partial reply ───────────────────────────────────────────────────────────────────

const PART_KEYS = {
  os: ['os', 'hostname'],
  cpu: ['cpu'],
  memory: ['memory'],
  disks: ['disks'],
  gpus: ['gpus'],
  sensors: ['sensors'],
  battery: ['battery'],
};

/**
 * Parts the reply left out for a moment (`busy` or `timed_out`, fewer than three ticks in a row).
 * Their last values stay on screen instead of the row blinking out for one tick.
 */
export function transientParts(unreported, streaks) {
  const out = new Set();
  for (const u of Array.isArray(unreported) ? unreported : []) {
    if (!u || !TRANSIENT_REASONS.has(u.reason)) continue;
    const streak = streaks instanceof Map ? streaks.get(u.part) || 0 : 0;
    if (streak < TIMED_OUT_STREAK) out.add(u.part);
  }
  return out;
}

function gpuIdentity(gpu, idx) {
  return gpu?.id || gpu?.name || `#${idx}`;
}

function carryTransient(merged, prev, carry) {
  if (!(carry instanceof Set) || carry.size === 0 || !prev) return merged;
  const out = { ...merged };
  if (
    carry.has('cpu.temperature') &&
    out.cpu &&
    !Number.isFinite(out.cpu.temperature_c) &&
    Number.isFinite(prev.cpu?.temperature_c)
  ) {
    out.cpu = { ...out.cpu, temperature_c: prev.cpu.temperature_c };
  }
  if ([...carry].some((p) => p.startsWith('gpu.')) && Array.isArray(prev.gpus) && prev.gpus.length > 0) {
    const now = Array.isArray(out.gpus) ? out.gpus : [];
    const fresh = new Map(now.map((g, i) => [gpuIdentity(g, i), g]));
    if (prev.gpus.some((g, i) => !fresh.has(gpuIdentity(g, i)))) {
      // Each card keeps its place, so one carried over for a tick never jumps below the others.
      const kept = prev.gpus.map((g, i) => {
        const id = gpuIdentity(g, i);
        const card = fresh.get(id) ?? g;
        fresh.delete(id);
        return card;
      });
      out.gpus = [...kept, ...fresh.values()];
    }
  }
  if (carry.has('fans') && prev.sensors && !(out.sensors?.fans?.length > 0)) {
    out.sensors = { ...(out.sensors || {}), fans: prev.sensors.fans || [] };
    if (!out.sensors.temperatures && prev.sensors.temperatures) out.sensors.temperatures = prev.sensors.temperatures;
  }
  if (carry.has('disks') && Array.isArray(prev.disks) && prev.disks.length > 0) {
    const now = Array.isArray(out.disks) ? out.disks : [];
    const have = new Set(now.map((d) => d?.mount));
    const missing = prev.disks.filter((d) => !have.has(d?.mount));
    if (missing.length > 0) out.disks = [...now, ...missing];
  }
  // A lasting reason ("no sensor") stays while its part is only busy for a moment, so the
  // not-reported line does not blink out for a tick.
  if (Array.isArray(out.unreported) && Array.isArray(prev.unreported)) {
    const lasting = new Map(
      prev.unreported.filter((u) => u && !TRANSIENT_REASONS.has(u.reason)).map((u) => [u.part, u]),
    );
    out.unreported = out.unreported.map((u) =>
      u && carry.has(u.part) && TRANSIENT_REASONS.has(u.reason) && lasting.has(u.part) ? lasting.get(u.part) : u,
    );
  }
  return out;
}

/**
 * Folds a `sys.info` reply into what the screen already has. With `askedParts`, only those
 * sections are replaced (and cleared when the reply leaves them out); the rest stay from the
 * last full reply. Without, the reply replaces everything. `carry` names parts the reply missed
 * for a moment (see transientParts); those keep their last values.
 */
export function mergeSysInfo(prev, next, askedParts = null, { carry = null } = {}) {
  if (!next || typeof next !== 'object') return prev || null;
  if (!prev || typeof prev !== 'object') return next;
  if (!askedParts) return carryTransient(next, prev, carry);
  const merged = { ...prev };
  for (const part of askedParts) {
    for (const key of PART_KEYS[part] || []) {
      if (Object.prototype.hasOwnProperty.call(next, key)) merged[key] = next[key];
      else delete merged[key];
    }
  }
  for (const key of ['node', 'uptime_s', 'boot_id']) {
    if (Object.prototype.hasOwnProperty.call(next, key)) merged[key] = next[key];
  }
  if (Array.isArray(next.unreported)) merged.unreported = next.unreported;
  else delete merged.unreported;
  return carryTransient(merged, prev, carry);
}

// ── Pending power action ──────────────────────────────────────────────────────────────────────

const PENDING_WORDS = {
  restart: 'Restarting',
  shutdown: 'Shutting down',
  sleep: 'Going to sleep',
};

/** "Restarting in 4 min" from `power.status.pending`, or null. */
export function formatPendingPower(pending, { fetchedAt = Date.now(), nowMs = Date.now() } = {}) {
  if (!pending || typeof pending !== 'object') return null;
  const lead = PENDING_WORDS[pending.action];
  if (!lead) return null;
  let dueAt = null;
  const since = typeof pending.since === 'string' ? Date.parse(pending.since) : NaN;
  if (Number.isFinite(since) && Number.isFinite(pending.delay_s)) {
    dueAt = since + pending.delay_s * 1000;
  } else if (Number.isFinite(pending.in_s)) {
    dueAt = fetchedAt + pending.in_s * 1000;
  }
  if (dueAt === null) return `${lead} soon`;
  const leftS = Math.round((dueAt - nowMs) / 1000);
  if (leftS <= 0) return `${lead} now`;
  if (leftS < 60) return `${lead} in ${leftS} s`;
  return `${lead} in ${Math.ceil(leftS / 60)} min`;
}

// ── Programs ──────────────────────────────────────────────────────────────────────────────────

/**
 * Earliest RFC 3339 start time across a grouped program's members, or null when unavailable.
 */
export function earliestMemberStartTime(members) {
  if (!Array.isArray(members) || members.length === 0) return null;
  let bestStr = null;
  let bestMs = Infinity;
  for (const member of members) {
    const raw = member?.start_time;
    if (!raw || typeof raw !== 'string') continue;
    const ms = Date.parse(raw);
    if (Number.isFinite(ms) && ms < bestMs) {
      bestMs = ms;
      bestStr = raw;
    }
  }
  return bestStr;
}

/** Why Legion will not stop this program, or null: `self`, `system` or `other_user`. */
export function programProtection(row) {
  if (!row || typeof row !== 'object') return null;
  if (row.protected === 'self' || row.protected === 'system' || row.protected === 'other_user') {
    return row.protected;
  }
  return row.self === true ? 'self' : null;
}

function totalGpuMemory(sysInfo) {
  return Array.isArray(sysInfo?.gpus)
    ? sysInfo.gpus.reduce(
        (sum, g) => sum + (Number.isFinite(g?.memory_total) && g.memory_total > 0 ? g.memory_total : 0),
        0,
      )
    : 0;
}

/** Adds the whole-machine shares a person is shown to one grouped `sys.procs` row. */
export function describeProgram(row, sysInfo) {
  const cores = Number.isFinite(sysInfo?.cpu?.cores) && sysInfo.cpu.cores > 0 ? sysInfo.cpu.cores : null;
  const memTotal = Number.isFinite(sysInfo?.memory?.total) && sysInfo.memory.total > 0 ? sysInfo.memory.total : 0;
  const gpuMemTotal = totalGpuMemory(sysInfo);
  const rawCpu = Number.isFinite(row.cpu_pct) ? Math.max(0, row.cpu_pct) : 0;
  const memBytes = Number.isFinite(row.memory) ? Math.max(0, row.memory) : 0;
  const gpuBytes = Number.isFinite(row.gpu_memory) ? Math.max(0, row.gpu_memory) : 0;
  return {
    ...row,
    count: Number.isFinite(row.count) && row.count > 0 ? row.count : 1,
    // A share of the whole processor needs the number of cores.
    wholeCpuPct: cores ? rawCpu / cores : null,
    memPct: memTotal > 0 ? (memBytes / memTotal) * 100 : null,
    gpuMemBytes: gpuBytes > 0 ? gpuBytes : null,
    gpuPct: gpuMemTotal > 0 ? (gpuBytes / gpuMemTotal) * 100 : gpuBytes >= PROC_MIN_GPU_BYTES ? 50 : 0,
    protection: programProtection(row),
    earliestStartTime: earliestMemberStartTime(row.members),
  };
}

/** A stable key for a grouped program across ticks. */
export function programKey(row) {
  return `${row?.name || ''}:${row?.user || ''}`;
}

/**
 * Filters grouped `sys.procs` rows to up to five programs using at least 5% of the whole
 * processor, 5% of memory, or 256 MB of graphics memory, formatting each row's largest figure in
 * plain words. `order` keeps the rows in the reply's order (a sort the node already applied).
 */
export function selectBusyPrograms(rows, sysInfo, { order = 'figure' } = {}) {
  if (!Array.isArray(rows) || rows.length === 0) return [];
  const qualified = [];
  for (const row of rows) {
    if (!row || typeof row !== 'object' || !row.name) continue;
    const prog = describeProgram(row, sysInfo);
    const gpuBytes = prog.gpuMemBytes || 0;
    const passesCpu = prog.wholeCpuPct !== null && prog.wholeCpuPct >= PROC_MIN_CPU_PCT;
    const passesMem = prog.memPct === null ? row.memory >= PROC_MIN_MEM_BYTES : prog.memPct >= PROC_MIN_MEM_PCT;
    const passesGpu = gpuBytes >= PROC_MIN_GPU_BYTES;
    if (!passesCpu && !passesMem && !passesGpu) continue;

    const candidates = [];
    if (passesCpu) {
      candidates.push({
        kind: 'cpu',
        score: prog.wholeCpuPct,
        text: `${Math.round(prog.wholeCpuPct)}% of the processor`,
      });
    }
    if (passesMem) {
      candidates.push({ kind: 'memory', score: prog.memPct ?? row.memory / PROC_MIN_MEM_BYTES, text: `${formatBytes(row.memory)} of memory` });
    }
    if (passesGpu) {
      candidates.push({ kind: 'gpu', score: prog.gpuPct, text: `${formatBytes(gpuBytes)} of graphics memory` });
    }
    candidates.sort((a, b) => b.score - a.score);
    const primary = candidates[0];
    qualified.push({
      ...prog,
      primaryKind: primary.kind,
      primaryScore: primary.score,
      primaryText: primary.text,
    });
  }
  if (order !== 'reply') qualified.sort((a, b) => b.primaryScore - a.primaryScore);
  return qualified.slice(0, MAX_USING_NOW_ROWS);
}

/** The figure a program row shows under the All programs sort. */
export function programFigure(prog, sort) {
  if (sort === 'memory') return `${formatBytes(prog.memory || 0)} of memory`;
  if (sort === 'gpu_memory') {
    return prog.gpuMemBytes ? `${formatBytes(prog.gpuMemBytes)} of graphics memory` : 'No graphics memory';
  }
  return prog.wholeCpuPct === null ? '' : `${Math.round(prog.wholeCpuPct)}% of the processor`;
}

/** Wide table cells: processor share, memory, graphics memory; null where the row has none. */
export function programCells(prog) {
  return {
    cpu: prog.wholeCpuPct === null ? null : `${Math.round(prog.wholeCpuPct)}%`,
    memory: Number.isFinite(prog.memory) ? formatBytes(prog.memory) : null,
    gpu_memory: prog.gpuMemBytes ? formatBytes(prog.gpuMemBytes) : null,
  };
}

/**
 * What a Stop acts on, taken once when the question is asked so a refresh cannot change it: the
 * program's name and size, and only the members whose start time is known, so a process id that
 * was reused for something else is never hit.
 */
export function stopSnapshot(program) {
  const members = Array.isArray(program?.members) ? program.members : [];
  const targets = members
    .filter((m) => Number.isFinite(m?.pid) && typeof m.start_time === 'string' && m.start_time)
    .map((m) => ({ pid: m.pid, start_time: m.start_time }));
  const count = Number.isFinite(program?.count) && program.count > 0 ? program.count : targets.length;
  return { name: program?.name || '', count, targets };
}

/** The confirm step's sentence and button for stopping one program or a group of them. */
export function stopConfirmText(program, machineName) {
  const name = shortName(program.name);
  const machine = shortName(machineName);
  const count = Number.isFinite(program?.count) && program.count > 1 ? program.count : 1;
  const targeted = Array.isArray(program?.targets) ? program.targets.length : count;
  if (targeted < count) {
    return {
      question: `Stop ${targeted} of the ${count} ${name} programs on ${machine}? Anything unsaved in them is lost.`,
      button: `Stop ${targeted}`,
    };
  }
  if (count > 1) {
    return {
      question: `Stop all ${count} ${name} programs on ${machine}? Anything unsaved in them is lost.`,
      button: `Stop all ${count}`,
    };
  }
  return {
    question: `Stop ${name} on ${machine}? Anything unsaved in it is lost.`,
    button: `Stop ${name}`,
  };
}

/** The sheet's sentence for a program Legion will not stop. */
export function protectionSentence(protection, { machine, user = null, osFamily = null } = {}) {
  if (protection === 'self') {
    return { title: 'Legion cannot stop this program.', detail: 'Legion is running inside it.' };
  }
  if (protection === 'system') {
    return { title: `${shortName(machine)} needs this program to run, so Legion will not stop it.`, detail: null };
  }
  if (protection === 'other_user' && osFamily === 'windows') {
    // Windows also marks a program started "as administrator" this way, even under the same account.
    return {
      title: 'This program runs as administrator or under another account, so Legion is not allowed to stop it.',
      detail: null,
    };
  }
  if (protection === 'other_user') {
    return {
      title: `This program belongs to another account${user ? ` (${shortName(user)})` : ''}, so Legion is not allowed to stop it.`,
      detail: null,
    };
  }
  return null;
}

// ── Traces ────────────────────────────────────────────────────────────────────────────────────

/**
 * In-memory sample history for the traces: per machine and series, the last two minutes, for the
 * three most recently viewed machines. Nothing is kept on disk.
 */
export function createTraceStore({
  maxMachines = TRACE_MACHINES,
  windowMs = TRACE_WINDOW_MS,
  maxPoints = TRACE_POINTS,
} = {}) {
  const byMachine = new Map(); // machine -> Map(series -> samples)

  function touch(machine) {
    if (!machine) return;
    const existing = byMachine.get(machine) || new Map();
    byMachine.delete(machine);
    byMachine.set(machine, existing);
    while (byMachine.size > maxMachines) {
      const oldest = byMachine.keys().next().value;
      byMachine.delete(oldest);
    }
  }

  function prune(samples, nowMs) {
    while (samples.length > 0 && nowMs - samples[0].t > windowMs) samples.shift();
    while (samples.length > maxPoints) samples.shift();
  }

  function push(machine, series, t, value, gapMs = TRACE_GAP_MS) {
    if (!machine || !series || !Number.isFinite(t) || !Number.isFinite(value)) return;
    if (!byMachine.has(machine)) touch(machine);
    const seriesMap = byMachine.get(machine);
    const samples = seriesMap.get(series) || [];
    const last = samples[samples.length - 1];
    if (last?.t >= t) return;
    // An open Overview asks often, but once it is closed the next answer may take as long as before.
    samples.push({ t, v: value, gapMs: last ? Math.max(gapMs, last.t + allowedGap(last) - t) : gapMs });
    prune(samples, t);
    seriesMap.set(series, samples);
  }

  function get(machine, series, nowMs = null) {
    const samples = byMachine.get(machine)?.get(series);
    if (!samples) return [];
    if (Number.isFinite(nowMs)) prune(samples, nowMs);
    return samples.slice();
  }

  return {
    touch,
    push,
    get,
    machines: () => [...byMachine.keys()],
    clear: () => byMachine.clear(),
  };
}

/**
 * Shared by the machines list and every Overview, so a machine's trace is already drawn when its
 * page opens and is still there on the way back.
 */
export const loadHistory = createTraceStore({
  maxMachines: HISTORY_MACHINES,
  windowMs: HISTORY_WINDOW_MS,
  maxPoints: HISTORY_POINTS,
});

// Each reply is one sample, however often the screen that holds it is drawn.
const sampled = new WeakSet();

/** Adds one machine's reply to the history: its processor, and every graphics card with a load. */
export function recordLoad(store, machine, sysInfo, { at = Date.now(), gapMs = TRACE_GAP_MS, seen = null } = {}) {
  if (!machine || !sysInfo || typeof sysInfo !== 'object' || sampled.has(sysInfo)) return;
  sampled.add(sysInfo);
  if (seen && typeof seen === 'object') sampled.add(seen);
  if (Number.isFinite(sysInfo.cpu?.usage_pct)) store.push(machine, 'cpu', at, sysInfo.cpu.usage_pct, gapMs);
  (Array.isArray(sysInfo.gpus) ? sysInfo.gpus : []).forEach((gpu, idx) => {
    if (Number.isFinite(gpu?.utilization_pct)) store.push(machine, gpuSeriesKey(gpu, idx), at, gpu.utilization_pct, gapMs);
  });
}

/** Adds what a fleet refresh brought. `refreshMs` is its interval; 0 is "only when you refresh". */
export function recordFleetLoad(machines, { refreshMs = 0, at = Date.now(), store = loadHistory } = {}) {
  const gapMs = refreshMs > 0 ? Math.max(TRACE_GAP_MS, refreshMs * 3) : MANUAL_GAP_MS;
  for (const m of machines || []) {
    if (m?.reachable && m.sys) recordLoad(store, m.name, m.sys, { at, gapMs });
  }
}

/**
 * How far back traces drawn side by side reach: two minutes at first, then as far as the longest
 * of them, up to ten. They share it, so the same place in two traces is the same moment.
 */
export function traceSpan(seriesList, nowMs = Date.now()) {
  let span = TRACE_WINDOW_MS;
  for (const samples of seriesList || []) {
    if (samples?.length > 0) span = Math.max(span, traceEdge(samples[samples.length - 1], nowMs) - samples[0].t);
  }
  return Math.min(HISTORY_WINDOW_MS, span);
}

/** The time at a trace's right edge: its newest sample while that is current, otherwise now. */
function traceEdge(newest, nowMs) {
  return Number.isFinite(nowMs) && !isSampleCurrent(newest, nowMs) ? nowMs : newest.t;
}

/** Whether a sample still stands for now, or its machine has gone quiet since. */
export function isSampleCurrent(sample, nowMs = Date.now()) {
  return nowMs - sample.t <= allowedGap(sample);
}

function newestSample(machine, store) {
  return store.get(machine.name, 'cpu').at(-1) || null;
}

/** When the figures shown of a machine were true. `freshAt` is a later answer only its Overview knows. */
export function machineHeardAt(machine, { freshAt = 0, store = loadHistory } = {}) {
  return Math.max(freshAt, newestSample(machine, store)?.t ?? machine.lastSeenAt ?? 0) || null;
}

/** Whether those figures no longer stand for now. One without a sample left was heard before all of them. */
export function isMachineOld(machine, nowMs = Date.now(), { store = loadHistory } = {}) {
  if (machine.unanswered) return true;
  if (!machine.reachable) return false;
  const newest = newestSample(machine, store);
  if (newest) return !isSampleCurrent(newest, nowMs);
  return Boolean(machine.lastSeenAt) && nowMs - machine.lastSeenAt > HISTORY_WINDOW_MS;
}

function allowedGap(sample) {
  return Number.isFinite(sample.gapMs) ? sample.gapMs : TRACE_GAP_MS;
}

function round2(n) {
  return Math.round(n * 100) / 100;
}

/**
 * Geometry for a trace in a `width × height` box. The newest sample sits at the right edge while
 * it is current; with `nowMs` and a sample older than its allowed gap, the edge is now and the line
 * ends where the samples did. The vertical axis is 0 to 100 percent. `gaps` are the stretches
 * nothing was seen in: before the first sample, between two that are too far apart, after the last.
 */
export function buildTraceGeometry(
  samples,
  { width = 100, height = 28, inset = 2, windowMs = TRACE_WINDOW_MS, stepMs = OVERVIEW_POLL_MS, nowMs = null } = {},
) {
  const list = Array.isArray(samples) ? samples.filter((s) => Number.isFinite(s?.t) && Number.isFinite(s?.v)) : [];
  const yOf = (v) => round2(inset + (1 - Math.max(0, Math.min(100, v)) / 100) * (height - inset * 2));
  if (list.length === 0) return { lines: [], areas: [], gaps: [[0, width]], dotX: null, dotY: null };
  const newest = list[list.length - 1];
  const edge = traceEdge(newest, nowMs);
  const xOf = (t) => round2(Math.max(0, width * (1 - (edge - t) / windowMs)));
  const step = (width * stepMs) / windowMs;

  const segments = [];
  let current = [list[0]];
  for (let i = 1; i < list.length; i += 1) {
    const s = list[i];
    if (s.t - list[i - 1].t > allowedGap(s)) {
      segments.push(current);
      current = [s];
    } else {
      current.push(s);
    }
  }
  segments.push(current);

  const lines = [];
  const areas = [];
  const gaps = [];
  let drawnTo = 0;
  for (const seg of segments) {
    const end = xOf(seg[seg.length - 1].t);
    // A stretch shorter than one refresh starts with a level stroke, so a trace that has only just
    // begun never shows as a dot on its own.
    const first = xOf(seg[0].t);
    const start = Math.min(first, round2(Math.max(0, end - step)));
    if (start > drawnTo) gaps.push([drawnTo, start]);
    drawnTo = end;
    const pts = seg.map((s) => `${xOf(s.t)},${yOf(s.v)}`);
    if (start < first) pts.unshift(`${start},${yOf(seg[0].v)}`);
    lines.push(`M${pts.join('L')}`);
    // Two points make a sliver, not an area: the fill waits for a third.
    if (seg.length < 3) continue;
    areas.push(`M${start},${height}L${pts.join('L')}L${end},${height}Z`);
  }
  if (drawnTo < width) gaps.push([drawnTo, width]);
  return { lines, areas, gaps, dotX: xOf(newest.t), dotY: yOf(newest.v) };
}

// ── Polling ───────────────────────────────────────────────────────────────────────────────────

/**
 * What one tick asks. Every tick: `sys.info` with the moving parts and the program list. Every
 * second tick: running jobs. Every twelfth tick, and on open, pull-to-refresh and after a stop:
 * everything, including disks, os and the power state.
 */
export function overviewTickPlan(tickIndex, { full = false } = {}) {
  const everything = full || tickIndex % FULL_TICK_EVERY === 0;
  return {
    tick: tickIndex,
    full: everything,
    infoParts: everything ? null : TICK_PARTS,
    procs: true,
    jobs: everything || tickIndex % JOBS_TICK_EVERY === 0,
    power: everything,
  };
}

/** Live while someone touched the app in the last 3 minutes, relaxed until 15, then paused. */
export function attentionMode(nowMs, lastInputAt) {
  const idle = nowMs - (Number.isFinite(lastInputAt) ? lastInputAt : -Infinity);
  if (idle < ATTENTION_LIVE_MS) return 'live';
  if (idle < ATTENTION_PAUSE_MS) return 'relaxed';
  return 'paused';
}

export function backoffDelay(failures) {
  if (!Number.isFinite(failures) || failures <= 0) return 0;
  return OVERVIEW_BACKOFF_MS[Math.min(failures, OVERVIEW_BACKOFF_MS.length) - 1];
}

function defaultClock() {
  return {
    now: () => Date.now(),
    setTimeout: (fn, ms) => setTimeout(fn, ms),
    clearTimeout: (id) => clearTimeout(id),
  };
}

/**
 * The Overview's poller. One tick at a time, never overlapping; nothing while hidden; a schedule
 * that follows attention (5 s live, 30 s relaxed, paused after 15 minutes without input) and
 * backs off after failures (5, 10, 20, then 30 s). Values count as stale after three intervals
 * without a fresh answer. Every timer comes from the injected clock, so tests are deterministic.
 *
 * `fetchTick(plan, {signal})` resolves to true (or `{ok: true}`) for a fresh answer.
 *
 * Coming back from a pause, or after being hidden long enough for the values to be old, the
 * poller is "catching up" (`onCatchUpChange(true)`): one full tick runs at once, the values stay
 * dimmed, and only its answer decides between fresh and stale. Nothing counts as fresh before then.
 */
export function createOverviewPoller({
  fetchTick,
  onStaleChange,
  onModeChange,
  onCatchUpChange,
  onRepeatedFailure,
  isVisible = () => (typeof document === 'undefined' ? true : document.visibilityState === 'visible'),
  lastInputAt = null,
  clock = defaultClock(),
  pollMs = OVERVIEW_POLL_MS,
  relaxedMs = OVERVIEW_RELAXED_MS,
  staleMs = OVERVIEW_STALE_MS,
}) {
  const c = { ...defaultClock(), ...clock };
  let active = false;
  let inFlight = false;
  let controller = null;
  let tickTimer = null;
  let staleTimer = null;
  let generation = 0;
  let tickIndex = 0;
  let failures = 0;
  let lastFreshAt = c.now();
  let lastTickAt = -Infinity;
  let attentionAt = c.now();
  let stale = false;
  let mode = 'live';
  let queued = null; // null | 'tick' | 'full': asked for while a tick was out
  let catchingUp = false;
  let hiddenAt = null;
  const fullEveryMs = pollMs * FULL_TICK_EVERY;

  function inputAt() {
    const fromTracker = typeof lastInputAt === 'function' ? lastInputAt() : -Infinity;
    return Math.max(Number.isFinite(fromTracker) ? fromTracker : -Infinity, attentionAt);
  }

  function currentMode() {
    return attentionMode(c.now(), inputAt());
  }

  function setMode(next) {
    if (mode === next) return;
    mode = next;
    clearStaleTimer(); // Live and relaxed wait differently long.
    if (typeof onModeChange === 'function') onModeChange(mode);
  }

  function setStale(next) {
    if (stale === next) return;
    stale = next;
    if (typeof onStaleChange === 'function') onStaleChange(stale);
  }

  function setCatchingUp(next) {
    if (catchingUp === next) return;
    catchingUp = next;
    if (typeof onCatchUpChange === 'function') onCatchUpChange(catchingUp);
  }

  function staleLimit() {
    return mode === 'relaxed' ? relaxedMs * 3 : staleMs;
  }

  function checkStale() {
    if (!active || !isVisible() || mode === 'paused') return;
    // While the catch-up tick is out, its answer decides; old values are not "not answering" yet.
    if (catchingUp && inFlight) return;
    setStale(c.now() - lastFreshAt > staleLimit());
  }

  function noteHidden() {
    if (hiddenAt === null) hiddenAt = c.now();
  }

  function clearTick() {
    if (tickTimer !== null) {
      c.clearTimeout(tickTimer);
      tickTimer = null;
    }
  }

  function clearStaleTimer() {
    if (staleTimer !== null) {
      c.clearTimeout(staleTimer);
      staleTimer = null;
    }
  }

  function stopTimers() {
    clearTick();
    clearStaleTimer();
  }

  function abortInFlight() {
    if (controller) {
      try {
        controller.abort();
      } catch {
        // Nothing to abort.
      }
      controller = null;
    }
    if (inFlight) {
      inFlight = false;
      generation += 1;
    }
  }

  /** One timer for the moment the values turn old, instead of looking every second. */
  function ensureStaleTimer() {
    if (staleTimer !== null || stale) return;
    const left = lastFreshAt + staleLimit() - c.now();
    staleTimer = c.setTimeout(() => {
      staleTimer = null;
      if (!isVisible()) {
        noteHidden();
        stopTimers();
        abortInFlight();
        return;
      }
      checkStale();
      ensureStaleTimer();
    }, Math.max(left + 1, 1000));
  }

  function schedule() {
    clearTick();
    if (!active || !isVisible()) return;
    const nextMode = currentMode();
    setMode(nextMode);
    if (nextMode === 'paused') {
      clearStaleTimer();
      setStale(false);
      return;
    }
    ensureStaleTimer();
    if (inFlight) return;
    const base = nextMode === 'relaxed' ? relaxedMs : pollMs;
    const wait = Math.max(base, backoffDelay(failures));
    const delay = Math.max(0, lastTickAt + wait - c.now());
    tickTimer = c.setTimeout(() => {
      tickTimer = null;
      if (!active) return;
      if (!isVisible()) {
        noteHidden();
        stopTimers();
        return;
      }
      if (currentMode() === 'paused') {
        schedule();
        return;
      }
      runTick();
    }, delay);
  }

  async function runTick({ full = false } = {}) {
    if (!active || !isVisible()) return false;
    if (inFlight) {
      queued = full || queued === 'full' ? 'full' : 'tick';
      return false;
    }
    clearTick();
    inFlight = true;
    if (mode !== 'paused') ensureStaleTimer();
    const gen = generation;
    const plan = overviewTickPlan(tickIndex, { full });
    tickIndex += 1;
    lastTickAt = c.now();
    controller = typeof AbortController === 'function' ? new AbortController() : null;
    let ok = false;
    try {
      const out = await fetchTick(plan, { signal: controller ? controller.signal : undefined });
      ok = out === true || (out && typeof out === 'object' && out.ok === true);
    } catch {
      ok = false;
    }
    if (!active || gen !== generation) return false;
    inFlight = false;
    controller = null;
    if (ok) {
      failures = 0;
      lastFreshAt = c.now();
      setStale(false);
      setCatchingUp(false);
    } else {
      failures += 1;
      setCatchingUp(false);
      checkStale();
      if (failures === FAILURES_BEFORE_RECHECK && typeof onRepeatedFailure === 'function') {
        onRepeatedFailure();
      }
    }
    if (queued) {
      const again = queued;
      queued = null;
      return runTick({ full: again === 'full' });
    }
    schedule();
    return ok;
  }

  function start({ immediate = true } = {}) {
    if (active) return;
    active = true;
    generation += 1;
    attentionAt = c.now();
    lastFreshAt = c.now();
    setStale(false);
    setMode('live');
    if (!isVisible()) return;
    if (immediate) runTick({ full: true });
    else schedule();
  }

  function stop() {
    active = false;
    abortInFlight();
    generation += 1;
    inFlight = false;
    queued = null;
    stopTimers();
    setCatchingUp(false);
  }

  /** Someone used the app: leave relaxed or paused at once. */
  function noteInput() {
    if (!active) return;
    attentionAt = c.now();
    if (mode === 'live') return;
    const wasPaused = mode === 'paused';
    setMode('live');
    if (!isVisible()) return;
    if (wasPaused) {
      // The values are minutes old: keep them dimmed and ask for everything once.
      setCatchingUp(true);
      runTick({ full: true });
      return;
    }
    schedule();
  }

  function onVisibilityChange() {
    if (!active) return;
    if (!isVisible()) {
      noteHidden();
      stopTimers();
      abortInFlight();
      return;
    }
    const away = hiddenAt === null ? 0 : c.now() - hiddenAt;
    hiddenAt = null;
    if (tickTimer !== null || inFlight) return;
    // Coming back counts as attention: run one tick now, then resume the schedule. After a long
    // time away it asks for everything, and old values wait for that answer, dimmed.
    attentionAt = c.now();
    setMode('live');
    if (c.now() - lastFreshAt > staleLimit()) setCatchingUp(true);
    runTick({ full: away >= fullEveryMs });
  }

  return {
    start,
    stop,
    currentMode,
    refreshNow: ({ full = true } = {}) => runTick({ full }),
    noteInput,
    onVisibilityChange,
    getState() {
      return {
        active,
        inFlight,
        stale,
        mode,
        failures,
        tickIndex,
        lastFreshAt,
        catchingUp,
        timersRunning: tickTimer !== null || staleTimer !== null,
      };
    },
  };
}
