// The Command section: what ran, newest last, and the line to type the next one on.

import { html, useEffect, useRef } from '../vendor/preact-htm.js';
import { callOffWork, Notice, runsOnceOn, useWaitingWork } from './common.js';
import { sayLate } from './kept.js';
import { friendlyJobName } from '../lib/activity.js';
import { NOT_SAID } from '../lib/capabilities.js';
import { ACTION_TIMEOUT_MS, callWithTimeout, READ_TIMEOUT_MS } from '../lib/fleet.js';
import { formatDurationMs } from '../lib/format.js';
import { unavailableReason } from '../lib/schema.js';
import { isWatched, mayWake } from '../lib/wake.js';

/** Output closer to its end than this keeps following new lines. */
const FOLLOW_PX = 48;

/** The command that runs on each machine. Whichever line is open there can stop it. */
const aborts = new Map();

const short = (cmd) => (cmd.length > 48 ? `${cmd.slice(0, 47)}…` : cmd);

const ENDINGS = { timed_out: 'Timed out', cancelled: 'Stopped' };

/** A command ended by a signal has no exit code, so how it went is its status and nothing else. */
const wentWrong = (entry) => ['failed', 'timed_out', 'error'].includes(entry.status);

/** How a command went, for the end of its line. One that worked says only how long it took. */
export function runMeta(entry, technical) {
  const took = entry.durationMs != null ? formatDurationMs(entry.durationMs) : '';
  const code =
    entry.exitCode != null ? `exit ${entry.exitCode}` : entry.signal != null ? `signal ${entry.signal}` : '';
  const word = ENDINGS[entry.status] || (technical && code) || (entry.status === 'failed' ? 'Failed' : '');
  return [word, took].filter(Boolean).join(', ');
}

/** How a run stands, for who cannot see it. */
function runSaid(entry) {
  if (!entry) return '';
  if (entry.status === 'running') return 'Running';
  if (entry.jobId) return 'Started';
  if (ENDINGS[entry.status]) return ENDINGS[entry.status];
  if (!wentWrong(entry)) return 'Done';
  if (entry.error?.unsure) return 'No answer';
  return entry.exitCode ? `Failed with exit code ${entry.exitCode}` : 'Failed';
}

