// Machines screen: every machine is one calm row. A machine that is on draws its recent load as the
// floor of its row; a machine that is off has no line.

import { html } from '../vendor/preact-htm.js';
import { Empty, MachineName, Notice, PassingNote, Trace, UnreadNotice } from './common.js';
import {
  formatMachineRowState,
  isSampleCurrent,
  loadHistory,
  machineFigures,
  machineLook,
  traceSpan,
} from '../lib/machine-monitor.js';
import { machineRefused } from '../lib/activity.js';
import { isCutOff } from '../lib/errors.js';
import { formatRelativeTime } from '../lib/format.js';
import { routeHref } from '../lib/route.js';
import { formatPairSyncNotice } from '../lib/settings.js';
import { mayWake } from '../lib/wake.js';
import { keepState } from './kept.js';
import { MachineDetail, MachineTabs } from './machine.js';
import { MachineState, useNow } from './machine-overview.js';
import { PowerButton } from './power.js';
import { SplitView } from './split-view.js';

/** How often the rows look at the clock, so an old figure says how old it is. */
const ROW_CLOCK_MS = 10_000;
/** As many machines are found faster by looking than by typing. */
const SEEN_AT_A_GLANCE = 6;
/** What is typed into the filter. */
const view = keepState();

function isAskingMachine(m) {
  return !m.reachable && (m.status === 'asking' || Boolean(m.asking));
}

function byNodeThenName(a, b) {
  const rank = (m) => (m.isLocalComputer ? 0 : m.thisNode ? 1 : 2);
  return rank(a) - rank(b) || (a.name < b.name ? -1 : a.name > b.name ? 1 : 0);
}

/**
 * A machine that is on, or being asked. Both have the same shape, so an answer fills the row in
 * and moves nothing.
 */
function OnRow({ machine, selected, cutOff, showMetrics, samples, windowMs, stepMs, now }) {
  const asking = isAskingMachine(machine);
  const figures = asking ? null : machineFigures(machine.sys);
  const look = asking ? null : machineLook(machine.sys, { figures: showMetrics });
  // The words, the dot and the line age together: all three ask how long the last sample counts.
  const newest = samples.length > 0 ? samples[samples.length - 1] : null;
  const old = !asking && newest !== null && !isSampleCurrent(newest, now);
  const seen = machine.lastSeenAt ? formatRelativeTime(machine.lastSeenAt, now) : '';
  const words = asking && cutOff
    ? seen && `Last seen ${seen}`
    : formatMachineRowState(machine, now, { seenAt: old ? newest.t : null });
  const cls = ['machine', asking ? 'asking' : '', old ? 'old' : '', showMetrics ? '' : 'plain', selected ? 'selected' : '']
    .filter(Boolean)
    .join(' ');
  return html`
    <a
      class=${cls}
      href=${routeHref({ section: 'machines', machine: machine.name, tab: 'overview' })}
      aria-current=${selected ? 'true' : undefined}
    >
      <span class="machine-head">
        <strong class="machine-name"><${MachineName} name=${machine.name} /></strong>
        ${look ? html`<span class="machine-look">${look}</span>` : null}
      </span>
      <span class="machine-line">
        <span class="machine-word">${words}</span>
        ${showMetrics && figures
          ? html`
              <span class="machine-figures">
                ${figures.map(
                  (f) => html`
                    <span key=${f.id} class=${f.look ? 'look' : undefined}>
                      <span class="machine-aside">${f.label} </span>${f.pct === null ? '' : `${f.pct}%`}
                    </span>
                  `,
                )}
              </span>
            `
          : null}
      </span>
      ${showMetrics
        ? html`
            <${Trace}
              samples=${samples}
              amber=${look === 'Running hot'}
              windowMs=${windowMs}
              stepMs=${stepMs || undefined}
              nowMs=${now}
            />
          `
        : null}
    </a>
  `;
}

