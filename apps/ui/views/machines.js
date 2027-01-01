// Machines screen: every machine is one calm row. A machine that is on draws its recent load as the
// floor of its row; a machine that is off has no line.

import { html, useState } from '../vendor/preact-htm.js';
import { MachineName, Notice, Trace } from './common.js';
import {
  formatMachineRowState,
  formatMachineStateLine,
  isSampleCurrent,
  loadHistory,
  machineFigures,
  machineLook,
  traceSpan,
} from '../lib/machine-monitor.js';
import { machineRefused } from '../lib/activity.js';
import { routeHref } from '../lib/route.js';
import { formatPairSyncNotice } from '../lib/settings.js';
import { MachineDetail, MachineTabs } from './machine.js';
import { OverviewLabelRow, useNow } from './machine-overview.js';
import { PowerButton } from './power.js';
import { SplitView } from './split-view.js';

/** How often the rows look at the clock, so an old figure says how old it is. */
const ROW_CLOCK_MS = 10_000;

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
function OnRow({ machine, selected, showMetrics, samples, windowMs, stepMs, now }) {
  const asking = isAskingMachine(machine);
  const figures = asking ? null : machineFigures(machine.sys);
  const look = asking ? null : machineLook(machine.sys, { figures: showMetrics });
  // The words, the dot and the line age together: all three ask how long the last sample counts.
  const newest = samples.length > 0 ? samples[samples.length - 1] : null;
  const old = !asking && newest !== null && !isSampleCurrent(newest, now);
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
        <span class="machine-word">${formatMachineRowState(machine, now, { seenAt: old ? newest.t : null })}</span>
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

function OffRow({ machine, selected, canWake, wakePending, now, onEnsureAwake }) {
  const href = routeHref({ section: 'machines', machine: machine.name, tab: 'overview' });
  const refused = machineRefused(machine);
  const mayWake = machine.canWake && canWake && !refused;
  // An open machine offers it in its own pane.
  const showWake = mayWake && !wakePending && !selected;
  // The group says "No access" for all of them.
  const state = refused && !wakePending ? null : formatMachineRowState(machine, now, { wakePending });

  function handleOpen(e) {
    if (mayWake && onEnsureAwake) {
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
  showMetrics,
  refreshMs,
  canWake,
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
                    canWake=${canWake}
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
  onUpdateMachineSys,
  commandRuns,
  onCommandRunsChange,
}) {
  const machines = snapshot?.machines || [];
  const canWake = allowedSet ? allowedSet.has('power.wake') : false;
  const showMetrics = settings?.showMetrics !== false;
  const showOffline = settings?.showOffline !== false;
  const syncBanner = formatPairSyncNotice(pairNotice, Boolean(settings?.technical));
  const justUpdated = updateState?.just_updated || null;
  const rolledBack = updateState?.rolled_back || null;

  const [filter, setFilter] = useState('');
  const needle = wide ? filter.trim().toLowerCase() : '';
  const shown = needle ? machines.filter((m) => m.name.toLowerCase().includes(needle)) : machines;
  // Asked and answering machines share one list in one order: an answer never moves a row.
  const onMachines = shown.filter((m) => m.reachable || isAskingMachine(m)).sort(byNodeThenName);
  const offMachines = shown.filter((m) => !m.reachable && !isAskingMachine(m));
  const answering = onMachines.filter((m) => m.reachable).length;
  const refused = offMachines.filter(machineRefused);
  const away = offMachines.filter((m) => !machineRefused(m));
  const shownOff = showOffline ? away : [];

  const selectedName = wide
    ? route.machine || machines.find((m) => m.reachable)?.name || machines[0]?.name || null
    : route.machine || null;
  const selectedMachine = machines.find((m) => m.name === selectedName) || null;
  const hasTopBanner = Boolean(error || rolledBack || justUpdated || syncBanner);

  const onWords = answering > 0 ? `${answering} on` : 'Checking';
  const offWords = `${away.length} off`;
  const legend = showMetrics && onMachines.length > 0 ? html`<${FiguresLegend} />` : null;
  // In the split view the first section's label sits in the pane's own label row.
  const labelInPane = wide && !hasTopBanner;
  const onLabel = labelInPane
    ? null
    : wide || legend
      ? html`<p class="label label-row">${wide ? html`<span>${onWords}</span>` : html`<span></span>`}${legend}</p>`
      : null;
  const offLabel =
    labelInPane && onMachines.length === 0 ? null : html`<p class="label">${wide ? offWords : 'Off'}</p>`;

  const listColumn = html`
    <section>
      ${error ? html`<${Notice} error=${error} />` : null}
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
            <div class="update-note" role="status">
              ${justUpdated.notes
                ? html`
                    <button type="button" class="update-note-link" onClick=${onOpenWhatIsNew}>
                      <span>Updated to ${justUpdated.version}</span>
                      <span class="update-note-action">What is new</span>
                    </button>
                  `
                : html`<span class="update-note-text">Updated to ${justUpdated.version}</span>`}
              <button
                type="button"
                class="update-note-dismiss"
                aria-label="Dismiss update notice"
                onClick=${onDismissUpdateNotice}
              >
                ×
              </button>
            </div>
          `
        : null}
      ${syncBanner
        ? html`
            <${Notice}
              title=${syncBanner.title}
              hint=${syncBanner.detail}
              kind=${syncBanner.kind}
              onDismiss=${onDismissPairNotice}
            />
          `
        : null}

      ${machines.length === 0
        ? loading
          ? html`<${FleetPlaceholder} />`
          : html`
              <div class="empty">
                <span>No machines yet.</span>
                <a class="btn" href=${routeHref({ section: 'settings', page: 'connections' })}>Add a machine</a>
              </div>
            `
        : onMachines.length + shownOff.length + refused.length === 0
          ? html`<div class="empty" role="status">${needle ? 'No machine has that name.' : 'Every machine is off.'}</div>`
          : html`
              <${FleetRows}
                on=${onMachines}
                off=${shownOff}
                refused=${refused}
                onLabel=${onLabel}
                offLabel=${offLabel}
                selectedName=${wide ? selectedName : null}
                showMetrics=${showMetrics}
                refreshMs=${(settings?.refreshSeconds || 0) * 1000}
                canWake=${canWake}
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

    const effectiveTab = route.tab && route.tab !== 'more' ? route.tab : 'overview';
    const selectedWakePending = selectedMachine ? Boolean(wakePendingSet?.has(selectedMachine.name)) : false;
    const dotClass = selectedMachine
      ? isAskingMachine(selectedMachine)
        ? 'dot asking'
        : !selectedMachine.reachable
          ? 'dot off'
          : 'dot'
      : 'dot off';

    let rightLabel = null;
    if (selectedMachine) {
      if (projects) {
        rightLabel = html`<h3 class="split-label-text over-rows">Add a project</h3>`;
      } else if (effectiveTab === 'overview') {
        // A machine that does not answer has an Overview that says so itself, with what to do about it.
        rightLabel = selectedMachine.reachable
          ? html`
              <${OverviewLabelRow} machine=${selectedMachine} link=${link} capsStore=${capsStore} allowedSet=${allowedSet} />
            `
          : null;
      } else if (selectedMachine.reachable || isAskingMachine(selectedMachine)) {
        // What is off or refuses says so in the pane.
        rightLabel = html`
          <span class="split-label-text over-rows">
            ${formatMachineStateLine(selectedMachine, Date.now(), { wakePending: selectedWakePending })}
          </span>
        `;
      }
    }

    return html`
      <${SplitView}
        leftTitle="Machines"
        leftTools=${html`
          <input type="search" class="input plain" placeholder="Filter machines" aria-label="Filter machines"
            value=${filter} onInput=${(e) => setFilter(e.currentTarget.value)}
            onKeyDown=${(e) => {
              if (e.key !== 'Enter' || e.isComposing) return;
              const first = onMachines[0] || shownOff[0];
              if (first) location.hash = routeHref({ section: 'machines', machine: first.name });
            }} />
        `}
        leftLabel=${leftLabel}
        leftLabelFact=${labelInPane ? legend : null}
        leftBody=${listColumn}
        onLeftRefresh=${onRefresh}
        rightTitle=${selectedMachine
          ? html`
              <span class=${dotClass} aria-hidden="true"></span>
              <span class="pane-title-text"><${MachineName} name=${selectedMachine.name} /></span>
            `
          : null}
        rightActions=${selectedMachine ? html`<${PowerButton} machine=${selectedMachine} />` : null}
        rightTools=${selectedMachine
          ? html`<${MachineTabs} machineName=${selectedMachine.name} tab=${route.tab} />`
          : null}
        rightLabel=${rightLabel}
        onRightRefresh=${onScreenRefresh}
        rightEmpty=${selectedMachine
          ? null
          : route.machine && !loading && machines.length > 0
            ? `There is no machine called ${route.machine}.`
            : 'Choose a machine on the left.'}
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
          : null}
      />
    `;
  }

  if (route.machine && selectedMachine) {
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

  if (route.machine && !loading && machines.length > 0) {
    return html`
      <div class="empty" role="status">
        <span>There is no machine called ${route.machine}.</span>
        <a class="btn" href="#/machines">All machines</a>
      </div>
    `;
  }

  return listColumn;
}