export function CommandComposer({
  machine,
  link,
  allowedSet,
  runs = [],
  state = null,
  onStateChange: setDraft,
  onAppendRun,
  onUpdateRun,
  onClearRuns,
  onEnsureAwake,
  autoFocus = false,
}) {
  const inputRef = useRef(null);
  // How far back in this machine's history the line is, and what was typed before going there.
  const historyRef = useRef({ at: 0, typed: '' });
  const onStateChange = (patch) => setDraft(machine.name, patch);
  const canExec = allowedSet ? allowedSet.has('exec.run') : true;
  const canJob = allowedSet ? allowedSet.has('job.start') : true;
  const on = machine.name;
  const key = `command:${on}`;
  const waiting = useWaitingWork(key);

  useEffect(() => {
    historyRef.current = { at: 0, typed: '' };
    // Arrow keys on the sections pass by here, so they keep the focus.
    const passing = document.activeElement?.matches('[role="tab"]:focus-visible');
    if (autoFocus && !passing) inputRef.current?.focus({ preventScroll: true });
    return () => aborts.get(on)?.abort();
  }, [machine.name]);

  if (!canExec && !canJob) return null;

  const cmd = state?.cmd || '';
  const asJob = Boolean(state?.asJob) || !canExec;
  const jobName = state?.jobName || '';
  const running = Boolean(state?.running);
  // A background task cannot be stopped before its machine has said which one it is.
  const starting = Boolean(state?.starting);

  /** Whether it started. Someone who went on while the machine woke up hears why it did not. */
  async function startJob(trimmed, name) {
    onStateChange({ running: true, starting: true, error: null });
    try {
      // A machine asked twice with one key starts it once, so a lost answer can be asked for again.
      const args = { cmd: trimmed, key: `app-${Date.now()}-${Math.random().toString(36).slice(2)}` };
      if (name.trim()) args.name = name.trim();
      const ask = (ms) => callWithTimeout(link, 'job.start', args, { on }, ms);
      const { makeSure } = await import('../lib/manage.js');
      const res = await makeSure(on, () => ask(ACTION_TIMEOUT_MS), () => ask(READ_TIMEOUT_MS));
      onAppendRun(machine.name, {
        id: `run-${res.id}`,
        cmd: trimmed,
        jobId: res.id,
        jobName: res.name || name.trim() || '',
        status: 'started',
        at: Date.now(),
      });
      onStateChange((now) => ({
        cmd: now.cmd?.trim() === trimmed ? '' : now.cmd,
        jobName: now.jobName === name ? '' : now.jobName,
        running: false,
        starting: false,
        error: null,
      }));
      return true;
    } catch (err) {
      onStateChange({ running: false, starting: false, error: err });
      if (!isWatched(key)) sayLate(`Starting ${short(trimmed)} on ${on}`, err);
      return false;
    }
  }

  /** Like `startJob`, whether it ran. A line that is open shows how it went. */
  async function execute(trimmed) {
    const runId = `run-${Date.now()}-${Math.random().toString(36).slice(2, 6)}`;
    aborts.get(on)?.abort();
    const ctrl = new AbortController();
    aborts.set(on, ctrl);
    const update = (patch) => onUpdateRun(machine.name, runId, patch);

    onAppendRun(machine.name, {
      id: runId,
      cmd: trimmed,
      status: 'running',
      chunks: [],
      exitCode: null,
      durationMs: null,
      at: Date.now(),
    });
    onStateChange((now) => ({ cmd: now.cmd?.trim() === trimmed ? '' : now.cmd, running: true, error: null }));

    let streamed = false;
    try {
      const res = await link.call(
        'exec.run',
        { cmd: trimmed },
        {
          on,
          signal: ctrl.signal,
          onEvent(evt) {
            if (evt?.kind !== 'stdout' && evt?.kind !== 'stderr') return;
            streamed = true;
            update((prev) => ({
              ...prev,
              chunks: [...(prev.chunks || []), { kind: evt.kind, text: String(evt.data ?? '') }],
            }));
          },
        },
      );
      // What streams ends at a limit. The answer also holds the end of a long output.
      const whole = streamed && !res.stdout_truncated && !res.stderr_truncated;
      update((prev) => ({
        ...prev,
        chunks: whole
          ? prev.chunks || []
          : [
              ...(res.stdout ? [{ kind: 'stdout', text: res.stdout }] : []),
              ...(res.stderr ? [{ kind: 'stderr', text: res.stderr }] : []),
            ],
        status: res.timed_out ? 'timed_out' : res.exit_code === 0 ? 'succeeded' : 'failed',
        exitCode: res.exit_code ?? null,
        signal: res.signal ?? null,
        durationMs: res.duration_ms ?? 0,
      }));
      return true;
    } catch (err) {
      update((prev) =>
        err?.code === 'cancelled' ? { ...prev, status: 'cancelled' } : { ...prev, status: 'error', error: err },
      );
      if (err?.code !== 'cancelled' && !isWatched(key)) sayLate(`Running ${short(trimmed)} on ${on}`, err);
      return false;
    } finally {
      // One that was stopped for the next must not end that one.
      if (aborts.get(on) === ctrl) {
        aborts.delete(on);
        onStateChange({ running: false });
      }
    }
  }

  function stop(e) {
    // By the end of this press the button may say Run again.
    e.preventDefault();
    if (waiting) callOffWork(key, e.currentTarget.form);
    else aborts.get(on)?.abort();
  }

  async function submit(e) {
    e.preventDefault();
    if (running || waiting) return;
    const trimmed = cmd.trim();
    if (!trimmed) return;
    historyRef.current = { at: 0, typed: '' };

    if (!machine.reachable && onEnsureAwake) {
      const res = await onEnsureAwake(machine, {
        kind: 'command',
        key,
        label: `run ${short(trimmed)}`,
        onContinue: ({ inBackground }) =>
          asJob || (inBackground && canJob) ? startJob(trimmed, jobName) : execute(trimmed),
      });
      if (!res?.awake && res?.canWake === false) {
        onStateChange({
          error: res.silent ? { code: 'unreachable', machine: machine.name, message: `Can't reach ${machine.name} right now.` } : {
            code: 'unreachable',
            message: `${machine.name} is off.`,
            hint: machine.canWake
              ? 'This device is not allowed to wake machines.'
              : 'Waking is not set up for this machine.',
          },
        });
      }
      return;
    }
    await (asJob ? startJob(trimmed, jobName) : execute(trimmed));
  }

  function keyDown(e) {
    if (e.isComposing || e.altKey || e.metaKey) return;
    const input = e.currentTarget;
    if (e.ctrlKey) {
      if (e.key === 'c' && running && input.selectionStart === input.selectionEnd) {
        e.preventDefault();
        aborts.get(on)?.abort();
      } else if (e.key === 'l' && onClearRuns) {
        e.preventDefault();
        onClearRuns(machine.name);
      }
      return;
    }
    const step = { ArrowUp: 1, ArrowDown: -1 }[e.key];
    if (!step || e.shiftKey || waiting) return;
    const history = historyRef.current;
    const past = [...new Set(runs.map((r) => r.cmd).reverse())];
    const at = history.at + step;
    if (at < 0 || at > past.length) return;
    e.preventDefault();
    if (history.at === 0) history.typed = cmd;
    history.at = at;
    onStateChange({ cmd: at === 0 ? history.typed : past[at - 1] });
  }

  return html`
    <div class="composer" data-hold=${running || undefined}>
      ${state?.error ? html`<${Notice} error=${state.error} onDismiss=${() => onStateChange({ error: null })} />` : null}
      <form id="command-line" class="prompt" onSubmit=${submit}>
        <input
          ref=${inputRef}
          type="text"
          value=${cmd}
          readonly=${Boolean(waiting)}
          onInput=${(e) => {
            historyRef.current.at = 0;
            onStateChange({ cmd: e.target.value });
          }}
          onKeyDown=${keyDown}
          placeholder="Type a command"
          aria-label="Command"
          autocomplete="off"
          autocapitalize="off"
          autocorrect="off"
          enterkeyhint="go"
          spellcheck="false"
        />
        ${running || cmd.trim()
          ? html`
              <button
                key=${waiting ? 'cancel' : 'run'}
                type=${running || waiting ? 'button' : 'submit'}
                class=${waiting ? 'btn small' : running && !starting ? 'btn small danger' : 'btn small primary'}
                aria-busy=${starting ? 'true' : undefined}
                onClick=${running || waiting ? stop : undefined}
              >
                ${waiting ? 'Cancel' : starting ? 'Starting' : running ? 'Stop' : 'Run'}
              </button>
            `
          : null}
      </form>
      ${waiting
        ? html`<p class="composer-waits" role="status">${runsOnceOn(on)}</p>`
        : null}
      ${canJob && !waiting
        ? html`
            <div class="composer-job">
              <label class="switch composer-keep">
                <input
                  type="checkbox"
                  checked=${asJob}
                  disabled=${running || !canExec}
                  onChange=${(e) => onStateChange({ asJob: e.target.checked })}
                />
                <span>Keep running after I leave</span>
              </label>
              ${asJob
                ? html`
                    <input
                      class="input plain"
                      type="text"
                      form="command-line"
                      value=${jobName}
                      readonly=${running}
                      onInput=${(e) => onStateChange({ jobName: e.target.value })}
                      placeholder="Name, optional"
                      aria-label="Name for background task"
                      autocomplete="off"
                    />
                  `
                : null}
            </div>
          `
        : null}
    </div>
  `;
}

