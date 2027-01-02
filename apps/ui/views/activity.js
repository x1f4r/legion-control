// Activity: what runs now with its progress, then the past as a quiet list by day, and the page of
// one job. Jobs of every machine and this device's own downloads and uploads share one list.

import { html, useEffect, useMemo, useRef, useState } from '../vendor/preact-htm.js';
import { Icon } from '../icons.js';
import { canAskAgain, ConfirmButton, Empty, Loading, Notice, Output, ProgressBar, UnreadNotice, useAskAgain, useCutOff } from './common.js';
import { FileName, FileNameList, FileNameSingle, PaneName } from './file-name.js';
import { failedTitle, keepState, sayLate, useLastSaid } from './kept.js';
import { SplitView } from './split-view.js';
import {
  awayReasons,
  combineActivity,
  deviceTransferProblem,
  formatActivityDuration,
  formatClock,
  formatDeviceTransferTitle,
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
  isActiveJob,
  jobDurationSeconds,
  transferProgressPct,
  transferProgressWord,
} from '../lib/activity.js';
import { ACTION_TIMEOUT_MS, callWithTimeout, DETAIL_TIMEOUT_MS, READ_TIMEOUT_MS } from '../lib/fleet.js';
import { plainErrorMessage } from '../lib/errors.js';
import { baseFileName, revealLabel } from '../lib/files.js';
import { formatBytes, formatElapsed, joinNames, shortName } from '../lib/format.js';
import { isForegroundVisible, subscribeForegroundVisibility } from '../lib/resume.js';
import { routeHref } from '../lib/route.js';
import { isSourceGone } from '../lib/share.js';

// How many past jobs each machine is asked for, and for how many more with each "Show older".
const LIST_LIMITS = [50, 200, 500];
// The filter is there only for a list too long to read at a glance.
const FILTER_FROM = 12;
const TRANSFER_POLL_MS = 1000;
const COMMAND_POLL_MS = 4000;
const DETAIL_POLL_MS = 700;
const DETAIL_RETRY_MS = 3000;
// The newest lines come first; what is before them waits behind "Show earlier".
const LOG_TAIL_LINES = 500;
const LOG_PAGE_BYTES = 65_536;
const LOG_PAGES_PER_POLL = 16;
/** How long a slower machine may still change which item a wide window opens with. */
const SETTLE_MS = 700;
const NO_ANSWERS = {};
/** The filter, and how far back the list goes. */
const view = keepState();
const lastAnswers = new Map();

const jobKey = (job) => `${job.machine || ''}:${job.id}`;

function targetFor(machineName, nodeName) {
  return machineName || nodeName || undefined;
}

// Seconds a job has been running, counting along while the page is seen.
function useElapsed(since, running) {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (!running) return undefined;
    setNow(Date.now());
    const timer = window.setInterval(() => {
      if (document.visibilityState === 'visible') setNow(Date.now());
    }, 1000);
    return () => window.clearInterval(timer);
  }, [since, running]);
  const start = Date.parse(since || '');
  return Number.isFinite(start) ? Math.max(0, (now - start) / 1000) : null;
}

function Elapsed({ since }) {
  const seconds = useElapsed(since, true);
  return seconds == null ? 'Running' : formatElapsed(seconds);
}

/**
 * Reloads a job list while something on it runs, so progress and the final state stay current:
 * every second for a transfer, and every few seconds for a command while the page is seen. Stops
 * while the app is suspended (hidden or in the background). On the way back the app reads the whole
 * screen again, so this only goes on counting. `key` restarts the timer when the list's scope changes.
 */
export function useLiveTransferPolling(jobs, link, reload, key = '') {
  const reloadRef = useRef(reload);
  reloadRef.current = reload;
  const live = useMemo(() => {
    const active = (jobs || []).filter(isActiveJob);
    if (active.some((j) => j.kind === 'transfer')) return 'transfer';
    return active.length > 0 ? 'command' : '';
  }, [jobs]);

  useEffect(() => {
    if (!live) return undefined;
    const canPoll = () => (live === 'transfer' ? !link?.isAppSuspended?.() : isForegroundVisible(link));
    let timer = null;
    const stopTimer = () => {
      window.clearInterval(timer);
      timer = null;
    };
    const startTimer = () => {
      if (timer !== null || !canPoll()) return;
      timer = window.setInterval(
        () => {
          if (canPoll()) reloadRef.current();
          else stopTimer();
        },
        live === 'transfer' ? TRANSFER_POLL_MS : COMMAND_POLL_MS,
      );
    };
    startTimer();
    const unsubscribe = subscribeForegroundVisibility(link, () => {
      if (canPoll()) startTimer();
      else stopTimer();
    });
    return () => {
      unsubscribe();
      stopTimer();
    };
  }, [live, key, link]);
}

/**
 * Runs what a button asked for, and gives the notice for when it did not work. That one stays until
 * it is read or the next try: the list loading again says nothing about it. It says what was `doing`
 * and the reason, and so does the edge of the window to whoever has left the screen by then.
 */
