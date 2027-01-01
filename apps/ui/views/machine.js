// One machine's screen: its sections, and the strip that switches between them.

import { machineRefused } from '../lib/activity.js';
import { html, useEffect, useLayoutEffect, useRef, useState } from '../vendor/preact-htm.js';
import { Notice } from './common.js';
import { ActivityDetail, ActivityGroups, notStopped, useAction, useLiveTransferPolling } from './activity.js';
import { leaveOverlay } from './menu.js';
import { CommandComposer, CommandStream } from './command.js';
import { OverviewTab } from './machine-overview.js';
import { ProjectsTab } from './projects.js';
import { ServicesTab } from './services.js';
import { callWithTimeout, DETAIL_TIMEOUT_MS } from '../lib/fleet.js';
import { MACHINE_TABS, routeHref } from '../lib/route.js';

const TAB_LABELS = {
  overview: 'Overview',
  files: 'Files',
  command: 'Command',
  services: 'Services',
  projects: 'Projects',
  activity: 'Activity',
};

/** The sections of a machine, the same strip on every size. */
export function MachineTabs({ machineName, tab }) {
  const ref = useRef(null);
  const current = MACHINE_TABS.includes(tab) ? tab : 'overview';

  useLayoutEffect(() => {
    const strip = ref.current;
    const selected = strip?.querySelector('[aria-selected="true"]');
    if (!selected) return;
    // Keep a neighbour in sight on both sides, so the strip shows there is more.
    const box = strip.getBoundingClientRect();
    const at = selected.getBoundingClientRect();
    const room = at.width * 0.7;
    if (at.left - room < box.left) strip.scrollLeft += at.left - room - box.left;
    else if (at.right + room > box.right) strip.scrollLeft += at.right + room - box.right;
  }, [current, machineName]);

  // Fade the ends that have more behind them.
  useLayoutEffect(() => {
    const strip = ref.current;
    function mark() {
      const from = Math.abs(strip.scrollLeft);
      strip.classList.toggle('more-before', from > 1);
      strip.classList.toggle('more-after', from + strip.clientWidth < strip.scrollWidth - 1);
    }
    mark();
    // A wheel turns one way only. Here there is nothing to scroll up or down.
    function turn(e) {
      if (e.ctrlKey || e.deltaX || strip.scrollWidth <= strip.clientWidth) return;
      e.preventDefault();
      strip.scrollLeft += e.deltaY * (getComputedStyle(strip).direction === 'rtl' ? -1 : 1);
    }
    strip.addEventListener('scroll', mark, { passive: true });
    strip.addEventListener('wheel', turn, { passive: false });
    const observer = new ResizeObserver(mark);
    observer.observe(strip);
    return () => {
      strip.removeEventListener('scroll', mark);
      strip.removeEventListener('wheel', turn);
      observer.disconnect();
    };
  }, []);

  function keyDown(e) {
    const tabs = Array.from(e.currentTarget.children);
    const index = tabs.indexOf(e.target);
    if (index < 0 || e.altKey || e.ctrlKey || e.metaKey) return;
    const rtl = getComputedStyle(e.currentTarget).direction === 'rtl' ? -1 : 1;
    const next = { ArrowRight: index + rtl, ArrowLeft: index - rtl, Home: 0, End: tabs.length - 1 }[e.key];
    if (typeof next !== 'number') return;
    e.preventDefault();
    const target = tabs[(next + tabs.length) % tabs.length];
    target.focus({ preventScroll: true });
    target.click();
  }

  return html`
    <div class="tabs" role="tablist" aria-label=${`${machineName} sections`} ref=${ref} onKeyDown=${keyDown}>
      ${MACHINE_TABS.map(
        (id) => html`
          <button
            type="button"
            key=${id}
            role="tab"
            tabIndex=${current === id ? 0 : -1}
            aria-selected=${current === id ? 'true' : 'false'}
            onClick=${() => openTab(machineName, id)}
          >
            ${TAB_LABELS[id]}
          </button>
        `,
      )}
    </div>
  `;
}

let nextTab = null;

/** Sections take each other's place in history: Back leaves the machine, not the last section. */
export function openTab(machine, tab) {
  const href = routeHref({ section: 'machines', machine, tab });
  const leaving = nextTab !== null;
  if (!leaving && href === window.location.hash) return;
  nextTab = href;
  if (leaving) return;
  // Selecting files has an entry of its own on top of the section's.
  leaveOverlay('legionFilesSelect', () => {
    const to = nextTab;
    nextTab = null;
    window.location.replace(to);
  });
}