function Run({ entry, machine, technical, onOpenJob }) {
  const chunks = entry.chunks || [];
  const running = entry.status === 'running';
  const meta = entry.jobId ? '' : runMeta(entry, technical);
  const jobName = technical ? entry.jobName || entry.jobId : friendlyJobName({ name: entry.jobName, command: entry.cmd });
  // Without a name of its own it is called like the line above.
  const isNamed = jobName !== friendlyJobName({ command: entry.cmd });
  return html`
    <div class="run">
      <div class="run-head">
        <span class="run-cmd">${entry.cmd}</span>
        ${running
          ? html`<span class="run-meta late">Running</span>`
          : meta
            ? html`<span class=${wentWrong(entry) ? 'run-meta failed' : 'run-meta'}>${meta}</span>`
            : null}
      </div>
      ${entry.error ? html`<${Notice} error=${entry.error} technical=${technical} />` : null}
      ${entry.jobId
        ? html`
            <div class="run-job">
              <span>${isNamed ? `Started ${jobName}` : 'Started'}</span>
              <button type="button" class="btn small" aria-label=${`Follow output of ${jobName}`} onClick=${() => onOpenJob(entry.jobId)}>
                Follow output
              </button>
            </div>
          `
        : chunks.length > 0
          ? html`<pre class="out">${chunks.map((c, i) =>
              c.kind === 'stderr'
                ? html`<span key=${i} class="err">${c.text}</span>`
                : html`<span key=${i}>${c.text}</span>`,
            )}</pre>`
          : null}
    </div>
  `;
}

