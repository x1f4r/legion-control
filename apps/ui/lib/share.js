// Pure logic for the share screen: where a share goes by default, which machines can take it, the
// state a send is in (read from the device's transfer queue), and every string the screen shows.

import { plainErrorMessage } from './errors.js';
import { categoryFromName, entryIconName, folderDisplayName, isUnixPath } from './files.js';
import { normalizeFolderPath } from './folder-changes.js';
import { formatBytePair, formatBytes, shortName } from './format.js';
import { pathMatchesTarget } from './path-change.js';
import { shortAccess } from './settings.js';

/** Folder a share lands in on a machine it was never sent to before (owner question Q1). */
export const DEFAULT_SHARE_FOLDER = '~/Downloads';

/** Remembers the last machine and, per machine, the last folder: `{ machine, dirByMachine }`. */
export const SHARE_STORAGE_KEY = 'legion.share.v1';

/** Tool a machine must allow this device before it can take files. */
export const SHARE_WRITE_TOOL = 'fs.write';

/** At most this many failed names are listed before "and <m> more". */
const MAX_LISTED_NAMES = 3;

/** Title text of a link or text share keeps this many characters. */
const TEXT_TITLE_CHARS = 60;

const UNREACHABLE_CODES = new Set(['unreachable', 'timeout', 'busy', 'cancelled']);
const ACTIVE_STATES = new Set(['queued', 'running', 'paused', 'cancelling']);

// ── Remembered destination ──────────────────────────────────────────────────────────────────────

export function readShareMemory(storage) {
  const empty = { machine: null, dirByMachine: {} };
  if (!storage || typeof storage.getItem !== 'function') return empty;
  try {
    const raw = JSON.parse(storage.getItem(SHARE_STORAGE_KEY) || 'null');
    if (!raw || typeof raw !== 'object') return empty;
    const dirs = raw.dirByMachine && typeof raw.dirByMachine === 'object' ? raw.dirByMachine : {};
    const dirByMachine = {};
    for (const [machine, dir] of Object.entries(dirs)) {
      if (typeof dir === 'string' && dir) dirByMachine[machine] = dir;
    }
    return { machine: typeof raw.machine === 'string' && raw.machine ? raw.machine : null, dirByMachine };
  } catch {
    return empty;
  }
}

export function rememberShareDestination(storage, machine, dir) {
  if (!machine || !dir) return readShareMemory(storage);
  const prev = readShareMemory(storage);
  const next = { machine, dirByMachine: { ...prev.dirByMachine, [machine]: dir } };
  if (storage && typeof storage.setItem === 'function') {
    try {
      storage.setItem(SHARE_STORAGE_KEY, JSON.stringify(next));
    } catch {
      // Private mode or a full quota only loses the memory, never the send.
    }
  }
  return next;
}

// ── Default folder ──────────────────────────────────────────────────────────────────────────────

/** The folders a confined role may use (globs cut back to their folder), or null when unconfined. */
export function confinedRoots(paths) {
  if (!Array.isArray(paths) || paths.length === 0) return null;
  const roots = [];
  for (const raw of paths) {
    if (typeof raw !== 'string' || !raw) continue;
    const glob = raw.search(/[*?[\]{}]/);
    const folder = glob < 0 ? raw : raw.slice(0, glob).replace(isUnixPath(raw) ? /[^/]*$/ : /[^/\\]*$/, '');
    const root = normalizeFolderPath(folder) || '/';
    if (!roots.includes(root)) roots.push(root);
  }
  return roots.length > 0 ? roots : null;
}

/**
 * The folder a share goes to on `machine`: the last one shared to there, else ~/Downloads, unless
 * the role is confined (`whoami.paths`) and ~/Downloads is outside it, then the first allowed root.
 */
export function defaultShareFolder({ machine, memory = null, whoami = null } = {}) {
  const roots = confinedRoots(whoami?.paths);
  const remembered = memory?.dirByMachine?.[machine] || null;
  if (remembered && (!roots || roots.some((r) => pathMatchesTarget(remembered, r, true)))) return remembered;
  if (!roots || roots.some((r) => pathMatchesTarget(DEFAULT_SHARE_FOLDER, r, true))) return DEFAULT_SHARE_FOLDER;
  return roots[0];
}