export function useAction(technical = false) {
  const [failure, setFailure] = useState(null);
  const hereRef = useRef(true);
  useEffect(
    () => () => {
      hereRef.current = false;
    },
    [],
  );
  async function run(act, doing) {
    setFailure(null);
    try {
      await act();
    } catch (err) {
      if (hereRef.current) setFailure({ title: failedTitle(doing, err), error: err });
      else sayLate(doing, err);
    }
  }
  if (!failure) return [run, null];
  const { title, error } = failure;
  const why = plainErrorMessage(error, '', { technical });
  return [run, html`<${Notice} title=${title} error=${error} hint=${why} technical=${true} onDismiss=${() => setFailure(null)} />`];
}

/** Stops a job. One that holds on through it is still running, and that is no success. */
export async function stopJob(link, id, on) {
  const res = await callWithTimeout(link, 'job.cancel', { id }, { on }, ACTION_TIMEOUT_MS);
  if (isActiveJob(res)) throw { code: 'failed', message: 'It is still running.', hint: null, machine: on };
}

/** What stopping a job is called, should it not work. */
export function stoppingJob(job, machine, technical) {
  return `Stopping ${shortLine(jobTitle(job, technical), 100)} on ${machine}`;
}

/** The answer about one job names its command in another way than the list does. */
const withCommand = (status) => ({ ...status, command: status.cmd || (Array.isArray(status.argv) ? status.argv.join(' ') : '') });

// ── One job ──────────────────────────────────────────────────────────────────────────────────

// Reads what a job has printed: the newest lines first, then each new piece as it comes.
function createLogReader(link, jobId, on) {
  const read = (args) => callWithTimeout(link, 'job.logs', { id: jobId, ...args }, { on }, READ_TIMEOUT_MS);
  return {
    text: '',
    start: 0,
    next: null,
    async follow() {
      for (let page = 0; page < LOG_PAGES_PER_POLL; page += 1) {
        const first = this.next === null;
        const logs = await read(first ? { tail: LOG_TAIL_LINES } : { offset: this.next });
        if (!logs) return;
        if (first) this.start = Number.isFinite(logs.offset) ? logs.offset : 0;
        this.text += logs.content || '';
        const before = this.next;
        if (typeof logs.next_offset === 'number') this.next = logs.next_offset;
        // `truncated` on the first read speaks of what came before it, not of more to come.
        if (this.next === null || this.next === before || logs.eof !== false) return;
      }
    },
    async earlier() {
      const offset = Math.max(0, this.start - LOG_PAGE_BYTES);
      let logs = await read({ offset, limit: this.start - offset });
      // A log past its size cap has lost its beginning: what is left starts later than asked.
      const kept = Number.isFinite(logs?.offset) ? logs.offset : offset;
      if (kept > offset) {
        logs = kept < this.start ? await read({ offset: kept, limit: this.start - kept }) : null;
      }
      this.text = (logs?.content || '') + this.text;
      this.start = kept > offset ? 0 : offset;
    },
  };
}