function OffRow({ machine, selected, allowedSet, wakePending, now, onEnsureAwake }) {
  const href = routeHref({ section: 'machines', machine: machine.name, tab: 'overview' });
  const refused = machineRefused(machine);
  const wakeable = mayWake(machine, allowedSet);
  // An open machine offers it in its own pane.
  const showWake = wakeable && !wakePending && !selected;
  // The group says "No access" for all of them.
  const state = refused && !wakePending ? null : formatMachineRowState(machine, now, { wakePending });

  function handleOpen(e) {
    if (wakeable && onEnsureAwake) {
      e.preventDefault();
      onEnsureAwake(machine, {
        kind: 'screen',
        label: `open ${machine.name}`,
        onContinue: () => {
          window.location.hash = href;
        },
      });
    }
  }

  return html`
    <div class=${['machine off', wakePending ? 'waking' : '', selected ? 'selected' : ''].filter(Boolean).join(' ')}>
      <a class="machine-link" href=${href} aria-current=${selected ? 'true' : undefined} onClick=${handleOpen}>
        <strong class="machine-name"><${MachineName} name=${machine.name} /></strong>
        <span class="machine-aside">${refused ? 'No access ' : 'Off '}</span>
        ${state ? html`<span class="machine-word">${state}</span>` : null}
      </a>
      ${showWake
        ? html`
            <button
              type="button"
              class="btn small"
              aria-label=${`Wake ${machine.name}`}
              onClick=${() => onEnsureAwake?.(machine, { kind: 'wake', immediate: true, forgettable: true })}
            >
              Wake
            </button>
          `
        : null}
    </div>
  `;
}

/** What the three figures of every row are, said once above them. */
function FiguresLegend() {
  return html`<span class="split-label-fact fleet-legend">Processor, memory, storage</span>`;
}

/** The rows, on one clock: every trace shows the same stretch of time. */
function FleetRows({
  on,
  off,
  refused,
  onLabel,
  offLabel,
  selectedName,
  cutOff,
  showMetrics,
  refreshMs,
  allowedSet,
  wakePendingSet,
  onEnsureAwake,
  link,
}) {
  const clock = useNow(true, link, ROW_CLOCK_MS);
  // A reply can land between two beats of that clock: never draw it in the future.
  const now = Math.max(clock, Date.now());
  const series = on.map((m) => loadHistory.get(m.name, 'cpu', now));
  const windowMs = traceSpan(series, now);
  return html`
    ${on.length > 0
      ? html`
          ${onLabel}
          <div class="list fleet">
            ${on.map(
              (m, i) => html`
                <${OnRow}
                  key=${m.name}
                  machine=${m}
                  selected=${m.name === selectedName}
                  cutOff=${cutOff}
                  showMetrics=${showMetrics}
                  samples=${series[i]}
                  windowMs=${windowMs}
                  stepMs=${refreshMs}
                  now=${now}
                />
              `,
            )}
          </div>
        `
      : null}
    ${[
      [offLabel, off],
      [html`<p class="label">No access</p>`, refused],
    ].map(([label, rows], i) =>
      rows.length > 0
        ? html`
            ${label}
            <div class="list fleet" key=${i}>
              ${rows.map(
                (m) => html`
                  <${OffRow}
                    key=${m.name}
                    machine=${m}
                    selected=${m.name === selectedName}
                    allowedSet=${allowedSet}
                    wakePending=${Boolean(wakePendingSet?.has(m.name))}
                    now=${now}
                    onEnsureAwake=${onEnsureAwake}
                  />
                `,
              )}
            </div>
          `
        : null,
    )}
  `;
}

/** The shape the list will take, until the first machine is known. */
function FleetPlaceholder() {
  return html`
    <div class="list fleet" role="status">
      <span class="machine-aside">Looking for machines…</span>
      ${[0, 1, 2].map(
        (i) => html`
          <div class="machine asking" key=${i} aria-hidden="true">
            <span class="machine-head"><span class="machine-blank"></span></span>
            <span class="machine-line"></span>
            <${Trace} samples=${[]} />
          </div>
        `,
      )}
    </div>
  `;
}