// ── Machines ────────────────────────────────────────────────────────────────────────────────────

/**
 * How a machine stands for this share: `on`, `off`, `checking`, `silent` (it did not answer
 * but may be on), or `unable` (its role here has no fs.write). A machine whose role is not known
 * yet stays selectable; the send tells the truth.
 */
export function shareMachineStatus(machine, caps = null) {
  const allowed = caps?.allowedSet;
  if (caps?.known && allowed && typeof allowed.has === 'function' && !allowed.has(SHARE_WRITE_TOOL)) {
    return 'unable';
  }
  if (machine?.unanswered) return 'silent';
  if (machine?.status === 'offline' || (machine?.reachable === false && !machine?.asking && machine?.status !== 'asking')) {
    return 'off';
  }
  if (machine?.asking || machine?.status === 'asking') return 'checking';
  return 'on';
}

const STATUS_RANK = { on: 0, checking: 0, silent: 0, off: 1, unable: 2 };

/**
 * Machine rows for the TO group: this computer is never listed, then reachable and able first,
 * then off, then unable, alphabetical inside each. Pass `frozenOrder` (names) to keep rows where
 * they were once the first status pass ended.
 */
export function shareMachineRows(machines, capsFor = () => null, frozenOrder = null) {
  const list = (Array.isArray(machines) ? machines : []).filter((m) => m && m.name && !m.isLocalComputer);
  const rows = list.map((m) => {
    const status = shareMachineStatus(m, capsFor(m.name));
    // The dot always shows whether the machine answers, even on a row it cannot take files on.
    const reach = shareMachineStatus(m, null);
    return { name: m.name, status, dot: reach === 'checking' ? 'checking' : reach, available: status !== 'unable' };
  });
  if (Array.isArray(frozenOrder) && frozenOrder.length > 0) {
    const index = new Map(frozenOrder.map((name, i) => [name, i]));
    return rows.sort((a, b) => {
      const ia = index.has(a.name) ? index.get(a.name) : Number.MAX_SAFE_INTEGER;
      const ib = index.has(b.name) ? index.get(b.name) : Number.MAX_SAFE_INTEGER;
      return ia - ib || a.name.localeCompare(b.name);
    });
  }
  return rows.sort(
    (a, b) => STATUS_RANK[a.status] - STATUS_RANK[b.status] || a.name.localeCompare(b.name),
  );
}

/** True once no machine is still being asked for its status. */
export function firstStatusPassEnded(machines) {
  const list = Array.isArray(machines) ? machines : [];
  return list.length > 0 && !list.some((m) => m && !m.unanswered && (m.asking || m.status === 'asking'));
}

/**
 * True once every machine's status is in and every machine that answers has said what this
 * device may do there (or failed to), so the rows can take their final order.
 */
export function shareOrderSettled(machines, capsFor = () => null) {
  if (!firstStatusPassEnded(machines)) return false;
  return machines.every((m) => {
    if (!m || m.isLocalComputer || shareMachineStatus(m, null) !== 'on') return true;
    const entry = capsFor(m.name);
    return Boolean(entry && (entry.status === 'known' || entry.status === 'unreachable' || entry.error));
  });
}

/**
 * The machine selected when the screen opens: the direct-share machine, else the last machine
 * sent to, else the first reachable machine that can take files, else the first machine. Which of
 * several is the first shows once all have answered (`settled`), and null until then.
 */
export function defaultShareMachine({ rows = [], memory = null, shortcutMachine = null, settled = true } = {}) {
  const usable = (name) => rows.find((r) => r.name === name && r.available);
  if (shortcutMachine && usable(shortcutMachine)) return shortcutMachine;
  if (memory?.machine && usable(memory.machine)) return memory.machine;
  if (!settled && rows.length > 1) return null;
  const reachable = rows.find((r) => r.available && r.status === 'on');
  if (reachable) return reachable.name;
  const able = rows.find((r) => r.available);
  return able ? able.name : null;
}

export function machineSubLine(status, { deviceNoun = 'phone' } = {}) {
  switch (status) {
    case 'on':
      return 'On';
    case 'silent':
      return 'Not reachable';
    case 'off':
      return 'Off';
    case 'unable':
      return `Look only from this ${deviceNoun}`;
    default:
      return 'Checking…';
  }
}