/** One job. Give it a `key` of its machine and id: nothing of one job belongs to the next. */
export function ActivityDetail({
  machineName,
  nodeName,
  jobId,
  link,
  allowedSet,
  technical = false,
  showTitle = true,
  onObserveTransferJobs = null,
  onRegisterRefresh = null,
  onChanged,
}) {
  const [status, setStatus] = useState(null);
  const [log, setLog] = useState({ text: '', start: 0, loaded: false });
  const [error, setError] = useState(null);
  const [act, actionNotice] = useAction(technical);
  const [stopping, setStopping] = useState(false);
  const [fetchingEarlier, setFetchingEarlier] = useState(false);
  const readerRef = useRef(null);
  const pollRef = useRef(null);
  const on = targetFor(machineName, nodeName);
  const canCancel = allowedSet ? allowedSet.has('job.cancel') : true;
  const active = isActiveJob(status);
  const elapsed = useElapsed(status?.created, active);

  useEffect(() => {
    let alive = true;
    let timer = null;
    let inFlight = false;
    let keepPolling = true;
    let isTransferJob = false;
    let pausedWhileHidden = false;
    const reader = createLogReader(link, jobId, on);
    readerRef.current = reader;
    setLog({ text: '', start: 0, loaded: false });
    setStatus(null);
    setError(null);
    setFetchingEarlier(false);

    const canPollNow = () =>
      isTransferJob ? !link?.isAppSuspended?.() : isForegroundVisible(link);

    const clearTimer = () => {
      window.clearTimeout(timer);
      timer = null;
    };

    async function poll() {
      if (!alive || inFlight) return;
      if (!canPollNow()) {
        pausedWhileHidden = true;
        clearTimer();
        return;
      }
      inFlight = true;
      pausedWhileHidden = false;
      clearTimer();
      let wait = DETAIL_POLL_MS;
      try {
        const asked = callWithTimeout(link, 'job.status', { id: jobId }, { on }, READ_TIMEOUT_MS);
        // The first answer shows at once, also when the output takes its time.
        asked.then((st) => alive && setStatus((prev) => prev || st)).catch(() => {});
        const [answer, output] = await Promise.allSettled([asked, reader.follow()]);
        if (!alive) return;
        if (answer.status === 'rejected') throw answer.reason;
        const st = answer.value;
        setStatus(st);
        const read = output.status === 'fulfilled';
        setLog((log) => ({ text: reader.text, start: reader.start, loaded: read || log.loaded }));
        isTransferJob = st?.kind === 'transfer';
        if (onObserveTransferJobs && st) {
          onObserveTransferJobs([{ ...st, machine: machineName }]);
        }
        keepPolling = isActiveJob(st) || !read;
        // How it stands is known all the same.
        if (!read) throw output.reason;
        setError(null);
      } catch (err) {
        if (!alive) return;
        setError(err);
        // A machine that did not answer may answer soon; a job that is gone stays gone.
        keepPolling = keepPolling && err?.code !== 'not_found' && err?.code !== 'denied';
        wait = DETAIL_RETRY_MS;
      } finally {
        inFlight = false;
      }
      if (!keepPolling) return;
      if (canPollNow()) timer = window.setTimeout(poll, wait);
      else pausedWhileHidden = true;
    }

    const unsubVis = subscribeForegroundVisibility(link, () => {
      if (!alive || !keepPolling) return;
      if (!canPollNow()) {
        pausedWhileHidden = true;
        clearTimer();
      } else if (pausedWhileHidden) {
        pausedWhileHidden = false;
        poll();
      }
    });

    pollRef.current = poll;
    poll();
    return () => {
      alive = false;
      pollRef.current = null;
      unsubVis();
      clearTimer();
    };
  }, [machineName, jobId, link, on, onObserveTransferJobs]);

  useEffect(() => {
    if (typeof onRegisterRefresh !== 'function') return undefined;
    return onRegisterRefresh(() => (pollRef.current ? pollRef.current() : Promise.resolve()));
  }, [onRegisterRefresh, machineName, jobId]);

  async function onStop() {
    setStopping(true);
    await act(async () => {
      await stopJob(link, jobId, on);
      // It is stopped. Where this answer is lost, the next poll brings it.
      const st = await callWithTimeout(link, 'job.status', { id: jobId }, { on }).catch(() => null);
      if (st) setStatus(st);
      if (onChanged) onChanged();
    }, stoppingJob(withCommand(status), machineName, technical));
    setStopping(false);
  }

  async function onEarlier() {
    const reader = readerRef.current;
    setFetchingEarlier(true);
    await act(async () => {
      await reader.earlier();
      if (readerRef.current === reader) setLog({ text: reader.text, start: reader.start, loaded: true });
    }, `Loading earlier output from ${machineName}`);
    setFetchingEarlier(false);
  }

  const notice = !error
    ? null
    : error.code === 'not_found'
      ? html`<${Empty} title="This is no longer in the history">${shortName(machineName)} keeps only its latest activity.<//>`
      : html`<${UnreadNotice} error=${error} onRetry=${() => pollRef.current?.()} alone=${!status} />`;

  if (!status) return html`<div>${notice || html`<${Loading} label="Loading activity" rows=${2} from=${machineName} />`}</div>`;

  const job = withCommand(status);
  const isTransfer = status.kind === 'transfer';
  const state = active
    ? { label: status.state === 'starting' ? 'Starting' : 'Running', cls: 'running' }
    : isTransfer && status.state === 'failed' && !technical
      ? { label: 'Failed', cls: 'failed' }
      : friendlyJobState(job, technical);
  const output = html`
    <${Output}
      text=${log.text}
      label=${isTransfer ? 'Log' : 'Output'}
      emptyText=${active ? 'Nothing printed yet.' : 'It printed nothing.'}
      onEarlier=${log.start > 0 ? onEarlier : null}
      earlierBusy=${fetchingEarlier}
    />
  `;

  return html`
    <div class="job">
      ${error?.code === 'not_found' ? null : notice}
      ${actionNotice}
      <div class="list job-head">
        ${showTitle ? html`<h2>${friendlyJobName(job)}</h2>` : null}
        <div class="job-line">
          <p>
            <span class=${`state ${state.cls}`}>${state.label}</span>
            <span class="job-when">${jobTiming(job, { active, elapsed, technical, machine: showTitle ? machineName : '' })}</span>
          </p>
          ${active && canCancel
            ? html`
                <button type="button" class="btn small" aria-busy=${stopping ? 'true' : undefined} onClick=${onStop}>
                  Stop
                </button>
              `
            : null}
        </div>
        ${isTransfer ? html`<${TransferProgress} job=${job} active=${active} technical=${technical} />` : null}
        <${JobFailure} job=${job} technical=${technical} />
      </div>
      ${(isTransfer ? log.text : log.loaded) ? output : null}
      ${technical ? html`<${JobFacts} job=${job} machine=${machineName} />` : null}
    </div>
  `;
}

// "4:12 on tower" or "4:12, started 13:25" while it runs, "13:27 on tower, took 2 min" after.
function jobTiming(job, { active, elapsed, technical, machine }) {
  const where = machine ? ` on ${shortName(machine)}` : '';
  if (active) {
    const soFar = elapsed == null ? '' : formatElapsed(elapsed);
    if (where || !job.created) return `${soFar}${where}`.trim();
    return [soFar, `started ${formatMoment(job.created)}`].filter(Boolean).join(', ');
  }
  const took = jobDurationSeconds(job);
  return [
    `${formatMoment(job.finished || job.created)}${where}`.trim(),
    took != null ? formatActivityDuration(took, technical) : '',
  ]
    .filter(Boolean)
    .join(', ');
}

