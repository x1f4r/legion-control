// Machine Overview: what the machine is doing now, the programs using it, and stopping them.
//
// It asks only while it is on screen: a tick every 5 s while someone uses the app, every 30 s
// after three quiet minutes, and nothing after fifteen until the next click, key or touch.

import { html, useEffect, useLayoutEffect, useRef, useState } from '../vendor/preact-htm.js';
import { Choices, MachineName, Meter, Notice, OlderMachineNote, Sheet, SwipeRow, Trace, UnreadNotice, useCutOff } from './common.js';
import { ActivityRow, jobTitle, notStopped, useAction } from './activity.js';
import { sayLate, useLastSaid, useSlow } from './kept.js';
import { formatFriendlyRelativeTime } from '../lib/activity.js';
import { createAttentionTracker } from '../lib/attention.js';
import { isSealRefusal } from '../lib/errors.js';
import { ACTION_TIMEOUT_MS, callWithTimeout, READ_TIMEOUT_MS } from '../lib/fleet.js';
import { busyReasonLabel, formatBusyReasonLine, formatBytes, osLabel, shortName } from '../lib/format.js';
import {
  ALL_PROGRAMS_LIMIT,
  OVERVIEW_POLL_MS,
  OVERVIEW_PROCS_LIMIT,
  OVERVIEW_RELAXED_MS,
  RUNNING_JOBS_LIMIT,
  allDiskRows,
  attentionItems,
  buildOverviewRows,
  createOverviewPoller,
  describeProgram,
  describeUnreported,
  formatAttentionStrip,
  formatNotReportedLine,
  formatOverviewStateLine,
  formatPendingPower,
  formatStaleLine,
  isMachineOld,
  loadHistory,
  machineHeardAt,
  mergeSysInfo,
  nextTimedOutStreaks,
  transientParts,
  programCells,
  programFigure,
  programKey,
  protectionSentence,
  recordLoad,
  reportableGpus,
  selectBusyPrograms,
  stopConfirmText,
  stopSnapshot,
  traceSpan,
} from '../lib/machine-monitor.js';
import { isForegroundVisible, subscribeForegroundVisibility } from '../lib/resume.js';
import { routeHref } from '../lib/route.js';

const ALL_SECTIONS = ['os', 'cpu', 'memory', 'disks', 'gpus', 'sensors', 'battery'];
const TWO_COLUMN_MIN_PX = 680;
const SORTS = [
  { id: 'cpu', label: 'Processor' },
  { id: 'memory', label: 'Memory' },
  { id: 'gpu_memory', label: 'Graphics' },
];
const TABLE_COLUMNS = [
  { id: 'cpu', label: 'Processor' },
  { id: 'memory', label: 'Memory' },
  { id: 'gpu_memory', label: 'Graphics', name: 'Graphics memory' },
];

function targetFor(machineName, nodeName) {
  return machineName || nodeName || undefined;
}

function prefersReducedMotion() {
  return typeof window !== 'undefined' && window.matchMedia?.('(prefers-reduced-motion: reduce)')?.matches === true;
}

function isTouchDevice() {
  return typeof window !== 'undefined' && window.matchMedia?.('(pointer: coarse)')?.matches === true;
}

// ── What the screen may ask and offer on this machine ───────────────────────────────────────

/**
 * Per-machine permissions and features, from that machine's own answer (not the answering node's).
 * Before the machine's tools are known, nothing is offered and nothing is denied.
 */
export function overviewAccess(capsStore, machineName, allowedSet = null) {
  if (!capsStore) {
    const has = (t) => (allowedSet ? allowedSet.has(t) : true);
    return {
      known: true,
      info: has('sys.info'),
      infoDenied: false,
      procs: has('sys.procs'),
      procsDenied: false,
      groupProcs: true,
      jobs: has('job.list'),
      cancel: has('job.cancel'),
      kill: has('sys.kill'),
      killTargets: true,
      power: has('power.status'),
    };
  }
  const known = capsStore.isKnown(machineName);
  const inCatalog = (t) => capsStore.hasToolInCatalog(machineName, t);
  const may = (t) => capsStore.hasTool(machineName, t);
  return {
    known,
    info: known && may('sys.info'),
    infoDenied: known && inCatalog('sys.info') && !may('sys.info'),
    procs: known && may('sys.procs'),
    procsDenied: known && inCatalog('sys.procs') && !may('sys.procs'),
    groupProcs: known && capsStore.acceptsArg(machineName, 'sys.procs', 'group'),
    jobs: known && may('job.list'),
    cancel: known && may('job.cancel'),
    kill: known && may('sys.kill'),
    killTargets: known && capsStore.acceptsArg(machineName, 'sys.kill', 'targets'),
    power: known && may('power.status'),
  };
}

// ── The state beside the name of an open machine ─────────────────────────────────────────────

/** The programs each machine last named, and the age at which they are drawn as old until it answers. */
const lastPrograms = new Map();
const OLD_ROWS_MS = 30_000;
const statusByMachine = new Map(); // machine -> { stale, mode, lastFreshAt }
const statusListeners = new Set();

function publishStatus(machine, status) {
  if (!machine) return;
  if (status) statusByMachine.set(machine, status);
  else statusByMachine.delete(machine);
  for (const fn of statusListeners) fn(machine);
}

/**
 * The time, once a second while `enabled` and the app is in front; nothing runs while hidden. All
 * clocks beat on the full step, so two that stand side by side say the same.
 */
export function useNow(enabled, link = null, everyMs = 1000) {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (!enabled) return undefined;
    let id = null;
    const run = () => {
      if (id !== null) clearTimeout(id);
      id = null;
      if (!isForegroundVisible(link)) return;
      const at = Date.now();
      setNow(at);
      id = setTimeout(run, everyMs - (at % everyMs));
    };
    run();
    const unsub = subscribeForegroundVisibility(link, run);
    return () => {
      unsub();
      if (id !== null) clearTimeout(id);
    };
  }, [enabled, link, everyMs]);
  return now;
}

function pausedWords() {
  return `Paused. ${isTouchDevice() ? 'Tap' : 'Click'} to update.`;
}

/**
 * Whether what is shown of a machine no longer stands for now, and since when it is known. Its row
 * and its head both ask here, so they turn old together and name one age.
 */
export function useMachineAge(machine, link = null) {
  const { name } = machine;
  const [status, setStatus] = useState(() => statusByMachine.get(name) || null);
  useEffect(() => {
    setStatus(statusByMachine.get(name) || null);
    const listener = (changed) => {
      if (changed === name) setStatus(statusByMachine.get(name) || null);
    };
    statusListeners.add(listener);
    return () => statusListeners.delete(listener);
  }, [name]);
  useNow(true, link, 10_000);
  const old = Boolean(status?.stale) || isMachineOld(machine);
  useNow(old, link);
  return { status, old, heardAt: old ? machineHeardAt(machine, { freshAt: status?.lastFreshAt }) : null };
}

