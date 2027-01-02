// One machine's screen: its sections, and the strip that switches between them.

import { html, useEffect, useRef, useState } from '../vendor/preact-htm.js';
import { MachineAway, UnreadNotice } from './common.js';
import { ActivityDetail, ActivityGroups, stopJob, stoppingJob, useAction, useLiveTransferPolling } from './activity.js';
import { useLastSaid } from './kept.js';
import { leaveOverlay } from './menu.js';
import { commandAccess, CommandComposer, CommandStream, hasCommandLine } from './command.js';
import { OverviewTab } from './machine-overview.js';
import { ProjectsTab } from './projects.js';
import { ServicesTab } from './services.js';
import { callWithTimeout, DETAIL_TIMEOUT_MS } from '../lib/fleet.js';
import { shortName } from '../lib/format.js';
import { MACHINE_TABS, routeHref } from '../lib/route.js';

export const TAB_LABELS = {
  overview: 'Overview',
  files: 'Files',
  command: 'Command',
  services: 'Services',
  projects: 'Projects',
  activity: 'Activity',
};

/** The sections of a machine, the same strip on every size. */
export function MachineTabs({ machineName, tab }) {
  const current = MACHINE_TABS.includes(tab) ? tab : 'overview';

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
    <div class="tabs" role="tablist" aria-label=${`${machineName} sections`} onKeyDown=${keyDown}>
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

// ── Activity on this machine ─────────────────────────────────────────────────────────────────

const lastJobs = new Map();
const NO_LIST = { jobs: null, truncated: false };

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
  const [{ jobs, truncated }, setList] = useLastSaid(lastJobs, machine.name, NO_LIST);
  const [error, setError] = useState(null);
  const [act, actionNotice] = useAction(technical);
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
      setList({ jobs: list, truncated: Boolean(res?.truncated) });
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
      await stopJob(link, job.id, on);
      await load();
      if (onRefreshFleet) onRefreshFleet();
    }, stoppingJob(job, on, technical));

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
      ${error ? html`<${UnreadNotice} error=${error} onRetry=${load} />` : null}
      ${error && !jobs ? null : html`<${ActivityGroups}
        jobs=${jobs}
        includeMachine=${false}
        technical=${technical}
        canStop=${() => canCancel}
        hrefForJob=${(job) =>
          routeHref({ section: 'machines', machine: machine.name, tab: 'activity', jobId: job.id })}
        onStopJob=${handleStop}
        emptyText=${`Nothing has run on ${shortName(machine.name)} yet.`}
        from=${machine.name}
      />`}
      ${truncated ? html`<p class="section-note">The latest ${jobs.length}. Older ones are under Activity.</p>` : null}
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
  allowedOnMachine,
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
  const allowedHere = allowedOnMachine(machine.name);
  const allowedToRun = commandAccess(allowedHere);
  const current = MACHINE_TABS.includes(tab) ? tab : 'overview';
  const away = machine.reachable
    ? null
    : html`
        <${MachineAway}
          machine=${machine}
          allowedSet=${allowedSet}
          wakePending=${wakePending}
          technical=${technical}
          onEnsureAwake=${onEnsureAwake}
        />
      `;

  function openJob(id) {
    window.location.hash = routeHref({
      section: 'machines',
      machine: machine.name,
      tab: 'activity',
      jobId: id,
    });
  }

  async function handleStopJob(job) {
    await stopJob(link, job.id, machine.name);
    if (onRefreshFleet) onRefreshFleet();
  }

  if (current === 'overview') {
    return html`
      <${OverviewTab}
        key=${machine.name}
        machine=${machine}
        nodeInfo=${nodeInfo}
        link=${link}
        allowedSet=${allowedHere}
        technical=${technical}
        wide=${wide}
        away=${away}
        capsStore=${capsStore}
        onRegisterRefresh=${onRegisterRefresh}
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
      ${away && runs.length === 0
        ? null
        : html`
            <${CommandStream}
              machine=${machine}
              runs=${runs}
              technical=${technical}
              allowedSet=${allowedToRun}
              nodeInfo=${nodeInfo}
              onOpenJob=${openJob}
            />
          `}
      ${away}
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
        ${hasCommandLine(machine, allowedSet, commandRuns.drafts[machine.name])
          ? html`
              <${CommandComposer}
                machine=${machine}
                link=${link}
                allowedSet=${allowedToRun}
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

  if (current === 'services') {
    return html`
      <${ServicesTab}
        key=${machine.name}
        machine=${machine}
        away=${away}
        link=${link}
        allowedSet=${allowedHere}
        technical=${technical}
        onRegisterRefresh=${onRegisterRefresh}
      />
    `;
  }

  if (current === 'projects') {
    if (projects) return away || projects;
    return html`
      <${ProjectsTab}
        key=${machine.name}
        machine=${machine}
        away=${away}
        link=${link}
        allowedSet=${allowedHere}
        onOpenJob=${openJob}
        onRegisterRefresh=${onRegisterRefresh}
      />
    `;
  }

  if (away && !jobId) return away;

  return html`
    <${MachineActivityTab}
      key=${machine.name}
      machine=${machine}
      nodeInfo=${nodeInfo}
      link=${link}
      allowedSet=${allowedHere}
      technical=${technical}
      jobId=${jobId}
      onObserveTransferJobs=${onObserveTransferJobs}
      transferStartSeq=${transferStartSeq}
      onRegisterRefresh=${onRegisterRefresh}
      onRefreshFleet=${onRefreshFleet}
    />
  `;
}
