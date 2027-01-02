// Plain-language formatting for activity rows, machine status phrases, and role summaries.

import { plainErrorMessage } from './errors.js';
import {
  busyReasonLabel,
  clampPct,
  formatBytePair,
  formatBytes,
  formatDuration,
  formatRelativeTime,
  joinNames,
  shortName,
} from './format.js';

const SHELL_WORDS = new Set(['for', 'while', 'until', 'if', 'case', 'function', 'exec', 'set', 'export', 'cd']);

const POWER_TITLES = {
  'power.restart': 'Restart',
  'power.shutdown': 'Shut down',
  'power.sleep': 'Sleep',
  'power.wake': 'Wake',
  'power.switch': 'Switch system',
  'power.cancel': 'Cancel power action',
  restart: 'Restart',
  shutdown: 'Shut down',
  sleep: 'Sleep',
  wake: 'Wake',
};

function capitalize(word) {
  const s = String(word || '').trim();
  if (!s) return '';
  return s.charAt(0).toUpperCase() + s.slice(1);
}

/** `text` on one line, cut in the middle past `max`: what tells two commands apart is often at the end. */
export function shortLine(text, max) {
  const chars = Array.from(String(text || '').trim().replace(/\s+/g, ' '));
  if (chars.length <= max) return chars.join('');
  const end = Math.floor(max / 3);
  return `${chars.slice(0, max - end - 1).join('').trimEnd()}…${chars.slice(-end).join('').trimStart()}`;
}

// A program, with its folder or without, as a word that reads the same in every shell.
const PROGRAM = /(?!-)(?:[\p{L}\p{N}_.~+-]*\/)*([A-Za-z][\w.+-]*)(?=[ \t\r\n]|$)/u;
const IS_PROGRAM = new RegExp(`^${PROGRAM.source}`, 'u');
// In front of it may stand settings whose value is plainly one word, and sudo.
const STARTS_PROGRAM = new RegExp(
  `^[ \\t\\r\\n]*(?:[A-Za-z_]\\w*=[\\w.,:/@%+=~-]+[ \\t]+)*(?:sudo[ \\t]+)?${PROGRAM.source}`,
  'u',
);

/**
 * The program a command line starts. Anything else on the line can hold a password, so it is left to
 * Technical details, and so is a line that does not plainly begin with a program.
 */
function programName(command) {
  const name = STARTS_PROGRAM.exec(command)?.[1] || '';
  return SHELL_WORDS.has(name) ? '' : name;
}

/**
 * Whether a job may have its name from its machine, which takes the end of the command's first word.
 * Where that word is no program, it can be a piece of a value.
 */
function isMadeUp(name, command) {
  if (/\s/.test(name)) return false;
  // The machine does not split at U+FEFF, but at U+0085.
  const first = command.trim().split(/(?:[^\S\ufeff]|\x85)+/)[0];
  if (!first) return !/^[\w.+-]+$/.test(name);
  const program = IS_PROGRAM.exec(first)?.[1];
  if (program) return name === program;
  if (first.endsWith('…')) return true;
  const end = (word) => word.replace(/[\s/\\.]+$/, '');
  return name.endsWith('…') ? first.includes(name.slice(0, -1)) : end(first).endsWith(end(name));
}

/** What a job is called: the name it was given, or else the program it runs. */
export function friendlyJobName(job) {
  if (!job || typeof job !== 'object') return 'Command';

  if (job.kind === 'transfer' && typeof job.title === 'string' && job.title.trim()) {
    return job.title.trim();
  }

  if (job.project && job.task) {
    return `${capitalize(job.task)} for ${job.project}`;
  }

  const toolKey = String(job.tool || job.action || '').toLowerCase();
  if (POWER_TITLES[toolKey]) {
    return POWER_TITLES[toolKey];
  }

  const rawName = typeof job.name === 'string' ? job.name.trim() : '';
  const command = typeof job.command === 'string' ? job.command : '';
  if (rawName) {
    // Project tasks named like "proj:website:tests" -> "Tests for website"
    const projMatch = rawName.match(/^proj:([^:]+):(.+)$/i);
    if (projMatch) {
      return `${capitalize(projMatch[2])} for ${projMatch[1]}`;
    }
    const lower = rawName.toLowerCase();
    if (lower.startsWith('power.') && POWER_TITLES[lower]) {
      return POWER_TITLES[lower];
    }
    if (!isMadeUp(rawName, command)) return rawName;
  }

  return programName(command) || 'Command';
}