/** "Busy, on for 3 days", or why the values on its Overview are not fresh. */
export function MachineState({ machine, link = null }) {
  const { status, old, heardAt } = useMachineAge(machine, link);
  const cutOff = Boolean(useCutOff());
  const paused = status?.mode === 'paused';
  const silent = Boolean(status?.stale || machine.unanswered);
  const text = paused
    ? pausedWords()
    : old
      ? formatStaleLine(heardAt, Date.now(), { saidWhy: cutOff || !silent })
      : formatOverviewStateLine(status?.sys || machine.sys, { busy: machine.busy });
  return html`
    <span class="machine-state" role=${paused || silent ? 'status' : undefined} title=${text} data-tauri-drag-region>${text}</span>
  `;
}

// ── Program detail and Stop / Force stop sheet ───────────────────────────────────────────────

function ProgramSheet({
  program,
  machine,
  on,
  link,
  capsStore = null,
  canKill,
  technical,
  osFamily = null,
  startAt = 'detail',
  onStopped,
  onClose,
}) {
  // 'detail' | 'confirm' | 'still_running' | 'refused'
  const [step, setStep] = useState(startAt);
  // What Stop acts on is fixed when the question is asked; a refresh only updates the figures.
  const [asked, setAsked] = useState(() => (startAt === 'confirm' ? stopSnapshot(program) : null));
  const [sending, setSending] = useState(false);
  const slow = useSlow(sending);
  const [stillTargets, setStillTargets] = useState([]);
  const [refusals, setRefusals] = useState([]);
  const [error, setError] = useState(null);
  // A reply that lands after the sheet has gone (another machine, another screen) changes nothing.
  const mountedRef = useRef(true);
  useEffect(
    () => () => {
      mountedRef.current = false;
    },
    [],
  );

  if (!program) return null;

  const protection = program.protection || null;
  const shown = asked || program;
  const title = shown.count > 1 ? `${shortName(shown.name)} × ${shown.count}` : shortName(shown.name);
  const members = Array.isArray(program.members) ? program.members : [];
  const pidList = members.map((m) => m.pid).filter((p) => Number.isFinite(p));
  const liveTargets = stopSnapshot(program).targets;
  const unverified = !protection && canKill && liveTargets.length === 0;
  const stoppable = !protection && canKill && (asked ? asked.targets.length > 0 : liveTargets.length > 0);

  // Asked straight from the list, there is nothing below the question.
  const leaveQuestion = () => {
    if (sending || startAt === 'confirm') return onClose();
    setAsked(null);
    setStep('detail');
  };

  function askToStop() {
    setAsked(stopSnapshot(program));
    setStep('confirm');
  }

  function finishStopped() {
    if (typeof link?.haptic === 'function') {
      try {
        link.haptic('tick');
      } catch {
        // Haptics are a courtesy.
      }
    }
    if (onStopped) onStopped(program);
    onClose();
  }

  async function sendStop(targets, force) {
    if (targets.length === 0) return;
    setSending(true);
    setError(null);
    const late = (err = null) => sayLate(`${shown.name} on ${machine.name} did not stop.`, err);
    try {
      const args = { targets, force };
      const res = capsStore
        ? (await callWithTimeout(capsStore, 'sys.kill', args, { on }, ACTION_TIMEOUT_MS)).value
        : await callWithTimeout(link, 'sys.kill', args, { on }, ACTION_TIMEOUT_MS);
      const items = Array.isArray(res?.results) ? res.results : [];
      if (!mountedRef.current) {
        if (res?.stopped === false || items.some((i) => i.status === 'still_running' || i.status === 'refused')) late();
        return;
      }
      if (items.length === 0) {
        if (res?.stopped === false) {
          setStillTargets(targets);
          setStep('still_running');
        } else {
          finishStopped();
        }
        return;
      }

      const targetByPid = new Map(targets.map((t) => [t.pid, t]));
      const remaining = [];
      const refusedMsgs = [];
      for (const item of items) {
        if (item.status === 'still_running') {
          const matched = targetByPid.get(item.pid);
          if (matched) remaining.push(matched);
        } else if (item.status === 'refused') {
          const msg = item.message || 'This program could not be stopped.';
          if (!refusedMsgs.includes(msg)) refusedMsgs.push(msg);
        }
        // stopped, gone and reused all mean nothing of this program is left to stop.
      }

      setRefusals(refusedMsgs);
      if (remaining.length > 0) {
        setStillTargets(remaining);
        setStep('still_running');
      } else if (refusedMsgs.length > 0) {
        setStep('refused');
      } else {
        finishStopped();
      }
    } catch (err) {
      if (mountedRef.current) setError(err);
      else late(err);
    } finally {
      if (mountedRef.current) setSending(false);
    }
  }

  const protectedNote = protection
    ? protectionSentence(protection, { machine: machine.name, user: program.user || null, osFamily })
    : null;

  if (step === 'confirm' && stoppable && asked) {
    const confirm = stopConfirmText(asked, machine.name);
    return html`
      <${Sheet} step="confirm" title=${title} onBack=${startAt === 'confirm' ? null : leaveQuestion} onClose=${onClose}>
        <p>${confirm.question}</p>
        ${error ? html`<${Notice} error=${error} />` : null}
        <div class="actions">
          <button
            type="button"
            class="btn"
            disabled=${sending && !slow}
            onClick=${leaveQuestion}
          >
            ${slow ? 'Close' : 'Cancel'}
          </button>
          <button
            type="button"
            class="btn danger full"
            disabled=${sending}
            aria-busy=${sending ? 'true' : undefined}
            onClick=${() => sendStop(asked.targets, false)}
          >
            <span>${confirm.button}</span>
          </button>
        </div>
      <//>
    `;
  }

  return html`
    <${Sheet} title=${title} onClose=${onClose}>
        <dl class=${technical ? 'ov-facts mono' : 'ov-facts'}>
          ${program.wholeCpuPct !== null
            ? html`
                <dt>${technical ? 'cpu' : 'Processor'}</dt>
                <dd>
                  ${technical
                    ? `${Math.round(program.wholeCpuPct)}% (${Math.round(program.cpu_pct)}% across cores)`
                    : `${Math.round(program.wholeCpuPct)}%`}
                </dd>
              `
            : null}
          <dt>${technical ? 'memory' : 'Memory'}</dt>
          <dd>
            ${formatBytes(program.memory)}
            ${program.memPct >= 1 ? ` (${Math.round(program.memPct)}%)` : ''}
          </dd>
          ${program.gpuMemBytes > 0
            ? html`
                <dt>${technical ? 'gpu_memory' : 'Graphics memory'}</dt>
                <dd>${formatBytes(program.gpuMemBytes)}</dd>
              `
            : null}
          ${program.earliestStartTime
            ? html`
                <dt>${technical ? 'started' : 'Started'}</dt>
                <dd>${formatFriendlyRelativeTime(program.earliestStartTime)}</dd>
              `
            : null}
          ${program.user
            ? html`
                <dt>${technical ? 'user' : 'Running as'}</dt>
                <dd>${shortName(program.user)}</dd>
              `
            : null}
          ${technical && program.cmd
            ? html`
                <dt>command</dt>
                <dd>${program.cmd}</dd>
              `
            : null}
          ${technical && pidList.length > 0
            ? html`
                <dt>pids</dt>
                <dd>
                  ${pidList.join(', ')}
                  ${program.more > 0 ? ` (+${program.more} more)` : ''}
                </dd>
              `
            : null}
          ${technical && protection
            ? html`
                <dt>protected</dt>
                <dd>${protection}</dd>
              `
            : null}
        </dl>

      ${error ? html`<${Notice} error=${error} />` : null}

      ${refusals.map(
        (msg, idx) => html`
          <div class="notice bad" key=${idx} role="status">
            <strong>${msg}</strong>
          </div>
        `,
      )}

      ${step === 'still_running'
        ? html`
            <div class="notice" role="status">
              <strong>${program.name} is still running.</strong>
              <span>It did not stop on its own. You can force it to stop now.</span>
            </div>
          `
        : null}

      ${protectedNote
        ? html`
            <div class="notice neutral" role="status">
              <strong>${protectedNote.title}</strong>
              ${protectedNote.detail ? html`<span>${protectedNote.detail}</span>` : null}
            </div>
            <div class="actions">
              <button type="button" class="btn full" onClick=${onClose}>Close</button>
            </div>
          `
        : !canKill
          ? html`
              <div class="notice neutral" role="status">
                <strong>This device may not stop programs on ${machine.name}.</strong>
              </div>
              <div class="actions">
                <button type="button" class="btn full" onClick=${onClose}>Close</button>
              </div>
            `
          : unverified && step !== 'still_running'
            ? html`
                <div class="notice neutral" role="status">
                  <strong>Legion cannot stop this program from here.</strong>
                  <span>${machine.name} did not say when it started, so Legion cannot be sure it would stop the right one.</span>
                </div>
                <div class="actions">
                  <button type="button" class="btn full" onClick=${onClose}>Close</button>
                </div>
              `
          : step === 'still_running'
            ? html`
                <div class="actions">
                  <button type="button" class="btn" disabled=${sending && !slow} onClick=${onClose}>Close</button>
                  <button
                    type="button"
                    class="btn danger full"
                    disabled=${sending}
                    aria-busy=${sending ? 'true' : undefined}
                    onClick=${() => sendStop(stillTargets, true)}
                  >
                    Force stop
                  </button>
                </div>
              `
            : step === 'refused'
              ? html`
                  <div class="actions">
                    <button type="button" class="btn full" onClick=${onClose}>Close</button>
                  </div>
                `
              : html`
                  <div class="actions">
                    <button type="button" class="btn" onClick=${onClose}>Close</button>
                    <button
                      type="button"
                      class="btn danger full"
                      data-step="confirm"
                      disabled=${!stoppable}
                      onClick=${askToStop}
                    >
                      Stop
                    </button>
                  </div>
                `}
    <//>
  `;
}