function OffState({ machine, canWake, wakePending, onEnsureAwake }) {
  if (machineRefused(machine)) return html`<div class="empty">${machine.name} refused this device.</div>`;
  return html`
    <div class="empty">
      <span>${wakePending ? `${machine.name} is waking up.` : `${machine.name} is off.`}</span>
      ${canWake && !wakePending
        ? html`
            <button
              type="button"
              class="btn"
              onClick=${() => onEnsureAwake?.(machine, { kind: 'wake', immediate: true, forgettable: true })}
            >
              Wake
            </button>
          `
        : null}
    </div>
  `;
}

// ── Activity on this machine ─────────────────────────────────────────────────────────────────

function MachineActivityTab({
  machine,
  nodeInfo,
  link,
  allowedSet,
  technical,
  jobId,
  onObserveTransferJobs = null,
  transferStartSeq = 0,
  onRegisterRefresh = null,
  onRefreshFleet,
}) {
  const [jobs, setJobs] = useState(null);
  const [error, setError] = useState(null);
  const [act, actionNotice] = useAction();
  const flightRef = useRef(null);
  const on = machine.name;
  const canCancel = allowedSet ? allowedSet.has('job.cancel') : true;

  // Each question takes the place of the one still out, so an older answer never comes last.
  async function load() {
    flightRef.current?.abort();
    const ctrl = new AbortController();
    flightRef.current = ctrl;
    try {
      const res = await callWithTimeout(
        link,
        'job.list',
        { limit: 50 },
        { on, signal: ctrl.signal },
        DETAIL_TIMEOUT_MS,
      );
      if (ctrl.signal.aborted) return;
      const list = Array.isArray(res?.jobs)
        ? res.jobs.map((j) => ({ ...j, machine: machine.name }))
        : [];
      setJobs(list);
      setError(null);
      if (onObserveTransferJobs && list.length > 0) {
        onObserveTransferJobs(list);
      }
    } catch (err) {
      if (!ctrl.signal.aborted) setError(err);
    } finally {
      if (flightRef.current === ctrl) flightRef.current = null;
    }
  }
  useEffect(() => () => flightRef.current?.abort(), []);

  // `transferStartSeq` moves when this interface starts a transfer, so a job that registers after
  // this list loaded still shows up.
  useEffect(() => {
    load();
  }, [machine.name, jobId, transferStartSeq]);

  // Nothing is asked again while the machine still owes an answer.
  useLiveTransferPolling(jobId ? null : jobs, link, () => flightRef.current || load(), machine.name);

  // What was started here from elsewhere: the fleet is asked all the time, this list is not.
  const running = (Array.isArray(machine.jobs) ? machine.jobs : []).map((job) => job.id).sort().join();
  useEffect(() => {
    if (jobId || !jobs) return;
    if (running.split(',').some((id) => id && !jobs.some((job) => job.id === id))) load();
  }, [running]);

  useEffect(() => {
    if (typeof onRegisterRefresh !== 'function' || jobId) return undefined;
    return onRegisterRefresh(() => load());
  }, [onRegisterRefresh, jobId, machine.name]);

  const handleStop = (job) =>
    act(async () => {
      await link.call('job.cancel', { id: job.id }, { on });
      await load();
      if (onRefreshFleet) onRefreshFleet();
    }, notStopped(job, on));

  if (jobId) {
    return html`
      <${ActivityDetail}
        key=${jobId}
        machineName=${machine.name}
        nodeName=${nodeInfo?.node}
        jobId=${jobId}
        link=${link}
        allowedSet=${allowedSet}
        technical=${technical}
        onObserveTransferJobs=${onObserveTransferJobs}
        onRegisterRefresh=${onRegisterRefresh}
        onChanged=${() => {
          load();
          if (onRefreshFleet) onRefreshFleet();
        }}
      />
    `;
  }

  return html`
    <div>
      ${actionNotice}
      ${error ? html`<${Notice} error=${error} onRetry=${load} />` : null}
      ${error && !jobs ? null : html`<${ActivityGroups}
        jobs=${jobs}
        includeMachine=${false}
        technical=${technical}
        canCancel=${canCancel}
        hrefForJob=${(job) =>
          routeHref({ section: 'machines', machine: machine.name, tab: 'activity', jobId: job.id })}
        onStopJob=${handleStop}
        emptyText=${`Nothing has run on ${machine.name} yet.`}
      />`}
    </div>
  `;
}

// ── The screen ───────────────────────────────────────────────────────────────────────────────