/**
 * Returns the one-word plain state or technical exit code for an activity row.
 */
export function friendlyJobState(job, technical = false) {
  const state = String(job?.state || '').toLowerCase();
  if (state === 'running' || state === 'starting') {
    return { label: 'Running', cls: 'running' };
  }
  if (state === 'unread') return { label: 'Was running, started', cls: '' };
  if (technical) {
    if (job?.exit_code != null && Number.isInteger(job.exit_code)) {
      return {
        label: `exit ${job.exit_code}`,
        cls: state === 'failed' || job.exit_code !== 0 ? 'failed' : 'done',
      };
    }
    if (state === 'succeeded') return { label: 'exit 0', cls: 'done' };
    if (state === 'failed') return { label: 'failed', cls: 'failed' };
    if (state === 'cancelled') return { label: 'cancelled', cls: '' };
    if (state === 'interrupted') return { label: 'interrupted', cls: '' };
    return { label: state || 'done', cls: 'done' };
  }

  if (state === 'succeeded') return { label: 'Finished', cls: 'done' };
  if (state === 'failed') return { label: 'Failed', cls: 'failed' };
  if (state === 'cancelled') return { label: 'Stopped', cls: '' };
  if (state === 'interrupted') return { label: 'Interrupted', cls: '' };
  return { label: 'Finished', cls: 'done' };
}

/**
 * How long something took: "took 3 s", or just the exact figure in technical mode.
 */
export function formatActivityDuration(seconds, technical = false) {
  if (!Number.isFinite(seconds) || seconds < 0) return '';
  if (technical) {
    if (seconds < 60) {
      return seconds < 10 ? `${seconds.toFixed(1)} s` : `${Math.round(seconds)} s`;
    }
    const mins = Math.floor(seconds / 60);
    const rem = Math.round(seconds % 60);
    if (mins < 60) return rem > 0 ? `${mins} min ${rem} s` : `${mins} min`;
    return formatDuration(seconds);
  }
  return seconds < 1 ? 'took under 1 s' : `took ${formatDuration(Math.round(seconds))}`;
}

export function formatFriendlyRelativeTime(value, nowMs = Date.now()) {
  if (!value) return '';
  const ts = typeof value === 'number' ? value : Date.parse(value);
  if (!Number.isFinite(ts)) return '';
  const diffSec = Math.max(0, Math.floor((nowMs - ts) / 1000));
  if (diffSec < 45) return 'just now';
  if (diffSec < 3600) {
    const mins = Math.max(1, Math.round(diffSec / 60));
    return `${mins} ${mins === 1 ? 'minute' : 'minutes'} ago`;
  }
  if (diffSec < 86400) {
    const hours = Math.round(diffSec / 3600);
    return `${hours} ${hours === 1 ? 'hour' : 'hours'} ago`;
  }
  const days = Math.round(diffSec / 86400);
  return days === 1 ? '1 day ago' : `${days} days ago`;
}

export function jobDurationSeconds(job) {
  if (typeof job?.duration_s === 'number' && Number.isFinite(job.duration_s)) {
    return job.duration_s;
  }
  if (job?.created && job?.finished) {
    const start = Date.parse(job.created);
    const end = Date.parse(job.finished);
    if (Number.isFinite(start) && Number.isFinite(end) && end >= start) {
      return (end - start) / 1000;
    }
  }
  return null;
}

/** Whether a job is still going. */
export function isActiveJob(job) {
  return job?.state === 'running' || job?.state === 'starting';
}

/**
 * The line under a past row: when, where, and how long it took when that was long enough to be news
 * (always, in technical mode). "14:05 on tower, took 2 min", or "14:05 from tower" for a transfer.
 */
export function formatPastLine(job, { includeMachine = true, technical = false } = {}) {
  const place = includeMachine && job?.machine ? `${job.kind === 'transfer' ? 'from' : 'on'} ${shortName(job.machine)}` : '';
  const dur = jobDurationSeconds(job);
  const cutShort = job?.state === 'cancelled' || job?.state === 'interrupted';
  let more = '';
  if (job?.actor && !dur) more = `by ${job.actor}`;
  else if (dur != null && !cutShort && (technical || dur >= 60)) more = formatActivityDuration(dur, technical);
  const route = technical && job?.from && job?.to ? `${job.from} -> ${job.to}` : '';
  return [[formatClock(job?.finished || job?.created), place].filter(Boolean).join(' '), more, route]
    .filter(Boolean)
    .join(', ');
}