// ── Summary ─────────────────────────────────────────────────────────────────────────────────────

function linkHost(text) {
  const raw = String(text || '').trim();
  try {
    const url = new URL(raw);
    return url.host || raw;
  } catch {
    return raw;
  }
}

function firstChars(text, n) {
  const flat = String(text || '').replace(/\s+/g, ' ').trim();
  const chars = Array.from(flat);
  return chars.length > n ? `${chars.slice(0, n).join('')}…` : flat;
}

function itemsIcon(items) {
  const cats = new Set(items.map((it) => (it?.folder ? 'folder' : categoryFromName(it?.name || ''))));
  if (cats.size === 1) return entryIconName([...cats][0]);
  return 'doc';
}

/**
 * The summary block: `{ icon, name, more, sub, plain }`. A file name gets the middle cut and
 * `more` (" and 2 more") stays whole beside it; text and links (`plain`) end in an ellipsis.
 */
export function shareSummaryLines(summary) {
  if (!summary) return null;
  if (summary.kind === 'link') {
    const save = summary.saveName ? `, saves as ${summary.saveName}` : '';
    return { icon: 'link', name: linkHost(summary.textPreview), more: '', sub: `Link${save}`, plain: true };
  }
  if (summary.kind === 'text') {
    const save = summary.saveName ? `, saves as ${summary.saveName}` : '';
    return { icon: 'doc', name: firstChars(summary.textPreview, TEXT_TITLE_CHARS), more: '', sub: `Text${save}`, plain: true };
  }
  const items = Array.isArray(summary.items) ? summary.items : [];
  if (items.length === 0) return null;
  const size = summary.sizeKnown ? formatBytes(summary.totalBytes || 0) : '';
  if (items.length === 1) {
    return { icon: itemsIcon(items), name: items[0].name, more: '', sub: size };
  }
  return {
    icon: itemsIcon(items),
    name: items[0].name,
    more: ` and ${items.length - 1} more`,
    sub: size ? `${items.length} items, ${size}` : `${items.length} items`,
  };
}

/** Notes under the summary: what could not be read (T6), folders an app leaves out, and the item limit (T7). */
export function shareSummaryNotes(summary) {
  const notes = [];
  if (!summary) return notes;
  const skipped = Number(summary.skipped) || 0;
  if (skipped > 0) notes.push(`${listNames(summary.unread || []) || skipped} could not be read and will not be sent.`);
  if (summary.folders > 0) notes.push('Folders are not included.');
  if (summary.truncated) notes.push('Only the first 500 items are included. Share the rest again.');
  return notes;
}

// ── State ───────────────────────────────────────────────────────────────────────────────────────

function errorOf(t) {
  return t?.error && typeof t.error === 'object' ? t.error : null;
}

function reasonOf(t) {
  const err = errorOf(t);
  return err?.reason || err?.details?.reason || null;
}

/** Whether this device can no longer read what `transfer` was to send, so that trying again cannot help. */
export const isSourceGone = (transfer) => reasonOf(transfer) === 'share_source_gone';

/** `count` is how many there are when `names` are not all of them. */
function listNames(names, count = names.length) {
  const shown = names.slice(0, MAX_LISTED_NAMES);
  if (count > shown.length) return `${shown.join(', ')} and ${count - shown.length} more`;
  if (shown.length <= 1) return shown.join('');
  return `${shown.slice(0, -1).join(', ')} and ${shown.at(-1)}`;
}

/**
 * Whether `saved` is `original` with the number a taken name gets, as "a (2).txt" is of "a.txt". A
 * long name is cut to make room for the number.
 */
function isNumbered({ original, saved }) {
  const [, start, end] = /^(.*) \(\d+\)(.*)$/s.exec(saved) || [];
  return start !== undefined && start.length + end.length <= original.length && original.startsWith(start) && original.endsWith(end);
}

/**
 * Reads where a sent share stands from the device's transfer list. `send` is `{ ids, machine, dir }`
 * (item order). Returns `{ kind, ... }` with kind one of: sending, paused, wifi, paused_android,
 * done, unreachable, denied, view_only, failed, gone, partial, stopped, no_space. Once the person
 * `cancelled` it, it only ends: nothing of it is held any more that could be sent again.
 */