function TransferProgress({ job, active, technical }) {
  const { progress } = job;
  const pct = transferProgressPct(progress);
  const amount = formatTransferAmount(progress, technical);
  if (!amount) return null;
  if (!active && job.state === 'succeeded') {
    const files = progress.files_total > 1 ? `${progress.files_total} files, ` : '';
    return html`<p class="job-amount"><span>${files}${formatBytes(progress.bytes_total || progress.bytes_done)}</span></p>`;
  }
  const rate = active && progress.rate > 0 ? `${formatBytes(progress.rate)}/s` : '';
  const files = formatTransferFiles(progress);
  return html`
    ${pct != null ? html`<${ProgressBar} value=${pct} className=${active ? '' : 'still'} />` : null}
    <p class="job-amount">
      <span>${[amount, files, rate].filter(Boolean).join(', ')}</span>
      ${active ? html`<span>${formatTransferEta(progress.bytes_done, progress.bytes_total, progress.rate)}</span>` : null}
    </p>
    ${active && progress.files_total > 1 && progress.current
      ? html`<${FileNameSingle} as="p" className="job-current" name=${technical ? progress.current : baseFileName(progress.current)} />`
      : null}
  `;
}

// Why it failed, when the machine knows more than an exit code.
function JobFailure({ job, technical }) {
  if (isActiveJob(job)) return null;
  const error = job.error || null;
  const detail = job.detail || job.error_summary || '';
  if (error) return html`<${Notice} error=${error} technical=${technical} />`;
  return detail ? html`<${Notice} message=${detail} kind=${job.state === 'failed' ? 'bad' : 'neutral'} />` : null;
}

function JobFacts({ job, machine }) {
  const facts = [
    ['command', job.command],
    ['machine', machine],
    ['job id', job.id],
    ['started', job.created],
    ['finished', job.finished],
    ['from', job.from],
    ['to', job.to],
    ['hash', job.hash],
    ['tool', job.kind === 'transfer' ? 'fs.transfer' : ''],
  ].filter(([, value]) => value);
  return html`
    <dl class="kv">
      ${facts.map(([name, value]) => html`<dt key=${name}>${name}</dt><dd>${value}</dd>`)}
    </dl>
  `;
}

// ── Rows ─────────────────────────────────────────────────────────────────────────────────────

// How a job stands, in a word: nothing where it is simply finished.
function jobWord(job, technical) {
  if (job.kind === 'transfer') {
    if (isActiveJob(job)) return { label: transferProgressWord(job.progress) || 'Starting', cls: 'running' };
    if (job.state === 'failed' && !technical) return { label: 'Failed', cls: 'failed' };
  }
  const state = friendlyJobState(job, technical);
  return !technical && state.cls === 'done' ? { label: '', cls: 'done' } : state;
}

export function jobTitle(job, technical) {
  return technical ? job.command || job.name || job.id : friendlyJobName(job);
}

/** How something past went stands in one place on every row: in front of when it was. */
function PastWord({ word }) {
  return word.label ? html`<span class=${`state ${word.cls}`}>${word.label}</span>${' '}` : null;
}

// Cut in the middle where it is too long: the end of a file's name says what it is. Code keeps to one line.
function FittedTitle({ title, technical, before, after }) {
  return html`
    <${FileName}
      className=${technical ? 'title mono fn-title' : 'title fn-title'}
      name=${title}
      before=${before}
      after=${after}
      lines=${technical ? 1 : 2}
      titleOnHover=${false}
    />
  `;
}

// How far a transfer is, across the whole width of its row: the bar, what came through, and what is left.
function LiveLine({ progress, word, still = false }) {
  return html`
    <span class="act-live">
      <${ProgressBar} value=${transferProgressPct(progress) ?? 0} className=${still ? 'still' : ''} />
      <span class="act-foot">
        <span>${formatTransferFiles(progress) || formatTransferAmount(progress)}</span>
        <span class=${`state ${word.cls}`}>${word.label}</span>
      </span>
    </span>
  `;
}

export function ActivityRow({
  job,
  href,
  selected = false,
  includeMachine = true,
  technical = false,
  canCancel = false,
  beforeTitle = null,
  afterTitle = null,
  hasTwin = false,
  onStop,
}) {
  const active = isActiveJob(job);
  const isTransfer = job.kind === 'transfer';
  const live = isTransfer && active;
  const [stopping, setStopping] = useState(false);
  const word = stopping && active ? { label: 'Stopping…', cls: 'running' } : jobWord(job, technical);
  const title = jobTitle(job, technical);
  const reason = isTransfer && job.state === 'failed' && !technical ? job.error_summary : '';
  const where = includeMachine && job.machine ? `${isTransfer ? 'From ' : ''}${shortName(job.machine)}` : '';
  const sub = active ? where : formatPastLine(job, { includeMachine, technical });
  // Two that run under one name look different by their time, and are told apart by it when heard too.
  const started = hasTwin && formatClock(job.created, true);
  const spoken = started ? `${title}, started ${started}` : title;

  async function stop() {
    setStopping(true);
    await onStop(job);
    setStopping(false);
  }

  return html`
    <div class=${live ? 'act live' : 'act'}>
      <a
        class=${selected ? 'row selected' : 'row'}
        href=${href}
        aria-current=${selected ? 'true' : undefined}
        aria-label=${[spoken, live ? '' : word.label, sub, reason].filter(Boolean).join(', ')}
        title=${title}
      >
        <span class="body">
          <${FittedTitle} title=${title} technical=${technical} before=${beforeTitle} after=${afterTitle} />
          ${sub
            ? html`<span class=${reason ? 'sub wrap' : 'sub'}>${active ? null : html`<${PastWord} word=${word} />`}${sub}</span>`
            : null}
          ${reason ? html`<span class="sub wrap">${reason}</span>` : null}
        </span>
        ${live
          ? html`<${LiveLine} progress=${job.progress} word=${word} />`
          : active
            ? html`<span class=${`state ${word.cls}`}>${stopping ? word.label : html`<${Elapsed} since=${job.created} />`}</span>`
            : null}
      </a>
      ${active && canCancel && onStop
        ? html`
            <span class="act-ctl">${/* The pane beside it has its Stop. */ selected
              ? null
              : html`<${ConfirmButton} icon="stop" label="Stop" of=${hasTwin && where ? `${spoken} on ${job.machine}` : spoken} onConfirm=${stop} />`}</span>
          `
        : null}
    </div>
  `;
}