/** Whether `machine` has a line to type on. One that runs something keeps it: without the line, what runs is stopped. */
export const hasCommandLine = (machine, allowedSet, draft) => machine.reachable || mayWake(machine, allowedSet) || Boolean(draft?.running);

/** Until a machine said what this device may do there, a command can be typed: it may wait for the machine anyway. */
export const commandAccess = (allowed) => (allowed === NOT_SAID ? null : allowed);

/** Whether this device may run anything on a command line here. */
export function mayCommand(allowedSet) {
  return !allowedSet || allowedSet.has('exec.run') || allowedSet.has('job.start');
}

export function CommandStream({ machine, runs, technical, allowedSet, nodeInfo, onOpenJob }) {
  const endRef = useRef(null);
  const followRef = useRef(true);
  const last = runs[runs.length - 1];

  // Follow the output as it arrives, unless the person scrolled up to read.
  useEffect(() => {
    const scroller = endRef.current?.closest('.scroll-container');
    if (!scroller) return undefined;
    const onScroll = () => {
      followRef.current =
        scroller.scrollHeight - scroller.clientHeight - scroller.scrollTop < FOLLOW_PX;
    };
    scroller.addEventListener('scroll', onScroll, { passive: true });
    return () => scroller.removeEventListener('scroll', onScroll);
  }, []);
  useEffect(() => {
    followRef.current = true;
  }, [machine.name, last?.id]);
  useEffect(() => {
    const scroller = endRef.current?.closest('.scroll-container');
    if (scroller && followRef.current) scroller.scrollTop = scroller.scrollHeight;
  }, [machine.name, last?.id, last?.status, last?.chunks?.length]);

  if (!mayCommand(allowedSet)) {
    return html`
      <${Notice}
        kind="neutral"
        title="Running commands is not allowed on this device."
        hint=${technical
          ? unavailableReason({ name: 'exec.run', effect: 'exec' }, machine.thisNode && nodeInfo?.whoami)
          : null}
      />
    `;
  }

  return html`
    ${runs.map(
      (entry) => html`
        <${Run}
          key=${entry.id}
          entry=${entry}
          machine=${machine}
          technical=${technical}
          onOpenJob=${onOpenJob}
        />
      `,
    )}
    <p class="sr-only" role="status">${runSaid(last)}</p>
    <div ref=${endRef} class="run-end" aria-hidden="true"></div>
  `;
}