export function deriveSendState({ summary = null, send, transfers = [], targetStatus = 'on', canWrite = null, cancelled: calledOff = false } = {}) {
  const ids = Array.isArray(send?.ids) ? send.ids : [];
  const byId = new Map((Array.isArray(transfers) ? transfers : []).map((t) => [t?.id, t]));
  const members = ids.map((id) => byId.get(id)).filter(Boolean);
  const n = ids.length || summary?.count || members.length;
  const done = members.filter((t) => t.state === 'done');
  const failed = members.filter((t) => t.state === 'failed');
  const cancelled = members.filter((t) => t.state === 'cancelled');
  const active = members.filter((t) => ACTIVE_STATES.has(t.state));
  const missing = ids.length - members.length;
  const k = done.length;

  const totalBytes = members.reduce((sum, t) => sum + (Number(t.bytes_total) || 0), 0);
  const sentBytes = members.reduce(
    (sum, t) => sum + (t.state === 'done' ? Number(t.bytes_total) || 0 : Number(t.bytes_done) || 0),
    0,
  );
  const sizeKnown = summary ? Boolean(summary.sizeKnown) : true;
  const unsure = [...failed, ...cancelled].some((t) => t.unsure);
  const base = { n, k, totalBytes, sentBytes, sizeKnown: sizeKnown && totalBytes > 0, unsure };
  // Of a single folder, its files count.
  const [folder] = n === 1 ? members : [];
  if (folder?.unsent) Object.assign(base, { k: folder.unsent.total - folder.unsent.count, n: folder.unsent.total });

  if (active.length > 0 || missing > 0 || members.length === 0) {
    const running = active.filter((t) => t.state === 'running' || t.state === 'queued');
    const paused = active.filter((t) => t.state === 'paused');
    if (!calledOff && running.length === 0 && paused.length > 0) {
      const reasons = paused.map((t) => t.pausedReason || 'user');
      if (reasons.includes('fgs_timeout')) return { ...base, kind: 'paused_android' };
      if (reasons.includes('wifi_only')) return { ...base, kind: 'wifi' };
      return { ...base, kind: 'paused' };
    }
    const preparing =
      sentBytes === 0 && k === 0 && members.some((t) => t.state === 'running' && t.phase === 'preparing');
    if (preparing) {
      const preparedBytes = members.reduce((sum, t) => {
        if (t.phase === 'preparing') return sum + (Number(t.phase_bytes) || 0);
        if (t.phase === 'sending') return sum + (Number(t.bytes_total) || 0);
        return sum;
      }, 0);
      return { ...base, kind: 'sending', preparing: true, preparedBytes };
    }
    const silent = running.length > 0 && running.every((t) => t.waiting);
    const stopping = calledOff || (active.length > 0 && active.every((t) => t.state === 'cancelling'));
    return { ...base, kind: 'sending', preparing: false, stopping, waiting: targetStatus === 'off' || targetStatus === 'silent' || silent };
  }

  if (failed.length > 0 && !calledOff) {
    const inPart = k > 0 || failed.some((t) => t.unsent);
    const readable = failed.filter((t) => !isSourceGone(t));
    if (readable.length === 0 && !inPart) return { ...base, kind: 'gone' };
    const noSpace = failed.find((t) => reasonOf(t) === 'no_space');
    if (noSpace) {
      const index = ids.indexOf(noSpace.id);
      const name = summary?.items?.[index]?.name || noSpace.name;
      return { ...base, kind: 'no_space', name };
    }
    // Of a folder, some files may have arrived.
    if (inPart) {
      const names = failed.flatMap((t) => t.unsent?.names || [summary?.items?.[ids.indexOf(t.id)]?.name || t.name]);
      const count = failed.reduce((sum, t) => sum + (t.unsent?.count || 1), 0);
      return {
        ...base,
        kind: 'partial',
        failedNames: names,
        failedCount: count,
        // It names the one file, or why the machine takes no more.
        error: names.length === 0 || (count === 1 && errorOf(failed[0])?.named) ? errorOf(failed[0]) : null,
        final: readable.length === 0,
      };
    }
    const codes = readable.map((t) => String(errorOf(t)?.code || '').toLowerCase());
    if (codes[unsure ? 'some' : 'every']((c) => UNREACHABLE_CODES.has(c))) return { ...base, kind: 'unreachable' };
    if (unsure) return { ...base, kind: 'failed', error: errorOf(readable.find((t) => t.unsure) || readable[0]) };
    if (codes.every((c) => c === 'denied')) {
      return { ...base, kind: canWrite === false ? 'view_only' : 'denied' };
    }
    return { ...base, kind: 'failed', error: errorOf(readable[0]) };
  }

  const ended = [...failed, ...cancelled];
  if (ended.length > 0) {
    // Of several things, a folder may have arrived in part.
    const several = ids.length > 1 || Boolean(summary?.items?.[0]?.folder);
    const unknown = unsure && base.k === 0;
    return { ...base, kind: 'stopped', inPart: several && (unknown || (ids.length > 1 && ended.some((t) => t.unsent))) };
  }

  const renamed = done.flatMap((t) => {
    const original = summary?.items?.[ids.indexOf(t.id)]?.name;
    const own = original && t.name && t.name !== original ? [{ original, saved: t.name }] : [];
    return [...own, ...(t.renamed || []).map((each) => ({ ...each, inside: true }))];
  });
  return { ...base, kind: 'done', renamed };
}