function startOfLocalDay(ms) {
  const d = new Date(ms);
  d.setHours(0, 0, 0, 0);
  return d.getTime();
}

const DAY_MS = 86_400_000;

// Whole days between two local dates. Rounding takes up the hour a clock change adds or removes.
function daysBefore(ts, nowMs) {
  return Math.round((startOfLocalDay(nowMs) - startOfLocalDay(ts)) / DAY_MS);
}

/** The day something happened: "Today", "Yesterday", "Tuesday", "3 June", or "3 June 2024". */
export function formatDay(ts, nowMs = Date.now()) {
  const days = daysBefore(ts, nowMs);
  if (days <= 0) return 'Today';
  if (days === 1) return 'Yesterday';
  const date = new Date(ts);
  if (days < 7) return date.toLocaleDateString('en-GB', { weekday: 'long' });
  const sameYear = date.getFullYear() === new Date(nowMs).getFullYear();
  return date.toLocaleDateString('en-GB', {
    day: 'numeric',
    month: 'long',
    ...(sameYear ? {} : { year: 'numeric' }),
  });
}

/** The time of day, in the clock this device uses (14:05 or 2:05 PM), to the second where that matters. */
export function formatClock(value, seconds = false) {
  const ts = typeof value === 'number' ? value : Date.parse(value || '');
  if (!Number.isFinite(ts)) return '';
  return new Date(ts).toLocaleTimeString(undefined, { hour: 'numeric', minute: '2-digit', ...(seconds ? { second: '2-digit' } : {}) });
}

/** A moment in a sentence: "14:05", "yesterday 14:05", "Tuesday 14:05", "3 June, 14:05". */
export function formatMoment(value, nowMs = Date.now()) {
  const ts = typeof value === 'number' ? value : Date.parse(value || '');
  if (!Number.isFinite(ts)) return '';
  const clock = formatClock(ts);
  const days = daysBefore(ts, nowMs);
  if (days <= 0) return clock;
  const day = formatDay(ts, nowMs);
  if (days === 1) return `yesterday ${clock}`;
  return days < 7 ? `${day} ${clock}` : `${day}, ${clock}`;
}

const ACTIVE_TRANSFER_STATES = new Set(['running', 'queued', 'paused', 'cancelling']);

/**
 * One list out of the machines' jobs and this device's own transfers. A device transfer is wrapped
 * as `{ _transfer, state, created, finished }`, with its state in a job's words.
 */
export function combineActivity(jobs, deviceTransfers = []) {
  const out = [...(jobs || [])];
  for (const t of deviceTransfers || []) {
    const state = ACTIVE_TRANSFER_STATES.has(t.state)
      ? 'running'
      : t.state === 'done'
        ? 'succeeded'
        : t.state === 'failed'
          ? 'failed'
          : 'cancelled';
    out.push({ _transfer: t, id: t.id, state, created: t.created, finished: t.finished });
  }
  return out;
}

/**
 * Groups activity: what is running now, then one group for each day, newest first.
 */
export function groupActivity(items, nowMs = Date.now()) {
  const running = [];
  const days = new Map();

  for (const item of items || []) {
    if (isActiveJob(item)) {
      running.push(item);
      continue;
    }
    const ts = Date.parse(item.finished || item.created || '');
    const at = Number.isFinite(ts) ? Math.min(ts, nowMs) : nowMs;
    const key = startOfLocalDay(at);
    if (!days.has(key)) days.set(key, { key: String(key), label: formatDay(at, nowMs), items: [] });
    days.get(key).items.push(item);
  }

  const byRecent = (a, b) =>
    String(b.finished || b.created || '').localeCompare(String(a.finished || a.created || ''));
  // What runs keeps its place while it runs: the order is when each thing started.
  running.sort((a, b) => String(b.created || '').localeCompare(String(a.created || '')));

  const groups = [...days.values()].sort((a, b) => Number(b.key) - Number(a.key));
  for (const group of groups) group.items.sort(byRecent);
  if (running.length > 0) groups.unshift({ key: 'running', label: 'Running now', items: running });
  return groups;
}

/**
 * Plain-word status phrase for a machine card header ("Idle", "Busy, 2 things running", "Busy, agents").
 */