// ── Sheets: all programs, every disk, what is not reported ──────────────────────────────────

const SORT_KEYS = {
  cpu: (p) => p.wholeCpuPct ?? p.cpu_pct ?? 0,
  memory: (p) => p.memory || 0,
  gpu_memory: (p) => p.gpuMemBytes || 0,
};

function AllProgramsSheet({ procs, limit, sys, sort, sorts, onSort, onOpen, onClose }) {
  // Until the node answers for a new sort, the rows already here are put in that order, so the
  // list never blanks out.
  const key = SORT_KEYS[sort] || SORT_KEYS.cpu;
  const rows = Array.isArray(procs)
    ? procs
        .filter((r) => r && r.name)
        .map((r) => describeProgram(r, sys))
        .sort((a, b) => key(b) - key(a))
    : null;
  return html`
    <${Sheet} title="All programs" className="tall ov-all-sheet" onClose=${onClose}>
      ${sorts.length > 1
        ? html`
            <${Choices}
              className="seg ov-sort"
              aria-label="Sort by"
              value=${sort}
              onChange=${onSort}
              options=${sorts.map((s) => ({ value: s.id, label: s.label }))}
            />
          `
        : null}
      <div class="list ov-all-list">
        ${rows === null
          ? html`
              <div class="row off">
                <span class="body"><span class="sub">Checking…</span></span>
              </div>
            `
          : rows.length === 0
            ? html`
                <div class="row off">
                  <span class="body"><span class="sub">Nothing is running.</span></span>
                </div>
              `
            : rows.map(
                (prog) => html`
                  <button type="button" class="row" key=${programKey(prog)} onClick=${() => onOpen(prog)}>
                    <span class="row-pair">
                      <span class="body">
                        <span class="title proc-title">
                          <span class="proc-name" title=${prog.name}><${MachineName} name=${prog.name} /></span>
                          ${prog.count > 1 ? html`<span class="proc-count">× ${prog.count}</span>` : null}
                        </span>
                      </span>
                      <span class="ov-figure">${programFigure(prog, sort)}</span>
                    </span>
                  </button>
                `,
              )}
        ${rows?.length >= limit ? html`<div class="row off"><span class="body"><span class="sub">The top ${rows.length}.</span></span></div>` : null}
      </div>
      <div class="actions">
        <button type="button" class="btn full" onClick=${onClose}>Close</button>
      </div>
    <//>
  `;
}

function DisksSheet({ machine, sys, technical, onClose }) {
  const rows = allDiskRows(sys, { technical });
  return html`
    <${Sheet} title=${`Storage on ${shortName(machine.name)}`} onClose=${onClose}>
      <div class="ov-rows">
        <div class="ov-capacity">
          ${rows.map((row) => html`<${CapacityLine} key=${row.id} line=${row} />`)}
        </div>
      </div>
      <div class="actions">
        <button type="button" class="btn full" onClick=${onClose}>Close</button>
      </div>
    <//>
  `;
}

