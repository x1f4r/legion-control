// The screens behind `#/actions`: the "Jump to" index as a page, one action with its machine still
// to choose, and, in technical mode, every tool.

import { html } from '../vendor/preact-htm.js';
import { findActionById } from '../lib/actions.js';
import { machineStanding } from '../lib/activity.js';
import { NOT_SAID } from '../lib/capabilities.js';
import { machineDot } from '../lib/fleet.js';
import { formatMachineStateLine } from '../lib/machine-monitor.js';
import { routeHref } from '../lib/route.js';
import { mayWake } from '../lib/wake.js';
import { CutOff, Loading, MachineName, Notice, useCutOff } from './common.js';
import { JumpPage } from './jump.js';
import { TAB_LABELS } from './machine.js';
import { NoTools, ToolDetail, ToolsView } from './tools.js';

/**
 * The machines an action can run on, and whether others are still asked (`isAsking`). `hrefFor` makes
 * a row a link, otherwise it calls `onPick`.
 */
function MachinePicker({ machines, isAsking, hrefFor = null, onPick, emptyText }) {
  const cutOff = useCutOff();
  if (machines.length === 0) {
    if (isAsking) return html`<${Loading} label="Checking machines" />`;
    return cutOff ? html`<${CutOff} />` : html`<div class="empty">${emptyText}</div>`;
  }
  return html`
    <div class="list picker">
      ${machines.map((m) => {
        const row = html`
          <span
            class=${machineDot(m)}
            aria-hidden="true"
          ></span>
          <span class="body">
            <span class="title"><${MachineName} name=${m.name} /></span>
            <span class="sub">${formatMachineStateLine(m)}</span>
          </span>
        `;
        return hrefFor && m.reachable
          ? html`<a key=${m.name} class="row" href=${hrefFor(m)}>${row}</a>`
          : html`<button type="button" key=${m.name} class="row" onClick=${() => onPick(m)}>${row}</button>`;
      })}
    </div>
  `;
}

function ActionDetail({
  action,
  snapshot,
  nodeInfo,
  link,
  folderChanges,
  allowedSet,
  capsStore,
  allowedOnMachine,
  technical,
  onPower,
  onRequestConfirm,
  onEnsureAwake,
}) {
  const machines = snapshot?.machines || [];
  const allowedHere = (m) => m.reachable && allowedOnMachine(m.name);
  const on = machines.filter((m) => m.reachable && (allowedHere(m)?.has(action?.tool) ?? true));
  const wakeable = machines.filter((m) => machineStanding(m) === 'off' && mayWake(m, allowedSet));
  const isAsking = !snapshot || machines.some((m) => machineStanding(m) === 'asking' || allowedHere(m) === NOT_SAID);
  // That some are on and refuse is no reason to say that none is.
  const noneText = machines.some((m) => m.reachable) ? 'No machine lets this device do that.' : 'No machine is on.';

  if (!action) return html`<div class="empty">That action is not available here.</div>`;
  if (!action.allowed) return html`<${Notice} kind="neutral" title=${`${action.reason}.`} />`;

  if (action.kind === 'wake') {
    return html`
      <${MachinePicker}
        machines=${wakeable}
        isAsking=${isAsking}
        onPick=${(m) => onPower(m, { tool: action.tool, args: { machine: m.name } })}
        emptyText="No machine that is off can be woken."
      />
    `;
  }

  if (action.kind === 'power') {
    return html`
      <${MachinePicker}
        machines=${on}
        isAsking=${isAsking}
        onPick=${(m) => {
          // Which system to start is a choice of its own, made in the machine's power menu.
          if (action.id === 'restart' && m.power?.targets?.length > 0) {
            window.location.hash = routeHref({ section: 'machines', machine: m.name, power: true });
          } else {
            onPower(m, { tool: action.tool, args: {} });
          }
        }}
        emptyText=${noneText}
      />
    `;
  }

  if (action.kind === 'tab') {
    const hrefFor = (m) => routeHref({ section: 'machines', machine: m.name, tab: action.tab });
    return html`
      <${MachinePicker}
        machines=${[...on, ...wakeable]}
        isAsking=${isAsking}
        hrefFor=${hrefFor}
        onPick=${(m) =>
          onEnsureAwake(m, {
            kind: 'screen',
            label: `open ${TAB_LABELS[action.tab]} on ${m.name}`,
            onContinue: () => {
              window.location.hash = hrefFor(m);
            },
          })}
        emptyText=${noneText}
      />
    `;
  }

  if (!action.spec) {
    return html`<${NoTools} machines=${machines} capsStore=${capsStore} onEnsureAwake=${onEnsureAwake}>That action is not available here.<//>`;
  }

  return html`
    <div class="action-form">
      <${ToolDetail}
        key=${action.spec.name}
        tool=${action.spec}
        allowed=${action.allowed}
        initialTarget="local"
        hideTargetPicker=${!technical}
        nodeInfo=${nodeInfo}
        machines=${machines}
        link=${link}
        folderChanges=${folderChanges}
        technical=${technical}
        onRequestConfirm=${onRequestConfirm}
        onEnsureAwake=${onEnsureAwake}
      />
    </div>
  `;
}

export function ActionsView({
  route,
  tools,
  allowedSet,
  capsStore,
  allowedOnMachine,
  nodeInfo,
  snapshot,
  link,
  folderChanges = null,
  settings,
  wide,
  jumpSource,
  onJump,
  onPower,
  onRequestConfirm,
  onEnsureAwake,
}) {
  const technical = Boolean(settings?.technical);

  if (route.allTools) {
    return html`
      <${ToolsView}
        route=${route}
        tools=${tools}
        allowedSet=${allowedSet}
        capsStore=${capsStore}
        nodeInfo=${nodeInfo}
        snapshot=${snapshot}
        link=${link}
        folderChanges=${folderChanges}
        wide=${wide}
        technical=${technical}
        onRequestConfirm=${onRequestConfirm}
        onEnsureAwake=${onEnsureAwake}
      />
    `;
  }

  if (!route.action) return html`<${JumpPage} source=${jumpSource} wide=${wide} onChoose=${onJump} />`;

  return html`
    <${ActionDetail}
      key=${route.action}
      action=${findActionById(route.action, tools, allowedSet, nodeInfo?.whoami)}
      snapshot=${snapshot}
      nodeInfo=${nodeInfo}
      link=${link}
      folderChanges=${folderChanges}
      allowedSet=${allowedSet}
      capsStore=${capsStore}
      allowedOnMachine=${allowedOnMachine}
      technical=${technical}
      onPower=${onPower}
      onRequestConfirm=${onRequestConfirm}
      onEnsureAwake=${onEnsureAwake}
    />
  `;
}