export function formatMachineStatusPhrase(machine, nowMs = Date.now()) {
  if (!machine) return '';
  let phrase = '';
  if (machine.unanswered) {
    phrase = 'Not reachable';
  } else if (machine.status === 'asking' || machine.asking) {
    phrase = 'Checking…';
  } else if (!machine.reachable) {
    if (machine.lastSeenAt) {
      const seen = formatRelativeTime(machine.lastSeenAt, nowMs);
      phrase = seen && seen !== 'just now' ? `Last on ${seen}` : 'Off';
    } else {
      phrase = 'Off';
    }
  } else if (machine.runningJobs > 0) {
    phrase = `Busy, ${machine.runningJobs} ${machine.runningJobs === 1 ? 'thing' : 'things'} running`;
  } else if (machine.busy && Array.isArray(machine.busyReasons) && machine.busyReasons.length > 0) {
    const labels = machine.busyReasons.map(busyReasonLabel).filter(Boolean);
    if (labels.length === 1) phrase = `Busy, ${labels[0]}`;
    else if (labels.length > 1) phrase = `Busy, ${labels[0]} +${labels.length - 1}`;
    else phrase = 'Busy';
  } else if (machine.busy) {
    phrase = 'Busy';
  } else {
    phrase = 'Idle';
  }

  if (machine.isLocalComputer && machine.name !== 'This computer') {
    return phrase ? `This computer, ${phrase.charAt(0).toLowerCase()}${phrase.slice(1)}` : 'This computer';
  }
  return phrase;
}

export function formatFriendlyUptime(seconds) {
  if (!Number.isFinite(seconds) || seconds < 0) return '';
  const total = Math.floor(seconds);
  if (total < 60) return `${total} ${total === 1 ? 'second' : 'seconds'}`;
  const days = Math.floor(total / 86400);
  const hours = Math.floor((total % 86400) / 3600);
  const mins = Math.floor((total % 3600) / 60);
  if (days >= 2) return `${days} days`;
  if (days === 1) return hours > 0 ? `1 day ${hours} ${hours === 1 ? 'hour' : 'hours'}` : '1 day';
  if (hours > 0) return `${hours} ${hours === 1 ? 'hour' : 'hours'}`;
  return `${mins} ${mins === 1 ? 'minute' : 'minutes'}`;
}

/** The machine answered, and said no: this device lost its access or was never given any. */
export function machineRefused(machine) {
  return !machine?.reachable && machine?.error?.code === 'denied';
}

/** How a machine stands: 'on', 'asking', 'silent' (not heard, and it may be on), 'refused' or 'off'. */
export function machineStanding(machine) {
  if (machine?.unanswered) return 'silent';
  if (machine?.reachable) return 'on';
  if (machine?.asking || machine?.status === 'asking') return 'asking';
  return machineRefused(machine) ? 'refused' : 'off';
}

export const STANDING_WORDS = { on: 'On', asking: 'Checking', silent: 'Not reachable', refused: 'No access', off: 'Off' };

/** Why nothing comes from these machines, a phrase for each reason: "laptop and nas are off". */
export function awayReasons(machines) {
  const phrases = { off: ['is off', 'are off'], silent: ['is not reachable', 'are not reachable'], refused: ['refused this device', 'refused this device'] };
  return Object.entries(phrases).flatMap(([standing, [one, many]]) => {
    const names = machines.filter((m) => machineStanding(m) === standing).map((m) => m.name);
    return names.length > 0 ? [`${joinNames(names)} ${names.length === 1 ? one : many}`] : [];
  });
}

/**
 * Plain subtitle for the Machines screen header ("3 are on, 1 is off").
 */
export function formatMachinesHeaderSubtitle(machines, { cachedAt = null, nowMs = Date.now() } = {}) {
  const list = Array.isArray(machines) ? machines : [];
  if (list.length === 0) return '';
  const silent = list.filter((m) => m.unanswered).length;
  const on = list.filter((m) => m.reachable && !m.unanswered).length;
  const asking = list.filter((m) => (m.status === 'asking' || m.asking) && !m.unanswered).length;
  const refused = list.filter(machineRefused).length;
  const off = list.length - on - asking - refused - silent;

  const parts = [];
  if (on > 0) parts.push(`${on} ${on === 1 ? 'is' : 'are'} on`);
  if (off > 0) parts.push(`${off} ${off === 1 ? 'is' : 'are'} off`);
  if (refused > 0) parts.push(`${refused} without access`);
  if (silent > 0) parts.push(`${silent} not reachable`);
  if (asking > 0) parts.push(on === 0 && off === 0 ? 'Checking machines…' : `checking ${asking}`);

  let text = parts.join(', ');
  if (cachedAt) {
    const asOf = formatRelativeTime(cachedAt, nowMs);
    if (asOf) text = text ? `${text}, as of ${asOf}` : `As of ${asOf}`;
  }
  return text;
}