function NotReportedSheet({ machine, items, technical, onClose }) {
  return html`
    <${Sheet} title=${`What ${shortName(machine.name)} does not report`} onClose=${onClose}>
      <div class="list">
        ${items.map(
          (item) => html`
            <div class="row ov-unreported-item" key=${item.part}>
              <span class="body">
                <span class="title">${item.title}</span>
                <span class="sub wrap">${item.sentence}</span>
                ${technical
                  ? html`<span class="sub wrap mono">${[item.part, item.reason, item.tech].filter(Boolean).join(', ')}</span>`
                  : null}
              </span>
            </div>
          `,
        )}
      </div>
      <div class="actions">
        <button type="button" class="btn full" onClick=${onClose}>Close</button>
      </div>
    <//>
  `;
}

// ── Rows ──────────────────────────────────────────────────────────────────────────────────────

function TechLabel({ text }) {
  return text ? html` <span class="mono dim">${text}</span>` : null;
}

/** Something the machine is doing: a large figure, its temperature, and the line it is the end of. */
function LoadDial({ line, samples, windowMs, now, technical }) {
  return html`
    <div class=${line.amber ? 'ov-line ov-dial warn' : 'ov-line ov-dial'} id=${`ov-line-${line.id}`} role="img" aria-label=${line.aria}>
      <span class="ov-label" title=${line.label}>${line.label}<${TechLabel} text=${technical && line.techLabel} /></span>
      <span class="ov-reading">
        <span class="ov-value">${line.value}</span>
        ${line.aside ? html` <span class="ov-aside">${line.aside}</span>` : null}
      </span>
      ${samples ? html`<${Trace} samples=${samples} amber=${line.amber} windowMs=${windowMs} nowMs=${now} />` : null}
      ${line.tech ? html`<span class="ov-tech">${line.tech}</span>` : null}
    </div>
  `;
}

/** How full something is, or a plain fact beside it: name, bar and value on one line. */
function CapacityLine({ line, technical = false }) {
  const aria = line.aria || `${line.label}, ${line.value}`;
  return html`
    <div class=${line.amber || line.look ? 'ov-line ov-full warn' : 'ov-line ov-full'} id=${`ov-line-${line.id}`} role="img" aria-label=${aria}>
      <span class="ov-label" title=${line.label}>${line.label}<${TechLabel} text=${technical && line.techLabel} /></span>
      ${Number.isFinite(line.pct)
        ? html`<${Meter} value=${line.pct} level=${line.amber || line.look ? 'warn' : ''} ease=${true} />`
        : null}
      <span class="ov-value">${[line.value, line.aside].filter(Boolean).join(', ')}</span>
      ${line.note || line.tech
        ? html`
            <span class="ov-note">
              ${line.note || null}${line.tech ? html`<span class="ov-tech">${line.tech}</span>` : null}
            </span>
          `
        : null}
    </div>
  `;
}

/** The readings of a machine: what it is doing above, how full it is below. */
function Readings({ blocks, machineName, technical, stale, onOpenDisks }) {
  const lines = blocks.flatMap((b) => b.lines);
  const isDial = (l) => l.kind === 'trace' || l.id === 'cpu' || l.id.endsWith(':load');
  const dials = lines.filter(isDial);
  const rest = lines.filter((l) => !isDial(l));
  const now = Date.now();
  const series = dials.map((l) => (l.series ? loadHistory.get(machineName, l.series, now) : null));
  const windowMs = traceSpan(series, now);
  return html`
    <div class=${stale ? 'list ov-rows stale-values' : 'list ov-rows'}>
      ${dials.length > 0
        ? html`
            <div class="ov-dials">
              ${dials.map(
                (line, i) => html`
                  <${LoadDial}
                    key=${line.id}
                    line=${line}
                    samples=${series[i]}
                    windowMs=${windowMs}
                    now=${now}
                    technical=${technical}
                  />
                `,
              )}
            </div>
          `
        : null}
      ${rest.length > 0
        ? html`
            <div class="ov-capacity">
              ${rest.map((line) =>
                line.kind === 'link'
                  ? html`
                      <button type="button" class="ov-more" key=${line.id} onClick=${onOpenDisks}>
                        <span class="ov-label">${line.label}</span>
                        <span class="chev" aria-hidden="true">›</span>
                      </button>
                    `
                  : html`<${CapacityLine} key=${line.id} line=${line} technical=${technical} />`,
              )}
            </div>
          `
        : null}
    </div>
  `;
}

/** The place the readings will take, while the machine has not answered yet. */
function ReadingsPlaceholder({ machineName }) {
  return html`
    <div class="list ov-waiting">
      <div class="ov-dials" aria-hidden="true">
        <div class="ov-line ov-dial">
          <span class="ov-label">Processor</span>
          <span class="ov-reading"></span>
          <${Trace} samples=${[]} />
        </div>
      </div>
      <div class="ov-capacity" aria-hidden="true">
        ${['Memory', 'Storage'].map(
          (label) => html`
            <div class="ov-line ov-full" key=${label}>
              <span class="ov-label">${label}</span>
              <${Meter} value=${0} level="" />
              <span class="ov-value"></span>
            </div>
          `,
        )}
      </div>
      <p class="ov-waiting-words" role="status">Checking ${machineName}…</p>
    </div>
  `;
}

function ProgramRow({ prog, cols, sort, canSwipeStop, leaving, onOpen }) {
  const cells = programCells(prog);
  const row = html`
    <button
      type="button"
      class=${leaving ? 'row ov-prog leaving' : 'row ov-prog'}
      onClick=${() => onOpen(prog, 'detail')}
    >
      <span class="row-pair">
        <span class="body">
          <span class="title proc-title">
            <span class="proc-name" title=${prog.name}><${MachineName} name=${prog.name} /></span>
            ${prog.count > 1 ? html`<span class="proc-count">× ${prog.count}</span>` : null}
          </span>
        </span>
        <span class="ov-figure">${prog.primaryText}</span>
      </span>
      ${cols.map(
        (col) => html`
          <span class=${col === sort ? 'ov-cell sorted' : 'ov-cell'} key=${col} data-col=${col}>${cells[col] ?? ''}</span>
        `,
      )}
      <span class="chev" aria-hidden="true">›</span>
    </button>
  `;
  if (!canSwipeStop) return row;
  return html`
    <${SwipeRow}
      actions=${[{ label: 'Stop', tone: 'danger', onAction: () => onOpen(prog, 'confirm') }]}
    >
      ${row}
    <//>
  `;
}

// ── About ────────────────────────────────────────────────────────────────────────────────────