export function DeviceTransferRow({
  transfer,
  deviceNoun = 'phone',
  technical = false,
  canControl = false,
  beforeTitle = null,
  afterTitle = null,
  hasTwin = false,
  onControl,
  onOpen,
  onShowInFolder = null,
}) {
  const st = transfer.state;
  const moving = st === 'running' || st === 'queued';
  const resumable = st === 'paused' || (st === 'failed' && !isSourceGone(transfer));
  const live = moving || st === 'paused';
  const word = friendlyDeviceTransferState(transfer, technical);
  const title = formatDeviceTransferTitle(transfer, technical);
  const problem = deviceTransferProblem(transfer, { deviceNoun, technical });
  const from = transfer.direction !== 'upload' && transfer.machine ? `From ${shortName(transfer.machine)}` : '';
  // Two of one name are told apart by their machine when heard.
  const spoken = hasTwin && from ? `${title} from ${transfer.machine}` : title;
  const sub = live ? from : st === 'cancelling' ? '' : formatPastTransferLine(transfer, technical);
  const heading = html`
    <${FittedTitle} title=${title} technical=${technical} before=${beforeTitle} after=${afterTitle} />
  `;

  if (st === 'done' && transfer.canOpen && onOpen) {
    const reveal = transfer.direction === 'download' && transfer.canShowInFolder && onShowInFolder;
    const label = reveal ? revealLabel() : '';
    return html`
      <div class="act">
        <button type="button" class="row" aria-label=${`${title}, ${sub}`} title=${title} onClick=${() => onOpen(transfer)}>
          <span class="body">${heading}<span class="sub">${sub}</span></span>
        </button>
        ${reveal
          ? html`
              <span class="act-ctl">
                <button
                  type="button"
                  class="btn icon"
                  aria-label=${`${label}, ${spoken}`}
                  title=${label}
                  onClick=${() => onShowInFolder(transfer)}
                >
                  <${Icon} name="files" />
                </button>
              </span>
            `
          : null}
      </div>
    `;
  }

  const controls = canControl && (moving || resumable);
  return html`
    <div
      class=${live ? 'act live' : controls ? 'act over' : 'act'}
      role="group"
      aria-label=${spoken}
      title=${title}
    >
      <div class="row">
        <span class="body">
          ${heading}
          ${sub || !live
            ? html`<span class=${live ? 'sub' : 'sub wrap'}>${live ? null : html`<${PastWord} word=${word} />`}${sub}</span>`
            : null}
          ${problem ? html`<span class="sub wrap">${problem}</span>` : null}
        </span>
        ${live ? html`<${LiveLine} progress=${transfer} word=${word} still=${st !== 'running' || transfer.waiting} />` : null}
      </div>
      ${controls
        ? html`
            <span class="act-ctl">
              <button
                type="button"
                class="btn icon"
                aria-label=${`${moving ? 'Pause' : 'Resume'} ${spoken}`}
                title=${moving ? 'Pause' : 'Resume'}
                onClick=${() => onControl(transfer.id, moving ? 'pause' : 'resume')}
              >
                <${Icon} name=${moving ? 'pause' : st === 'failed' ? 'refresh' : 'play'} />
              </button>
              <${ConfirmButton} icon="close" label="Cancel" of=${spoken} onConfirm=${() => onControl(transfer.id, 'cancel')} />
            </span>
          `
        : null}
    </div>
  `;
}