/**
 * Plain-language summary of what a device's role allows, for Settings and Connections.
 */
export function describePlainPermissions(whoami, tools = []) {
  const allowed = Array.isArray(whoami?.tools) ? new Set(whoami.tools) : null;
  if (!allowed) {
    if (whoami?.role === 'owner') return 'May do everything';
    if (whoami?.role === 'observer') return 'Look only';
    return 'Connected';
  }
  const effectSet = new Set();
  for (const t of tools || []) {
    if (allowed.has(t.name) && t.effect) effectSet.add(t.effect);
  }
  const hasAdmin = effectSet.has('admin') || whoami?.role === 'owner';
  const hasPower = effectSet.has('power');
  const hasExec = effectSet.has('exec');
  const hasWrite = effectSet.has('write');
  const hasDestroy = effectSet.has('destroy');
  const hasRead = effectSet.has('read') || allowed.size > 0;

  if (hasAdmin && hasPower && hasExec && hasWrite) {
    return 'May do everything';
  }
  if (!hasAdmin && hasPower && hasExec && hasWrite) {
    return 'May do everything except change permissions';
  }
  if (!hasAdmin && !hasPower && !hasExec && !hasWrite && !hasDestroy && hasRead) {
    return 'Look only';
  }
  const caps = [];
  if (hasRead) caps.push('look');
  if (hasWrite) caps.push('edit files');
  if (hasExec) caps.push('run commands');
  if (hasPower) caps.push('control power');
  if (hasAdmin) caps.push('change permissions');
  if (caps.length === 0) return 'No actions allowed';
  if (caps.length === 1) return `May ${caps[0]}`;
  return `May ${caps.slice(0, -1).join(', ')} and ${caps[caps.length - 1]}`;
}

/**
 * Plain-English description of what a named role is allowed to do (for invite confirmations).
 */
export function describeRolePlain(role) {
  const lower = String(role || '').trim().toLowerCase();
  if (lower === 'owner') return 'do everything on this machine';
  if (lower === 'operator') return 'do everything except change permissions';
  if (lower === 'editor') return 'look at machines and edit files';
  if (lower === 'observer') return 'look only';
  return 'use this machine with that identity';
}

/**
 * Progress percentage (0..100) for a machine transfer job or device transfer.
 */
export function transferProgressPct(progressOrTransfer) {
  if (!progressOrTransfer || typeof progressOrTransfer !== 'object') return null;
  const done = Number(progressOrTransfer.bytes_done);
  const total = Number(progressOrTransfer.bytes_total);
  if (!Number.isFinite(done) || !Number.isFinite(total) || total <= 0) return null;
  return clampPct((done / total) * 100);
}

/**
 * Time left in a transfer, coarse enough to hold still: "25 s left", "4 min left", "1 h 20 min left".
 */
export function formatTransferEta(bytesDone, bytesTotal, rate) {
  if (!Number.isFinite(bytesDone) || !Number.isFinite(bytesTotal) || !Number.isFinite(rate) || rate <= 0) {
    return '';
  }
  const remaining = Math.max(0, bytesTotal - bytesDone);
  if (remaining <= 0) return '';
  const sec = remaining / rate;
  if (sec < 5) return 'Almost done';
  if (sec < 55) return `${Math.ceil(sec / 5) * 5} s left`;
  return `${formatDuration(Math.max(1, Math.round(sec / 60)) * 60)} left`;
}

/** How much of a transfer is through: "244 of 840 MB", or the exact bytes in technical mode. */
export function formatTransferAmount(progress, technical = false) {
  const done = progress?.bytes_done || 0;
  const total = progress?.bytes_total;
  if (!Number.isFinite(total) || total <= 0) return done > 0 ? formatBytes(done) : '';
  return technical ? `${done} of ${total} B` : formatBytePair(done, total);
}

/** "2 of 6 files" for a transfer of more than one file. */
export function formatTransferFiles(progress) {
  const total = progress?.files_total;
  if (!Number.isFinite(total) || total <= 1) return '';
  return `${progress.files_done || 0} of ${total} files`;
}