/** What a machine is, as [term, value] pairs; only what it reported, or what was last known. */
function machineFacts(machine, sys, technical) {
  const os = sys?.os || null;
  const family = os?.family || machine.os || null;
  const system = [os?.name || (family ? osLabel(family) : null), os?.version].filter(Boolean).join(' ');
  const cores = Number.isFinite(sys?.cpu?.cores) && sys.cpu.cores > 0 ? sys.cpu.cores : null;
  const cards = reportableGpus(sys).map((gpu) => (typeof gpu.name === 'string' ? gpu.name.trim() : ''))
    // A chip that is both is one fact.
    .filter((name) => name && name !== sys?.cpu?.model);
  const arch = os?.arch || machine.arch || null;
  return [
    [technical ? 'cpu' : 'Processor', [sys?.cpu?.model, cores ? `${cores} ${cores === 1 ? 'core' : 'cores'}` : null]],
    [technical ? 'gpu' : 'Graphics', cards],
    [
      technical ? 'system' : 'System',
      technical ? [system, os?.kernel ? `kernel ${os.kernel}` : null, arch] : [system],
    ],
    [
      technical ? 'legion' : 'Legion',
      [
        machine.version
          ? technical && machine.build
            ? `${machine.version} (${String(machine.build).slice(0, 12)})`
            : machine.version
          : null,
      ],
    ],
  ]
    .map(([term, parts]) => [term, parts.filter(Boolean).join(', ')])
    .filter(([, value]) => value);
}

function AboutSection({ facts, busyWith = [], notReported = null, technical, onOpenNotReported = null }) {
  if (facts.length === 0 && busyWith.length === 0 && !notReported) return null;
  return html`
    <h2 class="label">About</h2>
    <dl class=${technical ? 'ov-facts mono' : 'ov-facts'}>
      ${busyWith.length > 0
        ? html`
            <dt>${technical ? 'busy' : 'Busy with'}</dt>
            <dd class="allows-lines">${busyWith.map((line, i) => html`<span key=${i}>${line}</span>`)}</dd>
          `
        : null}
      ${facts.map(([term, value]) => html`<dt key=${`t-${term}`}>${term}</dt><dd key=${`d-${term}`}>${value}</dd>`)}
    </dl>
    ${notReported
      ? html`
          <button type="button" class="ov-unreported" onClick=${onOpenNotReported}>
            <span class="ov-unreported-term">Not reported</span>
            <span class="ov-unreported-words">${notReported}</span>
            <span class="chev" aria-hidden="true">›</span>
          </button>
        `
      : null}
  `;
}

// ── Overview tab ─────────────────────────────────────────────────────────────────────────────