// ── What the screen shows ───────────────────────────────────────────────────────────────────────

const WORD_UNITS = { B: 'bytes', KB: 'kilobytes', MB: 'megabytes', GB: 'gigabytes', TB: 'terabytes', PB: 'petabytes' };

/** "6.1 of 14.2 megabytes": the progress bar's value in words for screen readers. */
export function bytePairInWords(done, total) {
  return formatBytePair(done, total).replace(/\b(PB|TB|GB|MB|KB|B)\b/g, (u) => WORD_UNITS[u] || u);
}

function progressLine(state) {
  const { n, k, sentBytes, totalBytes, sizeKnown } = state;
  if (!sizeKnown) return `${k} of ${n} done`;
  const pair = formatBytePair(sentBytes, totalBytes);
  return n > 1 ? `${pair}, ${k} of ${n} done` : pair;
}

/**
 * Title, sentence, progress, bar buttons, and announcements for one screen state.
 * `screen` is `{ kind, ... }`: choose, reading, empty, no_machines, no_writable, or a send state.
 */
export function shareView(screen, ctx = {}) {
  const machine = shortName(ctx.machine);
  const noun = ctx.deviceNoun || 'phone';
  const folder = folderDisplayName(ctx.dir || DEFAULT_SHARE_FOLDER, { technical: false });
  const view = {
    title: '',
    sentence: '',
    detail: '',
    progress: null,
    bar: [],
    back: 'close',
    closeLabel: 'Close',
    tone: 'neutral',
    announce: '',
    assertive: false,
  };
  // A problem keeps the share when the person leaves (Back hides), so a notification's Retry or a
  // later visit can still send it; the ones with nothing left to send close instead.
  const problem = (title, sentence, bar, extra = {}) =>
    Object.assign(view, { title, sentence, bar, tone: 'bad', announce: title, assertive: true, back: 'hide', ...extra });
  const final = { back: 'close' };
  const elsewhere = [
    { action: 'cancel', label: 'Cancel' },
    ...(ctx.onlyMachine ? [] : [{ action: 'choose_machine', label: 'Change machine', primary: true }]),
  ];
  // Nothing went wrong: there is only nothing to do here.
  const nothing = { ...final, tone: 'neutral' };

  // What the last answer was missing for may be there too.
  const atLeast = screen?.unsure ? 'At least ' : '';
  const reason = () =>
    plainErrorMessage(screen.error, 'Something went wrong on this machine.', {
      technical: Boolean(ctx.technical),
      deviceNoun: noun,
    });

  switch (screen?.kind) {
    case 'reading':
      return Object.assign(view, { back: 'cancel', closeLabel: 'Cancel' });
    case 'choose':
      return Object.assign(view, {
        back: 'cancel',
        closeLabel: 'Cancel',
        bar: [{ action: 'send', label: machine ? `Send to ${machine}` : 'Send', primary: true, disabled: !machine }],
      });
    case 'empty': {
      let why = "The app you shared from didn't give Legion access to that.";
      if (screen.words) why = 'Legion can send files, not text or links.';
      else if (ctx.folders > 0) why = 'Legion can send files, not folders.';
      else if (ctx.ownFiles) why = `${listNames(ctx.unread || []) || 'This'} could not be read. Try again.`;
      return problem('Nothing to send', why, [], nothing);
    }
    case 'no_machines':
      return problem('No machines yet', 'Pair a machine, then share again.', [
        { action: 'pair', label: 'Pair a machine', primary: true },
      ], nothing);
    case 'no_writable':
      return problem(`No machine can take files from this ${noun}`, 'It may only look at your machines.', [], final);
    case 'sending': {
      // Back hides it. The note says that it goes on.
      const hideBar = [{ action: 'cancel', label: 'Cancel' }];
      let notes = `You can leave. ${ctx.notifications === false ? 'Progress is in Activity' : 'It keeps sending'}.`;
      if (ctx.mustStayOpen) notes = 'Keep Legion open until it is sent.';
      // Whether what waits goes on without the app differs by system, so nothing is promised then.
      if (screen.waiting) notes = 'Progress is in Activity.';
      if (screen.preparing) {
        const pair = screen.sizeKnown ? formatBytePair(screen.preparedBytes || 0, screen.totalBytes) : '';
        return Object.assign(view, {
          title: 'Preparing',
          sentence: pair ? `${pair}, checking before sending` : 'Checking before sending',
          progress: screen.sizeKnown
            ? {
                value: (100 * (screen.preparedBytes || 0)) / screen.totalBytes,
                quiet: true,
                valueText: bytePairInWords(screen.preparedBytes || 0, screen.totalBytes),
              }
            : null,
          detail: notes,
          bar: hideBar,
          back: 'hide',
          closeLabel: 'Hide',
          announce: 'Preparing',
        });
      }
      let title = screen.waiting ? `Waiting for ${machine}` : `Sending to ${machine}`;
      if (screen.stopping) title = 'Stopping';
      return Object.assign(view, {
        title,
        sentence: progressLine(screen),
        progress: screen.sizeKnown
          ? {
              value: (100 * screen.sentBytes) / screen.totalBytes,
              quiet: Boolean(screen.stopping),
              valueText: bytePairInWords(screen.sentBytes, screen.totalBytes),
            }
          : null,
        detail: screen.stopping ? '' : notes,
        bar: screen.stopping ? [{ ...hideBar[0], disabled: true }] : hideBar,
        back: 'hide',
        closeLabel: 'Hide',
        announce: title,
      });
    }
    case 'paused':
      return Object.assign(view, {
        title: 'Paused',
        sentence: progressLine(screen),
        progress: screen.sizeKnown
          ? {
              value: (100 * screen.sentBytes) / screen.totalBytes,
              quiet: true,
              valueText: bytePairInWords(screen.sentBytes, screen.totalBytes),
            }
          : null,
        bar: [
          { action: 'cancel', label: 'Cancel' },
          { action: 'resume', label: 'Resume', primary: true },
        ],
        back: 'hide',
        closeLabel: 'Hide',
        announce: 'Paused',
      });
    case 'wifi':
      return Object.assign(view, {
        title: 'Waiting for Wi-Fi',
        sentence: 'Large transfers wait for Wi-Fi. You can change this in Settings.',
        bar: [{ action: 'cancel', label: 'Cancel' }],
        back: 'hide',
        closeLabel: 'Hide',
        tone: 'warn',
        announce: 'Waiting for Wi-Fi',
      });
    case 'paused_android':
      return problem('Paused by Android', 'It limits how long apps may send in the background.', [
        { action: 'cancel', label: 'Cancel' },
        { action: 'resume', label: 'Resume', primary: true },
      ], { tone: 'warn', closeLabel: 'Hide' });
    case 'done': {
      const renamed = Array.isArray(screen.renamed) ? screen.renamed : [];
      const size = screen.sizeKnown ? `, ${formatBytes(screen.totalBytes)}` : '';
      // One file says its name in the sentence already.
      const own = screen.n === 1 ? renamed.find((each) => !each.inside) : null;
      const sentence =
        screen.n === 1 && ctx.firstName
          ? `${own && isNumbered(own) ? own.saved : ctx.firstName} in ${folder}`
          : `${screen.n} items${size} in ${folder}`;
      const details = [];
      const taken = renamed.filter(isNumbered);
      if (taken.length === 1) {
        const [one] = taken;
        details.push(`${one.original} already existed there${one === own ? '' : ` and was saved as ${one.saved}`}.`);
      } else if (taken.length > 1) {
        details.push(`${taken.length} already existed there and were saved with a number in the name.`);
      }
      const changed = renamed.filter((each) => !isNumbered(each));
      if (changed.length === 1) {
        const [one] = changed;
        details.push(one === own ? `Saved as ${one.saved}.` : `${one.original} was saved as ${one.saved}.`);
      } else if (changed.length > 1) {
        details.push(`${changed.length} names can't be used on ${machine} and were changed.`);
      }
      return Object.assign(view, {
        title: `Sent to ${machine}`,
        sentence,
        detail: details.join(' '),
        tone: 'good',
        bar: [
          ...(ctx.canList === false ? [] : [{ action: 'show_files', label: 'Show in Files' }]),
          { action: 'done', label: 'Done', primary: true },
        ],
        back: 'done',
        closeLabel: 'Close',
        announce: `Sent to ${machine}`,
      });
    }
    case 'unreachable':
      return problem(`Couldn't reach ${machine}`, 'It may be off or away from the network. Nothing was lost.', [
        { action: 'cancel', label: 'Cancel' },
        { action: 'retry', label: 'Try again', primary: true },
      ]);
    case 'denied':
      return problem(
        `This ${noun} can't add files to ${folder} on ${machine}`,
        ctx.role ? `Its access there: ${shortAccess(ctx.role)}.` : '',
        elsewhere,
      );
    case 'view_only':
      return problem(`This ${noun} can only look at ${machine}`, '', elsewhere);
    case 'failed':
      return problem(
        screen.unsure ? `May not have arrived on ${machine}` : `Couldn't send to ${machine}`,
        reason(),
        [
          { action: 'cancel', label: 'Cancel' },
          { action: 'retry', label: 'Try again', primary: true },
        ],
        { code: ctx.technical ? screen.error?.code || '' : '' },
      );
    case 'gone': {
      const one = screen.n === 1;
      const them = one ? 'it' : 'them';
      return problem(
        one ? 'This file can no longer be read' : 'These files can no longer be read',
        ctx.ownFiles ? `Choose ${them} again.` : `Share ${them} again from the app you were in.`,
        [],
        final,
      );
    }
    case 'partial':
      return problem(
        screen.k > 0 ? `${atLeast}${screen.k} of ${screen.n} sent` : `${screen.unsure ? 'At least' : 'Only'} partly sent to ${machine}`,
        screen.error
          ? reason()
          : `${listNames(screen.failedNames || [], screen.failedCount)} ${screen.unsure ? 'may not have arrived' : "couldn't be sent"}.`,
        screen.final
          ? [{ action: 'done', label: 'Done', primary: true }]
          : [
              { action: 'done', label: 'Done' },
              { action: 'retry', label: 'Try again', primary: true },
            ],
        screen.final ? final : {},
      );
    case 'stopped': {
      let stay = screen.unsure ? `It may already be on ${machine}.` : '';
      if (screen.k > 0) stay = `${atLeast}${screen.k} of ${screen.n} were already sent and stay on ${machine}.`;
      return Object.assign(view, {
        title: 'Stopped',
        sentence: screen.inPart ? `What was already sent stays on ${machine}.` : stay,
        bar: [{ action: 'done', label: 'Done', primary: true }],
        back: 'done',
        announce: 'Stopped',
      });
    }
    case 'no_space':
      return problem(`Not enough space on this ${noun} to prepare ${screen.name || 'it'}`, '', [
        { action: 'cancel', label: 'Cancel' },
        { action: 'retry', label: 'Try again', primary: true },
      ]);
    default:
      return view;
  }
}

/** Screen states that keep a share on its way (Back hides instead of closing). */
export function isSendingKind(kind) {
  return kind === 'sending' || kind === 'paused' || kind === 'wifi' || kind === 'paused_android';
}

/** Problem states a person should see again after hiding a share that was still sending. */
export function isProblemKind(kind) {
  return [
    'unreachable',
    'denied',
    'view_only',
    'failed',
    'gone',
    'partial',
    'no_space',
  ].includes(kind);
}