export function ActivityGroups({
  jobs,
  deviceTransfers = [],
  includeMachine = true,
  technical = false,
  deviceNoun = 'phone',
  canStop = () => false,
  canControlTransfers = false,
  selectedKey = '',
  hideFirstLabel = false,
  hrefForJob,
  onStopJob,
  onControlTransfer,
  onOpenTransfer,
  onShowTransferInFolder = null,
  emptyText = 'Nothing has run yet',
  emptyHint = null,
  emptyAction = null,
  from = '',
}) {
  const groups = useMemo(() => groupActivity(combineActivity(jobs, deviceTransfers)), [jobs, deviceTransfers]);

  // What this device does itself is known before any machine answers.
  const waiting = jobs === null ? html`<${Loading} label="Loading activity" rows=${groups.length ? 1 : 4} from=${from} />` : null;
  if (groups.length === 0) return waiting || html`<${Empty} title=${emptyText} action=${emptyAction}>${emptyHint}<//>`;

  // Names are fitted against their neighbours, so the part that differs stays in sight.
  const nameOf = (item) =>
    item._transfer ? formatDeviceTransferTitle(item._transfer, technical) : jobTitle(item, technical);
  const namesByGroup = groups.map((group) => group.items.map(nameOf));

  return html`
    <div class="activity">
      ${groups.map(
        (group, idx) => html`
          <div key=${group.key}>
            ${!(hideFirstLabel && idx === 0) ? html`<h2 class="label">${group.label}</h2>` : null}
            <${FileNameList} className="list" lines=${1}>
              ${group.items.map((item, i) => {
                const names = namesByGroup[idx];
                const beforeTitle = names[i - 1] ?? null;
                const afterTitle = names[i + 1] ?? null;
                const hasTwin = names.indexOf(names[i]) !== names.lastIndexOf(names[i]);
                if (item._transfer) {
                  return html`
                    <${DeviceTransferRow}
                      key=${`dt:${item.id}`}
                      transfer=${item._transfer}
                      deviceNoun=${deviceNoun}
                      technical=${technical}
                      canControl=${canControlTransfers}
                      beforeTitle=${beforeTitle}
                      afterTitle=${afterTitle}
                      hasTwin=${hasTwin}
                      onControl=${onControlTransfer}
                      onOpen=${onOpenTransfer}
                      onShowInFolder=${onShowTransferInFolder}
                    />
                  `;
                }
                const key = jobKey(item);
                return html`
                  <${ActivityRow}
                    key=${key}
                    job=${item}
                    href=${hrefForJob(item)}
                    selected=${selectedKey === key}
                    includeMachine=${includeMachine}
                    technical=${technical}
                    canCancel=${canStop(item)}
                    beforeTitle=${beforeTitle}
                    afterTitle=${afterTitle}
                    hasTwin=${isActiveJob(item) && hasTwin}
                    onStop=${onStopJob}
                  />
                `;
              })}
            <//>
          </div>
        `,
      )}
      ${waiting}
    </div>
  `;
}

// ── The screen ───────────────────────────────────────────────────────────────────────────────

// What the filter looks through: the words a person can see on the row.
function searchText(item, technical) {
  const words = item._transfer
    ? [
        formatDeviceTransferTitle(item._transfer, technical),
        item._transfer.machine,
        friendlyDeviceTransferState(item._transfer, technical).label,
      ]
    : [friendlyJobName(item), item.machine, jobWord(item, technical).label, technical && item.command];
  const state = isActiveJob(item) ? 'Running' : item.state === 'succeeded' ? 'Finished' : '';
  return [...words, state].filter(Boolean).join(' ').toLowerCase();
}