export function OverviewTab({
  machine,
  nodeInfo,
  link,
  capsStore = null,
  allowedSet,
  technical,
  wide,
  away,
  onRegisterRefresh = null,
  onStopJob,
  onRefreshFleet,
  onUpdateMachineSys,
}) {
  const [, setCapsRev] = useState(0);
  const [liveSys, setLiveSys] = useState(() => machine.sys || null);
  const [procsState, setProcsState] = useLastSaid(lastPrograms, machine.name, null); // { rows, sort, limit, at }
  const openedAtRef = useRef(0);
  const [procsFailed, setProcsFailed] = useState(false);
  const [liveJobs, setLiveJobs] = useState(null);
  const [power, setPower] = useState(null); // { pending, fetchedAt }
  const [infoError, setInfoError] = useState(null);
  const [capsError, setCapsError] = useState(null);
  const [stale, setStale] = useState(false);
  const [mode, setMode] = useState('live');
  const [catchingUp, setCatchingUp] = useState(false);
  const [lastFreshAt, setLastFreshAt] = useState(0);
  const [streaks, setStreaks] = useState(() => new Map());
  const [selected, setSelected] = useState(null); // { prog, startAt }
  const [allOpen, setAllOpen] = useState(false);
  const [allSort, setAllSort] = useState('cpu');
  const [tableSort, setTableSort] = useState('cpu');
  const [sheet, setSheet] = useState(null); // 'disks' | 'unreported'
  const [leaving, setLeaving] = useState(() => new Set());
  const [twoCol, setTwoCol] = useState(false);
  const [stripShown, setStripShown] = useState(false);
  const [act, stopNotice] = useAction(technical);
  const pollerRef = useRef(null);
  const rootRef = useRef(null);
  const liveSysRef = useRef(liveSys);
  const liveSysOwnerRef = useRef(machine.name);
  const streaksRef = useRef(streaks);
  const procsParamsRef = useRef({ limit: OVERVIEW_PROCS_LIMIT, sort: 'cpu' });
  const firstPaintRef = useRef(true);
  const on = targetFor(machine.name, nodeInfo?.node);
  const access = overviewAccess(capsStore, machine.name, allowedSet);
  // Until the machine's tools are known the poller runs anyway: its ticks ask for them first, retry
  // under backoff when that fails, and let cached values go stale instead of looking live.
  const pollable = !access.known || access.info || (access.procs && access.groupProcs);

  useEffect(() => {
    if (!capsStore || !machine?.reachable || !machine?.name) return undefined;
    const unsub = capsStore.subscribe(() => setCapsRev((n) => n + 1));
    capsStore.ensure(machine.name).catch(() => {});
    return unsub;
  }, [capsStore, machine?.name, machine?.reachable]);

  useEffect(() => {
    // Values never cross from one machine to another, even if this view is reused for the next.
    const own = liveSysOwnerRef.current === machine.name ? liveSysRef.current : null;
    liveSysOwnerRef.current = machine.name;
    const next = machine.sys ? mergeSysInfo(own, machine.sys, null) : own;
    liveSysRef.current = next || null;
    setLiveSys(next || null);
  }, [machine.name, machine.sys]);

  // What the program list asks for: the All programs sheet's sort and 30 rows while it is open,
  // the table's sort on wide, otherwise the 12 busiest by processor.
  useEffect(() => {
    procsParamsRef.current = allOpen
      ? { limit: ALL_PROGRAMS_LIMIT, sort: allSort }
      : { limit: OVERVIEW_PROCS_LIMIT, sort: twoCol ? tableSort : 'cpu' };
  }, [allOpen, allSort, tableSort, twoCol]);

  // Two columns when the Overview is 680 px or wider (the CSS container query draws them; this
  // only decides the program order and which sort the node is asked for).
  const drawsRows = Boolean(machine.reachable) && !(machine.status === 'asking' || machine.asking);
  useLayoutEffect(() => {
    const el = rootRef.current;
    if (!el || typeof ResizeObserver !== 'function') return undefined;
    const measure = () => setTwoCol(el.clientWidth >= TWO_COLUMN_MIN_PX);
    measure();
    const ro = new ResizeObserver(measure);
    ro.observe(el);
    return () => ro.disconnect();
  }, [drawsRows]);

  useEffect(() => {
    openedAtRef.current = Date.now();
    setProcsFailed(false);
    setLiveJobs(null);
    setPower(null);
    setInfoError(null);
    setCapsError(null);
    setSelected(null);
    setAllOpen(false);
    setSheet(null);
    setStale(false);
    setMode('live');
    setCatchingUp(false);
    streaksRef.current = new Map();
    setStreaks(streaksRef.current);
    if (!machine.reachable || !link || !pollable) return undefined;

    let mounted = true;
    const attention = createAttentionTracker();
    attention.start();

    const call = (tool, args, opts = {}) =>
      capsStore
        ? callWithTimeout(capsStore, tool, args, { on, ...opts }, READ_TIMEOUT_MS)
        : callWithTimeout(link, tool, args, { on, signal: opts.signal }, READ_TIMEOUT_MS).then((value) => ({ value, dropped: [] }));

    const poller = createOverviewPoller({
      isVisible: () => isForegroundVisible(link),
      lastInputAt: () => attention.lastInputAt(),
      onStaleChange(nextStale) {
        if (mounted) setStale(nextStale);
      },
      onModeChange(nextMode) {
        if (mounted) setMode(nextMode);
      },
      onCatchUpChange(next) {
        if (mounted) setCatchingUp(next);
      },
      onRepeatedFailure() {
        if (typeof onRefreshFleet === 'function') onRefreshFleet();
      },
      async fetchTick(plan, { signal }) {
        if (capsStore && !capsStore.isKnown(machine.name)) {
          try {
            await capsStore.ensure(machine.name, { signal });
          } catch (err) {
            if (mounted && !signal?.aborted && err?.code !== 'cancelled') setCapsError(err);
            return false;
          }
          if (!mounted) return false;
          setCapsError(null);
        }
        const now = overviewAccess(capsStore, machine.name, allowedSet);
        const tasks = [];
        const kinds = [];
        if (now.info) {
          kinds.push('info');
          tasks.push(
            call('sys.info', plan.infoParts ? { parts: plan.infoParts } : {}, { optional: ['parts'], signal }),
          );
        }
        const params = procsParamsRef.current;
        if (now.procs && now.groupProcs) {
          kinds.push('procs');
          tasks.push(
            call(
              'sys.procs',
              { group: true, limit: params.limit, sort: params.sort },
              { optional: ['sort'], signal },
            ),
          );
        }
        if (plan.jobs && now.jobs) {
          kinds.push('jobs');
          tasks.push(call('job.list', { state: 'running', limit: RUNNING_JOBS_LIMIT }, { optional: ['limit'], signal }));
        }
        if (plan.power && now.power) {
          kinds.push('power');
          tasks.push(call('power.status', {}, { signal }));
        }
        if (tasks.length === 0) return false;
        const settled = await Promise.allSettled(tasks);
        if (!mounted || signal?.aborted) return false;

        // Fresh means the machine's own figures answered: when sys.info was asked, only its answer
        // counts, so a program list that still arrives cannot make frozen rows look live.
        let infoOk = false;
        let procsOk = false;
        const at = Date.now();
        const gapMs = 3 * (poller.currentMode() === 'relaxed' ? OVERVIEW_RELAXED_MS : OVERVIEW_POLL_MS);
        settled.forEach((res, i) => {
          const kind = kinds[i];
          if (kind === 'info') {
            if (res.status === 'fulfilled' && res.value?.value) {
              infoOk = true;
              const reply = res.value.value;
              const asked = plan.infoParts && !(res.value.dropped || []).includes('parts') ? plan.infoParts : null;
              streaksRef.current = nextTimedOutStreaks(streaksRef.current, reply.unreported, asked || ALL_SECTIONS);
              const merged = mergeSysInfo(liveSysRef.current, reply, asked, {
                carry: transientParts(reply.unreported, streaksRef.current),
              });
              liveSysRef.current = merged;
              recordLoad(loadHistory, machine.name, reply, { at, gapMs, seen: merged });
              setLiveSys(merged);
              setStreaks(streaksRef.current);
              setInfoError(null);
              if (typeof onUpdateMachineSys === 'function') onUpdateMachineSys(machine.name, merged);
            } else if (res.status === 'rejected' && res.reason?.code !== 'cancelled') {
              setInfoError(res.reason);
            }
          } else if (kind === 'procs') {
            if (res.status === 'fulfilled' && Array.isArray(res.value?.value?.procs)) {
              procsOk = true;
              setProcsState({ rows: res.value.value.procs, sort: params.sort, limit: params.limit, at: Date.now() });
              setProcsFailed(false);
              setLeaving(new Set());
            } else if (res.status === 'rejected') {
              setProcsFailed(true);
            }
          } else if (kind === 'jobs') {
            if (res.status === 'fulfilled' && Array.isArray(res.value?.value?.jobs)) {
              setLiveJobs(res.value.value.jobs.filter((j) => j.state === 'running' || j.state === 'starting'));
            }
          } else if (kind === 'power') {
            if (res.status === 'fulfilled' && res.value?.value) {
              setPower({ pending: res.value.value.pending || null, fetchedAt: at });
            }
          }
        });
        const fresh = kinds.includes('info') ? infoOk : procsOk;
        if (fresh) setLastFreshAt(at);
        return fresh;
      },
    });
    pollerRef.current = poller;
    poller.start({ immediate: true });

    const unsubInput = attention.subscribe(() => poller.noteInput());
    const unsubVis = subscribeForegroundVisibility(link, () => poller.onVisibilityChange());
    return () => {
      mounted = false;
      poller.stop();
      pollerRef.current = null;
      unsubInput();
      unsubVis();
      attention.stop();
    };
  }, [machine.name, machine.reachable, link, capsStore, on, pollable]);

  useEffect(() => {
    publishStatus(machine.name, { stale, mode, lastFreshAt, sys: liveSys });
  }, [machine.name, stale, mode, lastFreshAt, liveSys]);
  // The other tabs show the machine's state too, and nothing keeps these values fresh there.
  useEffect(() => () => publishStatus(machine.name, null), [machine.name]);

  // The All programs sheet asks at once when it opens and when its sort changes.
  useEffect(() => {
    if (allOpen && pollerRef.current) pollerRef.current.refreshNow({ full: false });
  }, [allOpen, allSort]);

  useEffect(() => {
    if (twoCol && pollerRef.current && procsState && procsState.sort !== tableSort) {
      pollerRef.current.refreshNow({ full: false });
    }
  }, [tableSort]);

  useEffect(() => {
    if (typeof onRegisterRefresh !== 'function' || wide) return undefined;
    return onRegisterRefresh(async () => {
      await Promise.all([
        pollerRef.current ? pollerRef.current.refreshNow({ full: true }) : Promise.resolve(),
        onRefreshFleet ? onRefreshFleet() : Promise.resolve(),
      ]);
    });
  }, [onRegisterRefresh, wide, onRefreshFleet, machine.name, machine.reachable]);

  const sys = liveSys || machine.sys || null;
  const blocks = machine.reachable ? buildOverviewRows(sys, { technical }) : [];
  const strip = attentionItems(blocks);
  const stripText = formatAttentionStrip(strip);

  // The attention strip fades in when it appears later, never on the first paint.
  useLayoutEffect(() => {
    if (!stripText) {
      setStripShown(false);
      return;
    }
    if (firstPaintRef.current || prefersReducedMotion()) {
      setStripShown(true);
      return;
    }
    const id = requestAnimationFrame(() => setStripShown(true));
    return () => cancelAnimationFrame(id);
  }, [Boolean(stripText)]);

  useEffect(() => {
    firstPaintRef.current = false;
  }, []);

  const statusNow = useNow(stale && mode !== 'paused', link);
  // The head of a phone says "Not reachable".
  const saidWhy = Boolean(useCutOff()) || machine.unanswered;
  const isHeard = !machine.unanswered;
  useEffect(() => {
    if (isHeard && stale) pollerRef.current?.refreshNow({ full: true });
  }, [isHeard]);

  const facts = machineFacts(machine, sys, technical);

  if ((machine.status === 'asking' || machine.asking) && !machine.unanswered) {
    return html`
      <div class="overview">
        ${wide ? null : html`<p class="ov-status"></p>`}
        <${ReadingsPlaceholder} machineName=${machine.name} />
      </div>
    `;
  }

  if (away) {
    return html`
      <div class="overview">
        ${away}
        <${AboutSection} facts=${facts} technical=${technical} />
      </div>
    `;
  }

  const capsEntry = capsStore && machine?.name ? capsStore.get(machine.name) : null;
  const missingFeatures = capsStore && machine?.name ? capsStore.missingFeatures(machine.name) : [];
  const canKill = access.kill && access.killTargets;
  const procRows = procsState?.rows || null;
  const isFromBefore = procsState?.at < openedAtRef.current && Date.now() - procsState.at > OLD_ROWS_MS;
  const showPrograms = access.procsDenied || (access.procs && access.groupProcs && Boolean(sys || procRows));
  const tableOrder = twoCol;
  let busyPrograms = selectBusyPrograms(procRows || [], sys, { order: 'figure' });
  if (tableOrder) {
    const key = SORT_KEYS[tableSort] || SORT_KEYS.cpu;
    busyPrograms = [...busyPrograms].sort((a, b) => key(b) - key(a));
  }
  const cols = TABLE_COLUMNS.filter(
    (c) => c.id === 'cpu' || busyPrograms.some((p) => programCells(p)[c.id] !== null),
  ).map((c) => c.id);
  const gpuMemoryKnown =
    (Array.isArray(sys?.gpus) && sys.gpus.some((g) => Number.isFinite(g?.memory_used))) ||
    (procRows || []).some((r) => Number.isFinite(r?.gpu_memory) && r.gpu_memory > 0);
  const sorts = SORTS.filter((s) => s.id !== 'gpu_memory' || gpuMemoryKnown);

  const snapshotJobs = Array.isArray(machine.jobs)
    ? machine.jobs.filter((j) => j.state === 'running' || j.state === 'starting')
    : [];
  const jobsSource = !access.known ? snapshotJobs : access.jobs ? liveJobs ?? snapshotJobs : [];
  const unreported = describeUnreported(sys, { machine: machine.name, timedOutStreaks: streaks });
  const notReportedLine = sys && !access.infoDenied ? formatNotReportedLine(unreported) : null;
  // Both read it, each at its own times. The later answer counts.
  const powerAt = Math.max(power?.fetchedAt || 0, machine.power?.at || 0);
  const pendingPower = powerAt === power?.fetchedAt ? power.pending : machine.power?.pending;
  const pendingText = pendingPower ? formatPendingPower(pendingPower, { fetchedAt: powerAt, nowMs: Date.now() }) : null;

  const paused = mode === 'paused';
  const showStale = stale && !paused;
  // A sealed connection refused is about the route, not the machine: say so even over cached values.
  const sealError = [infoError, capsError].find((e) => e && isSealRefusal(e)) || null;
  // Paused, stale, or catching up after a pause: the values on screen are old until an answer comes.
  const oldValues = showStale || paused || catchingUp;
  // Jobs have their own list; what else keeps the machine busy is a fact about it.
  const busyWith = (Array.isArray(machine.busyReasons) ? machine.busyReasons : [])
    .filter((reason) => reason?.source !== 'job' || jobsSource.length === 0)
    .map(technical ? formatBusyReasonLine : busyReasonLabel)
    .filter(Boolean);
  const statusLine = paused ? pausedWords() : showStale && sys ? formatStaleLine(machineHeardAt(machine, { freshAt: lastFreshAt }), statusNow, { saidWhy }) : null;

  function openProgram(prog, startAt = 'detail') {
    setSelected({ prog, startAt });
  }

  function onProgramStopped(prog) {
    setLeaving((prev) => new Set(prev).add(programKey(prog)));
    pollerRef.current?.refreshNow({ full: true });
  }

  function jumpToAttention() {
    const first = strip[0];
    if (!first) return;
    const el = rootRef.current?.querySelector(`#ov-line-${CSS.escape(first.id)}`);
    if (!el) return;
    el.scrollIntoView({ block: 'center', behavior: prefersReducedMotion() ? 'auto' : 'smooth' });
    if (!prefersReducedMotion()) {
      el.classList.remove('pulse');
      void el.offsetWidth;
      el.classList.add('pulse');
      el.addEventListener('animationend', () => el.classList.remove('pulse'), { once: true });
    }
  }

  const nowSection = html`
    ${wide ? null : html`<p class="ov-status" role=${statusLine ? 'status' : undefined}>${statusLine}</p>`}
    ${stripText
      ? html`
          <button
            type="button"
            class=${stripShown ? 'ov-strip shown' : 'ov-strip'}
            onClick=${jumpToAttention}
          >
            <span class="ov-strip-mark" aria-hidden="true">
              <svg viewBox="0 0 24 24" focusable="false">
                <circle cx="12" cy="12" r="9" />
                <path d="M12 7.6v5" />
                <path d="M12 16.4h.01" />
              </svg>
            </span>
            <span class="ov-strip-text">${stripText}</span>
          </button>
        `
      : null}
    ${pendingText
      ? html`
          <a
            class="ov-pending"
            href=${routeHref({ section: 'machines', machine: machine.name, tab: 'power' })}
          >
            <span>${pendingText}</span>
            <span class="chev" aria-hidden="true">›</span>
          </a>
        `
      : null}
    ${sealError && sys ? html`<${Notice} error=${sealError} technical=${technical} />` : null}
    ${access.infoDenied
      ? html`
          <div class="notice neutral" role="status">
            <strong>This device may not see how ${machine.name} is doing.</strong>
            <span>Its role on ${machine.name} does not include system information.</span>
          </div>
        `
      : blocks.length > 0
        ? html`
            <${Readings}
              blocks=${blocks}
              machineName=${machine.name}
              technical=${technical}
              stale=${oldValues}
              onOpenDisks=${() => setSheet('disks')}
            />
          `
        : sys
          ? null
          : infoError || capsError
            ? html`<${UnreadNotice} error=${infoError || capsError} technical=${technical} alone=${true} onRetry=${() => pollerRef.current?.refreshNow({ full: true })} />`
            : html`<${ReadingsPlaceholder} machineName=${machine.name} />`}
  `;

  const programsSection = showPrograms
    ? html`
        <h2 class="label ov-using-label">Using it now</h2>
        ${access.procsDenied
          ? html`
              <p class="ov-nothing">This device may not see what is running on ${machine.name}.</p>
            `
          : html`
              <div class=${`list ov-programs${procsFailed || paused || catchingUp || isFromBefore ? ' stale-values' : ''}`}>
                ${procRows !== null && busyPrograms.length > 0
                  ? html`
                      <div class="ov-thead" role="presentation">
                        <span class="ov-thead-name"></span>
                        ${TABLE_COLUMNS.filter((c) => cols.includes(c.id)).map(
                          (c) => html`
                            <button
                              type="button"
                              key=${c.id}
                              class="ov-th"
                              data-col=${c.id}
                              aria-pressed=${tableSort === c.id ? 'true' : 'false'}
                              aria-label=${`Sort by ${c.name || c.label}`}
                              onClick=${() => setTableSort(c.id)}
                            >
                              ${c.label}
                            </button>
                          `,
                        )}
                      </div>
                    `
                  : null}
                ${procRows === null
                  ? html`<p class="ov-nothing late">${procsFailed ? 'This could not be read.' : 'Checking…'}</p>`
                  : busyPrograms.length === 0
                    ? html`<p class="ov-nothing">Nothing much is running.</p>`
                    : busyPrograms.map(
                        (prog) => html`
                          <${ProgramRow}
                            key=${programKey(prog)}
                            prog=${prog}
                            cols=${cols}
                            sort=${tableSort}
                            leaving=${leaving.has(programKey(prog))}
                            canSwipeStop=${!wide && canKill && !prog.protection && stopSnapshot(prog).targets.length > 0}
                            onOpen=${openProgram}
                          />
                        `,
                      )}
                ${procRows !== null
                  ? html`
                      <button type="button" class="row ov-all-row" onClick=${() => setAllOpen(true)}>
                        <span class="body"><span class="title">All programs</span></span>
                        <span class="chev" aria-hidden="true">›</span>
                      </button>
                    `
                  : null}
              </div>
            `}
      `
    : null;

  // The programs above it are given a moment, so that a Stop is not pushed from under a finger.
  const waitsForPrograms = showPrograms && !access.procsDenied && procRows === null && !procsFailed;
  const jobsSection =
    jobsSource.length > 0 || stopNotice
      ? html`
          <h2 class=${waitsForPrograms ? 'label late' : 'label'}>Running now</h2>
          ${stopNotice}
          <div class=${waitsForPrograms ? 'list late' : 'list'}>
            ${jobsSource.map(
              (job) => html`
                <${ActivityRow}
                  key=${job.id}
                  job=${{ ...job, machine: machine.name }}
                  href=${routeHref({
                    section: 'machines',
                    machine: machine.name,
                    tab: 'activity',
                    jobId: job.id,
                  })}
                  includeMachine=${false}
                  technical=${technical}
                  canCancel=${access.cancel}
                  hasTwin=${jobsSource.some((other) => other.id !== job.id && jobTitle(other, technical) === jobTitle(job, technical))}
                  onStop=${(j) =>
                    act(async () => {
                      await onStopJob(j);
                      pollerRef.current?.refreshNow({ full: true });
                    }, notStopped(j, machine.name, technical))}
                />
              `,
            )}
          </div>
        `
      : null;

  const selectedProgram = selected
    ? (procRows || [])
        .map((r) => describeProgram(r, sys))
        .find((p) => programKey(p) === programKey(selected.prog)) || selected.prog
    : null;

  return html`
    <div class="overview" ref=${rootRef}>
      ${missingFeatures.length > 0
        ? html`
            <${OlderMachineNote}
              machine=${machine.name}
              version=${capsEntry?.version || machine.version || null}
              build=${capsEntry?.build || machine.build || null}
              missing=${missingFeatures}
              technical=${technical}
            />
          `
        : null}
      <div class="ov-wrap">
        <div class=${showPrograms ? 'ov-grid has-programs' : 'ov-grid'}>
          <div class="ov-col ov-col-now">${nowSection}</div>
          <div class="ov-col ov-col-side">${programsSection}${jobsSection}</div>
          <div class="ov-col ov-col-about">
            <${AboutSection}
              facts=${facts}
              busyWith=${wide && !technical ? [] : busyWith}
              notReported=${notReportedLine}
              technical=${technical}
              onOpenNotReported=${() => setSheet('unreported')}
            />
          </div>
        </div>
      </div>

      ${selected
        ? html`
            <${ProgramSheet}
              key=${programKey(selected.prog)}
              program=${selectedProgram}
              machine=${machine}
              on=${on}
              link=${link}
              capsStore=${capsStore}
              canKill=${canKill}
              technical=${technical}
              osFamily=${sys?.os?.family || null}
              startAt=${selected.startAt}
              onStopped=${onProgramStopped}
              onClose=${() => setSelected(null)}
            />
          `
        : allOpen
          ? html`
              <${AllProgramsSheet}
                procs=${procsState ? procsState.rows : null}
                limit=${procsState?.limit}
                sys=${sys}
                sort=${allSort}
                sorts=${sorts}
                onSort=${setAllSort}
                onOpen=${(prog) => openProgram(prog, 'detail')}
                onClose=${() => setAllOpen(false)}
              />
            `
          : sheet === 'disks'
            ? html`<${DisksSheet} machine=${machine} sys=${sys} technical=${technical} onClose=${() => setSheet(null)} />`
            : sheet === 'unreported'
              ? html`
                  <${NotReportedSheet}
                    machine=${machine}
                    items=${unreported}
                    technical=${technical}
                    onClose=${() => setSheet(null)}
                  />
                `
              : null}
    </div>
  `;
}