export function MachineDetail({
  machine,
  tab,
  jobId,
  wide,
  link,
  capsStore = null,
  onObserveTransferJobs = null,
  transferStartSeq = 0,
  onRegisterRefresh = null,
  nodeInfo,
  allowedSet,
  settings,
  files,
  projects = null,
  wakePending,
  onEnsureAwake,
  onRefreshFleet,
  onUpdateMachineSys,
  commandRuns,
  onCommandRunsChange,
}) {
  const technical = Boolean(settings?.technical);
  const current = MACHINE_TABS.includes(tab) ? tab : 'overview';
  const canWake = Boolean(machine.canWake) && (!allowedSet || allowedSet.has('power.wake'));
  const asking = machine.status === 'asking' || machine.asking;

  function openJob(id) {
    window.location.hash = routeHref({
      section: 'machines',
      machine: machine.name,
      tab: 'activity',
      jobId: id,
    });
  }

  async function handleStopJob(job) {
    await link.call('job.cancel', { id: job.id }, { on: machine.name });
    if (onRefreshFleet) onRefreshFleet();
  }

  if (current === 'overview') {
    return html`
      <${OverviewTab}
        key=${machine.name}
        machine=${machine}
        nodeInfo=${nodeInfo}
        link=${link}
        allowedSet=${allowedSet}
        technical=${technical}
        wide=${wide}
        wakePending=${wakePending}
        capsStore=${capsStore}
        onRegisterRefresh=${onRegisterRefresh}
        onEnsureAwake=${onEnsureAwake}
        onStopJob=${handleStopJob}
        onRefreshFleet=${onRefreshFleet}
        onUpdateMachineSys=${onUpdateMachineSys}
      />
    `;
  }

  if (current === 'files') return files;

  if (current === 'command') {
    const runs = commandRuns?.byMachine?.[machine.name] || [];
    const stream = html`
      <${CommandStream}
        machine=${machine}
        runs=${runs}
        canWake=${canWake}
        technical=${technical}
        allowedSet=${allowedSet}
        nodeInfo=${nodeInfo}
        onOpenJob=${openJob}
      />
    `;
    // On a phone the line is docked above the navigation (see `app.js`).
    if (!wide) return stream;
    return html`
      <div
        class="terminal"
        key=${machine.name}
        onClick=${(e) => {
          // A click that selected nothing lands on the line, like in any terminal.
          if (e.target.closest('a, button, input, label') || String(window.getSelection())) return;
          e.currentTarget.querySelector('.prompt input')?.focus({ preventScroll: true });
        }}
      >
        ${stream}
        ${machine.reachable || canWake
          ? html`
              <${CommandComposer}
                machine=${machine}
                link=${link}
                allowedSet=${allowedSet}
                runs=${runs}
                state=${commandRuns.drafts[machine.name]}
                onStateChange=${onCommandRunsChange.setDraft}
                onAppendRun=${onCommandRunsChange.appendRun}
                onUpdateRun=${onCommandRunsChange.updateRun}
                onClearRuns=${onCommandRunsChange.clearRuns}
                onEnsureAwake=${onEnsureAwake}
                autoFocus=${true}
              />
            `
          : null}
      </div>
    `;
  }

  if (!machine.reachable && !jobId) {
    return asking
      ? html`<div class="empty late" role="status">Checking ${machine.name}</div>`
      : html`
          <${OffState}
            machine=${machine}
            canWake=${canWake}
            wakePending=${wakePending}
            onEnsureAwake=${onEnsureAwake}
          />
        `;
  }

  if (current === 'services') {
    return html`
      <${ServicesTab}
        key=${machine.name}
        machine=${machine}
        link=${link}
        allowedSet=${allowedSet}
        technical=${technical}
        onRegisterRefresh=${onRegisterRefresh}
      />
    `;
  }

  if (current === 'projects') {
    if (projects) return projects;
    return html`
      <${ProjectsTab}
        key=${machine.name}
        machine=${machine}
        link=${link}
        allowedSet=${allowedSet}
        onOpenJob=${openJob}
        onRegisterRefresh=${onRegisterRefresh}
      />
    `;
  }

  return html`
    <${MachineActivityTab}
      key=${machine.name}
      machine=${machine}
      nodeInfo=${nodeInfo}
      link=${link}
      allowedSet=${allowedSet}
      technical=${technical}
      jobId=${jobId}
      onObserveTransferJobs=${onObserveTransferJobs}
      transferStartSeq=${transferStartSeq}
      onRegisterRefresh=${onRegisterRefresh}
      onRefreshFleet=${onRefreshFleet}
    />
  `;
}