export function ActivityView({
  route,
  snapshot,
  link,
  nodeInfo,
  allowedOnMachine,
  settings,
  wide,
  deviceNoun = 'phone',
  deviceTransfers = [],
  onObserveTransferJobs = null,
  transferStartSeq = 0,
  onRegisterRefresh = null,
  onScreenRefresh = null,
  onOpenTransfer,
  onShowTransferInFolder = null,
  onRefreshFleet,
}) {
  // What each machine last said, and how its last answer went: `{ jobs, truncated, error }`.
  const [answers, setAnswers] = useLastSaid(lastAnswers, 'all', NO_ANSWERS);
  const [answered, setAnswered] = useState(null);
  const [settled, setSettled] = useState(false);
  const [deepening, setDeepening] = useState(false);
  const { filter = '', depth = 0 } = view.use('list');
  const flights = useRef(new Map());
  const depthRef = useRef(depth);
  const openedRef = useRef('');
  const firstShownRef = useRef(0);
  const localNode = nodeInfo?.node || 'this node';
  const technical = Boolean(settings?.technical);
  const [act, actionNotice] = useAction(technical);
  const canStop = (job) => allowedOnMachine(job.machine)?.has('job.cancel') ?? true;
  const canControlTransfers = typeof link?.transferControl === 'function';

  const targetNames = useMemo(() => {
    const set = new Set();
    if (localNode) set.add(localNode);
    for (const m of snapshot?.machines || []) {
      if (m && m.reachable) set.add(m.name);
    }
    return Array.from(set).sort();
  }, [snapshot?.machines, localNode]);
  const targetKey = targetNames.join('\0');
  // What one that went off said last stays listed.
  const away = (snapshot?.machines || []).filter((m) => !targetNames.includes(m.name) && answers[m.name]?.jobs?.length > 0);
  const awayNames = away.map((m) => m.name);

  async function ask(machine) {
    flights.current.get(machine)?.abort();
    const ctrl = new AbortController();
    flights.current.set(machine, ctrl);
    let answer;
    try {
      const res = await callWithTimeout(
        link,
        'job.list',
        { limit: LIST_LIMITS[depthRef.current] },
        { on: targetFor(machine, localNode), signal: ctrl.signal },
        DETAIL_TIMEOUT_MS,
      );
      const jobs = (res?.jobs || []).map((job) => ({ ...job, machine }));
      answer = { jobs, truncated: Boolean(res?.truncated), error: null };
    } catch (error) {
      answer = { error };
    }
    if (ctrl.signal.aborted) return;
    flights.current.delete(machine);
    if (answer.jobs?.length > 0 && onObserveTransferJobs) onObserveTransferJobs(answer.jobs);
    // A machine that stops answering keeps what it said before.
    setAnswers((prev) => ({ ...prev, [machine]: { ...prev[machine], ...answer } }));
  }

  async function load(names = targetNames) {
    await Promise.all(names.map(ask));
  }

  // Load again when this interface starts a transfer: a job that registers after the last load
  // would otherwise stay missing, because live polling only runs while something is listed.
  useEffect(() => {
    let isLast = true;
    load(targetNames).then(() => {
      if (isLast) setAnswered(targetKey);
    });
    return () => {
      isLast = false;
      for (const ctrl of flights.current.values()) ctrl.abort();
      flights.current.clear();
    };
  }, [targetKey, localNode, route.jobId, transferStartSeq]);

  // A machine that is still being looked for may have something to add.
  const asking = (snapshot?.machines || []).filter((m) => m.asking && !m.unanswered).map((m) => m.name);
  const isAsking = asking.length > 0;
  useEffect(() => {
    if (answered === targetKey && !isAsking) setSettled(true);
  }, [answered, targetKey, isAsking]);

  const running = snapshot?.runningJobs || [];
  const runningKey = running.map((job) => `${job.machine} ${job.id}`).sort().join();
  const jobs = useMemo(() => {
    // What runs is known from the list of machines before a machine says what ran before.
    const flat = targetNames.flatMap((name) => answers[name]?.jobs || running.filter((job) => job.machine === name));
    // How what ran on one that went off has ended, or whether it has, nobody here knows.
    for (const name of awayNames) flat.push(...answers[name].jobs.map((job) => (isActiveJob(job) ? { ...job, state: 'unread' } : job)));
    // That nothing ran is not said before every machine has answered.
    return flat.length === 0 && !settled ? null : flat;
  }, [answers, settled, targetKey, awayNames.join('\0'), runningKey]);

  // The fleet hears of what starts elsewhere before this list does.
  useEffect(() => {
    if (!jobs) return;
    const listed = new Set(jobs.map((job) => `${job.machine} ${job.id}`));
    const news = running.filter((job) => !listed.has(`${job.machine} ${job.id}`)).map((job) => job.machine);
    for (const name of new Set(news)) if (targetNames.includes(name) && !flights.current.has(name)) ask(name);
  }, [runningKey]);

  // Only the machines with something running are asked again, and none while it still owes an answer.
  useLiveTransferPolling(
    jobs,
    link,
    () => {
      const busy = new Set(jobs.filter(isActiveJob).map((j) => j.machine));
      for (const name of busy) if (!flights.current.has(name)) ask(name);
    },
    targetKey,
  );

  const handleStopJob = (job) =>
    act(async () => {
      await stopJob(link, job.id, targetFor(job.machine, localNode));
      await ask(job.machine);
      if (onRefreshFleet) onRefreshFleet();
    }, stoppingJob(job, job.machine, technical));

  const handleControlTransfer = (id, action) =>
    act(
      () => link.transferControl(id, action),
      `${{ pause: 'Pausing', resume: 'Resuming', cancel: 'Cancelling' }[action]} ${deviceTransfers.find((t) => t.id === id)?.name || 'the transfer'}`,
    );

  async function showOlder() {
    depthRef.current = Math.min(depth + 1, LIST_LIMITS.length - 1);
    view.patch('list', { depth: depthRef.current });
    setDeepening(true);
    await load(targetNames.filter((name) => answers[name]?.truncated));
    setDeepening(false);
  }

  const hasSelected = Boolean(route.machine && route.jobId);
  const listed = useMemo(() => groupActivity(jobs || []).flatMap((group) => group.items), [jobs]);
  let selected = hasSelected
    ? listed.find((job) => job.machine === route.machine && job.id === route.jobId) || { machine: route.machine, id: route.jobId }
    : null;
  if (hasSelected || !wide) openedRef.current = '';
  else {
    // A wide window opens with the first item. After a moment for every machine to answer it stays
    // with that one, so something newer never takes the page away from who is reading it.
    if (listed.length > 0) firstShownRef.current ||= Date.now();
    const stays = Date.now() - firstShownRef.current > SETTLE_MS;
    selected =
      (stays && listed.find((job) => jobKey(job) === openedRef.current)) ||
      listed.find((job) => targetNames.includes(job.machine)) ||
      listed[0] ||
      null;
    openedRef.current = selected ? jobKey(selected) : '';
  }
  const count = (jobs?.length || 0) + deviceTransfers.length;
  const canFilter = Boolean(filter) || count > FILTER_FROM;
  const needle = canFilter ? filter.trim().toLowerCase() : '';
  const matches = (item) => !needle || searchText(item, technical).includes(needle);
  const shownJobs = useMemo(() => jobs && jobs.filter(matches), [jobs, technical, needle]);
  const shownTransfers = useMemo(
    () => combineActivity([], deviceTransfers).filter(matches).map((item) => item._transfer),
    [deviceTransfers, technical, needle],
  );

  const firstGroup = useMemo(
    () => groupActivity(combineActivity(shownJobs || [], shownTransfers))[0] || null,
    [shownJobs, shownTransfers],
  );

  const refreshActivityList = async ({ fleetAsked = false } = {}) => {
    await Promise.all([
      load(targetNames),
      typeof link?.transfers === 'function' ? link.transfers().catch(() => {}) : Promise.resolve(),
      onRefreshFleet && !fleetAsked ? onRefreshFleet() : Promise.resolve(),
    ]);
  };

  useEffect(() => {
    if (typeof onRegisterRefresh !== 'function' || (hasSelected && !wide)) return undefined;
    return onRegisterRefresh(refreshActivityList);
  }, [onRegisterRefresh, wide, hasSelected, targetKey, localNode]);

  const silent = settled ? targetNames.filter((name) => answers[name]?.error) : [];
  const again = silent.filter((name) => canAskAgain(answers[name].error));
  useAskAgain(answers[again[0]]?.error, () => load(again));
  const saidWhy = Boolean(useCutOff());
  const awayWhy = awayReasons(saidWhy ? away.filter((m) => !m.unanswered) : away);
  // Said in place of the list, which the line above asks for again.
  const nothingCame = silent.length > 0 && silent.length === targetNames.length && count === 0;
  const hasOlder = depth < LIST_LIMITS.length - 1 && targetNames.some((name) => answers[name]?.truncated);
  const filterInput = html`
    <input
      type="search"
      class="input"
      placeholder="Filter"
      aria-label="Filter activity"
      value=${filter}
      onInput=${(e) => view.patch('list', { filter: e.currentTarget.value })}
    />
  `;
  const detail = (showTitle) => html`
    <${ActivityDetail}
      key=${jobKey(selected)}
      machineName=${selected.machine}
      nodeName=${localNode}
      jobId=${selected.id}
      link=${link}
      allowedSet=${allowedOnMachine(selected.machine)}
      technical=${technical}
      showTitle=${showTitle}
      onObserveTransferJobs=${onObserveTransferJobs}
      onRegisterRefresh=${wide ? null : onRegisterRefresh}
      onChanged=${() => {
        ask(selected.machine);
        if (onRefreshFleet) onRefreshFleet();
      }}
    />
  `;

  if (hasSelected && !wide) return detail(true);

  const listPane = html`
    <section>
      ${actionNotice}
      ${!wide && canFilter ? html`<div class="act-filter">${filterInput}</div>` : null}
      ${nothingCame
        ? html`<${UnreadNotice} error=${answers[again[0] || silent[0]].error} onRetry=${() => load(again)} onAsk=${() => {}} alone=${true} />`
        : html`
            <${ActivityGroups}
              jobs=${shownJobs}
              deviceTransfers=${shownTransfers}
              emptyText=${needle ? null : 'Nothing has run yet'}
              emptyHint=${needle ? 'Nothing found.' : 'Commands, transfers and power actions show up here.'}
              includeMachine=${targetNames.length + awayNames.length > 1}
              technical=${technical}
              deviceNoun=${deviceNoun}
              canStop=${canStop}
              canControlTransfers=${canControlTransfers}
              selectedKey=${wide && selected ? jobKey(selected) : ''}
              hideFirstLabel=${wide}
              hrefForJob=${(job) => routeHref({ section: 'activity', machine: job.machine, jobId: job.id })}
              onStopJob=${handleStopJob}
              onControlTransfer=${handleControlTransfer}
              onOpenTransfer=${onOpenTransfer}
              onShowTransferInFolder=${onShowTransferInFolder}
              from=${joinNames([...new Set([...targetNames.filter((name) => !answers[name]), ...asking])])}
            />
            ${silent.length > 0 && !saidWhy
              ? html`<p class="act-silent" role="status">Could not read ${joinNames(silent)}, so this may be out of date.</p>`
              : null}
            ${awayWhy.length > 0 ? html`<p class="act-silent">${awayWhy.join(' and ')}, so this may be out of date.</p>` : null}
            ${hasOlder
              ? html`
                  <div class="act-older">
                    <button type="button" class="btn small" aria-busy=${deepening ? 'true' : undefined} onClick=${showOlder}>
                      Show older
                    </button>
                  </div>
                `
              : null}
          `}
    </section>
  `;

  if (!wide) return listPane;

  return html`
    <${SplitView}
      leftTitle="Activity"
      leftTools=${canFilter ? filterInput : null}
      leftLabel=${firstGroup?.label}
      leftLabelFact=${firstGroup?.key === 'running' ? String(firstGroup.items.length) : null}
      leftBody=${listPane}
      onLeftRefresh=${refreshActivityList}
      rightTitle=${selected
        ? html`
            <span class="pane-title-words" data-tauri-drag-region>
              <${PaneName} name=${selected.state ? friendlyJobName(selected) : 'Activity'} />
              <span class="machine-state" data-tauri-drag-region>${shortName(selected.machine)}</span>
            </span>
          `
        : null}
      onRightRefresh=${onScreenRefresh}
      rightBody=${selected ? detail(false) : null}
    />
  `;
}