/**
 * Plain title for a device-side transfer ("Downloading Beach.mp4", "Downloaded Tickets.pdf",
 * "Uploading Photo.jpg to tower"). One that stopped is named for what it was meant to do.
 */
export function formatDeviceTransferTitle(transfer, technical = false) {
  if (!transfer) return 'Transfer';
  const name = transfer.name || 'file';
  const isUp = transfer.direction === 'upload';
  if (technical) {
    return isUp ? `upload ${name} -> ${transfer.machine}:${transfer.path}` : `download ${transfer.machine}:${transfer.path}`;
  }
  const where = isUp && transfer.machine ? ` to ${transfer.machine}` : '';
  switch (transfer.state) {
    case 'done':
      return `${isUp ? 'Uploaded' : 'Downloaded'} ${name}${where}`;
    case 'running':
    case 'queued':
    case 'paused':
      return `${isUp ? 'Uploading' : 'Downloading'} ${name}${where}`;
    default:
      return `${isUp ? 'Upload' : 'Download'} ${name}${where}`;
  }
}

/** Why a device-side transfer stopped, in a sentence, or an empty string where nothing went wrong. */
export function deviceTransferProblem(transfer, { deviceNoun = 'phone', technical = false } = {}) {
  const st = transfer?.state;
  if (st !== 'failed' && st !== 'cancelling') return '';
  let fallback = 'It stopped before it was done.';
  // Of an upload, what has arrived stays.
  if (st === 'cancelling') fallback = transfer.direction === 'upload' ? '' : 'Removing what was copied.';
  const { error } = transfer;
  if (!error) return fallback;
  const named =
    typeof error === 'object' ? { ...error, machine: error.machine || transfer.machine || null } : error;
  const said = plainErrorMessage(named, fallback, { technical, deviceNoun });
  // The row names its machine already, and a file of this device may be what it is about.
  const prefix = `${transfer.machine}: `;
  return said.startsWith(prefix) ? said.slice(prefix.length) : said;
}

/** The line under a past device-side transfer: "14:16 from tower, 310 KB", "14:16, 18 of 40 sent". */
export function formatPastTransferLine(transfer, technical = false) {
  const place = transfer?.direction !== 'upload' && transfer?.machine ? `from ${shortName(transfer.machine)}` : '';
  const when = [formatClock(transfer?.finished || transfer?.created), place].filter(Boolean).join(' ');
  if (transfer?.state !== 'done') {
    const { unsent, unsure } = transfer || {};
    if (unsent) return `${when}, ${unsure ? 'at least ' : ''}${unsent.total - unsent.count} of ${unsent.total} sent`;
    return unsure ? `${when}, may have arrived` : when;
  }
  const size = transfer.bytes_total;
  return [
    when,
    technical ? transfer.localPath : '',
    size ? (technical ? `${size} B` : formatBytes(size)) : '',
    technical && transfer.hash ? transfer.hash.slice(0, 22) : '',
  ]
    .filter(Boolean)
    .join(', ');
}

/**
 * The word at the end of a device-side transfer's row, or an empty label where nothing is left to
 * say: time left while it runs, and nothing once it is simply finished.
 */
export function friendlyDeviceTransferState(transfer, technical = false) {
  const st = transfer?.state || '';
  if (transfer?.waiting && transfer.machine) return { label: `Waiting for ${shortName(transfer.machine)}`, cls: '' };
  if (st === 'running') return { label: transferProgressWord(transfer) || 'Starting', cls: 'running' };
  if (st === 'queued') return { label: 'Waiting', cls: '' };
  if (st === 'paused') return { label: 'Paused', cls: '' };
  if (st === 'cancelling') return { label: 'Cancelling', cls: transfer?.error ? 'failed' : '' };
  if (st === 'failed') return { label: 'Failed', cls: 'failed' };
  if (st === 'cancelled') return { label: 'Cancelled', cls: '' };
  return { label: '', cls: 'done' };
}

/** What is left of a running transfer, or how far it is while the speed is not known. */
export function transferProgressWord(progress) {
  const eta = formatTransferEta(progress?.bytes_done || 0, progress?.bytes_total, progress?.rate);
  if (eta) return eta;
  const pct = transferProgressPct(progress);
  return pct != null ? `${pct}%` : '';
}