export function MachinesView({
  snapshot,
  error,
  pairNotice,
  onDismissPairNotice,
  updateState,
  onOpenWhatIsNew,
  onDismissUpdateNotice,
  loading,
  shownName = null,
  wide,
  route,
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
  onScreenRefresh = null,
  wakePendingSet,
  onEnsureAwake,
  onRefresh,
  onAskAgain,
  onUpdateMachineSys,
  commandRuns,
  onCommandRunsChange,
}) {
  const machines = snapshot?.machines || [];
  const showMetrics = settings?.showMetrics !== false;
  const showOffline = settings?.showOffline !== false;
  const syncBanner = formatPairSyncNotice(pairNotice, Boolean(settings?.technical));
  const justUpdated = updateState?.just_updated || null;
  const rolledBack = updateState?.rolled_back || null;

  const { filter = '' } = view.use('list');
  const canFilter = wide && machines.length > SEEN_AT_A_GLANCE;
  const needle = canFilter ? filter.trim().toLowerCase() : '';
  const shown = needle ? machines.filter((m) => m.name.toLowerCase().includes(needle)) : machines;
  // Asked and answering machines share one list in one order: an answer never moves a row.
  const onMachines = shown.filter((m) => m.reachable || isAskingMachine(m)).sort(byNodeThenName);
  const offMachines = shown.filter((m) => !m.reachable && !isAskingMachine(m));
  const answering = onMachines.filter((m) => m.reachable).length;
  const refused = offMachines.filter(machineRefused);
  const away = offMachines.filter((m) => !machineRefused(m));
  const shownOff = showOffline ? away : [];

  const selectedName = route.machine || shownName;
  const selectedMachine = machines.find((m) => m.name === selectedName) || null;
  const unknown =
    route.machine && !selectedMachine && machines.length > 0
      ? html`<${Empty}>There is no machine called ${route.machine}.<//>`
      : null;
  const cutOff = isCutOff(error);
  const errorNotice = !error
    ? null
    : cutOff
      ? html`<${UnreadNotice} error=${error} title=${error.message} onRetry=${onRefresh} onAsk=${onAskAgain} />`
      : html`<${Notice} error=${error} />`;
  const hasTopBanner = Boolean(error || rolledBack || justUpdated || syncBanner);

  const onWords = cutOff ? '' : answering > 0 ? `${answering} on` : 'Checking';
  const offWords = `${away.length} off`;
  const legend = showMetrics && onMachines.length > 0 ? html`<${FiguresLegend} />` : null;
  // In the split view the first section's label sits in the pane's own label row.
  const labelInPane = wide && !hasTopBanner;
  const onLabel = labelInPane
    ? null
    : (wide && onWords) || legend
      ? html`<p class="label label-row">${wide ? html`<span>${onWords}</span>` : html`<span></span>`}${legend}</p>`
      : null;
  const offLabel =
    labelInPane && onMachines.length === 0 ? null : html`<p class="label">${wide ? offWords : 'Off'}</p>`;

  const listColumn = html`
    <section class="machine-list">
      ${errorNotice}
      ${rolledBack
        ? html`
            <${Notice}
              title=${`Kept version ${updateState?.current?.version || ''}`.trim()}
              hint=${rolledBack.reason ||
                `Version ${rolledBack.version} did not start cleanly, so Legion kept the previous copy.`}
              kind="warn"
              onDismiss=${onDismissUpdateNotice}
            />
          `
        : null}
      ${justUpdated
        ? html`
            <${PassingNote} label="Dismiss update notice" onDismiss=${onDismissUpdateNotice}>
              ${justUpdated.notes
                ? html`
                    <button type="button" class="update-note-link" onClick=${onOpenWhatIsNew}>
                      <span>Updated to ${justUpdated.version}</span>
                      <span class="update-note-action">What is new</span>
                    </button>
                  `
                : html`<span class="update-note-text">Updated to ${justUpdated.version}</span>`}
            <//>
          `
        : null}
      ${syncBanner
        ? html`
            <${PassingNote} onDismiss=${onDismissPairNotice}>
              <span class="update-note-text">${[syncBanner.title, syncBanner.detail].filter(Boolean).join(' ')}</span>
            <//>
          `
        : null}

      ${machines.length === 0
        ? loading
          ? html`<${FleetPlaceholder} />`
          : html`
              <${Empty}
                action=${{ label: 'Add a machine', href: routeHref({ section: 'settings', page: 'connections' }) }}
              >
                No machines yet.
              <//>
            `
        : onMachines.length + shownOff.length + refused.length === 0
          ? html`<div class="empty" role="status">${needle ? 'Nothing found.' : 'Every machine is off.'}</div>`
          : html`
              <${FleetRows}
                on=${onMachines}
                off=${shownOff}
                refused=${refused}
                onLabel=${onLabel}
                offLabel=${offLabel}
                selectedName=${wide ? selectedName : null}
                cutOff=${cutOff}
                showMetrics=${showMetrics}
                refreshMs=${(settings?.refreshSeconds || 0) * 1000}
                allowedSet=${allowedSet}
                wakePendingSet=${wakePendingSet}
                onEnsureAwake=${onEnsureAwake}
                link=${link}
              />
            `}
    </section>
  `;

  if (wide) {
    const leftLabel = labelInPane && (onMachines.length > 0 || shownOff.length > 0)
      ? html`<span class="split-label-text fleet-count">${onMachines.length > 0 ? onWords : offWords}</span>`
      : null;

    const selectedWakePending = selectedMachine ? Boolean(wakePendingSet?.has(selectedMachine.name)) : false;
    const dotClass = selectedMachine
      ? isAskingMachine(selectedMachine)
        ? 'dot asking'
        : !selectedMachine.reachable || cutOff
          ? 'dot off'
          : 'dot'
      : 'dot off';

    return html`
      <${SplitView}
        leftTitle="Machines"
        leftTools=${canFilter ? html`
          <input type="search" class="input plain" placeholder="Filter machines" aria-label="Filter machines"
            value=${filter} onInput=${(e) => view.patch('list', { filter: e.currentTarget.value })}
            onKeyDown=${(e) => {
              if (e.key !== 'Enter' || e.isComposing || !filter.trim()) return;
              const first = onMachines[0] || shownOff[0];
              if (first) location.hash = routeHref({ section: 'machines', machine: first.name });
            }} />
        ` : null}
        leftLabel=${leftLabel}
        leftLabelFact=${labelInPane ? legend : null}
        leftBody=${listColumn}
        onLeftRefresh=${onRefresh}
        rightTitle=${selectedMachine
          ? html`
              <span class=${dotClass} aria-hidden="true"></span>
              <span class="pane-title-words" data-tauri-drag-region>
                <span class="pane-title-text" data-tauri-drag-region><${MachineName} name=${selectedMachine.name} /></span>
                ${selectedMachine.reachable && !cutOff
                  ? html`<${MachineState} key=${selectedMachine.name} machine=${selectedMachine} link=${link} />`
                  : null}
              </span>
            `
          : null}
        rightActions=${selectedMachine ? html`<${PowerButton} machine=${selectedMachine} />` : null}
        rightTools=${selectedMachine
          ? html`<${MachineTabs} machineName=${selectedMachine.name} tab=${route.tab} />`
          : null}
        rightLabel=${selectedMachine && projects ? html`<h3 class="split-label-text over-rows">Add a project</h3>` : null}
        onRightRefresh=${onScreenRefresh}
        rightBody=${selectedMachine
          ? html`
              <${MachineDetail}
                machine=${selectedMachine}
                tab=${route.tab || 'overview'}
                jobId=${route.jobId || null}
                wide=${true}
                link=${link}
                capsStore=${capsStore}
                onObserveTransferJobs=${onObserveTransferJobs}
                transferStartSeq=${transferStartSeq}
                onRegisterRefresh=${onRegisterRefresh}
                nodeInfo=${nodeInfo}
                allowedSet=${allowedSet}
                settings=${settings}
                files=${files}
                projects=${projects}
                wakePending=${selectedWakePending}
                onEnsureAwake=${onEnsureAwake}
                onRefreshFleet=${onRefresh}
                onUpdateMachineSys=${onUpdateMachineSys}
                commandRuns=${commandRuns}
                onCommandRunsChange=${onCommandRunsChange}
              />
            `
          : unknown}
      />
    `;
  }

  if (route.machine && selectedMachine) {
    // Nothing is known of it yet, and nothing can be asked.
    if (cutOff && isAskingMachine(selectedMachine)) return errorNotice;
    return html`
      <${MachineDetail}
        machine=${selectedMachine}
        tab=${route.tab || 'overview'}
        jobId=${route.jobId || null}
        wide=${false}
        link=${link}
        capsStore=${capsStore}
        onObserveTransferJobs=${onObserveTransferJobs}
        transferStartSeq=${transferStartSeq}
        onRegisterRefresh=${onRegisterRefresh}
        nodeInfo=${nodeInfo}
        allowedSet=${allowedSet}
        settings=${settings}
        files=${files}
        wakePending=${Boolean(wakePendingSet?.has(selectedMachine.name))}
        onEnsureAwake=${onEnsureAwake}
        onRefreshFleet=${onRefresh}
        onUpdateMachineSys=${onUpdateMachineSys}
        commandRuns=${commandRuns}
        onCommandRunsChange=${onCommandRunsChange}
      />
    `;
  }

  return unknown || listColumn;
}
