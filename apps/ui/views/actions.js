// The screens behind `#/actions`: the "Jump to" index as a page, one action with its machine still
// to choose, and, in technical mode, every tool.

import { html, useState } from '../vendor/preact-htm.js';
import { findActionById } from '../lib/actions.js';
import { formatMachineStatusPhrase } from '../lib/activity.js';
import { machineDot } from '../lib/fleet.js';
import { routeHref } from '../lib/route.js';
import { mayWake } from '../lib/wake.js';
import { CutOff, MachineName, Notice, useCutOff } from './common.js';
import { JumpPage } from './jump.js';
import { NoTools, ToolDetail, ToolsView } from './tools.js';

/** The machines an action can run on. `hrefFor` makes a row a link, otherwise it calls `onPick`. */
function MachinePicker({ machines, hrefFor = null, onPick, emptyText }) {
  const cutOff = useCutOff();
  if (machines.length === 0) return cutOff ? html`<${CutOff} />` : html`<div class="empty">${emptyText}</div>`;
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
            <span class="sub">${formatMachineStatusPhrase(m)}</span>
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
  technical,
  onPower,
  onRequestConfirm,
  onEnsureAwake,
}) {
  const [picked, setPicked] = useState(null);
  const machines = snapshot?.machines || [];
  const on = machines.filter((m) => m.reachable);
  const wakeable = machines.filter((m) => !m.reachable && mayWake(m, allowedSet));

  if (!action) return html`<div class="empty">That action is not available here.</div>`;
  if (!action.allowed) return html`<${Notice} kind="neutral" title=${`${action.reason}.`} />`;

  if (action.kind === 'wake') {
    return html`
      <${MachinePicker}
        machines=${wakeable}
        onPick=${(m) => onPower(m, { tool: action.tool, args: { machine: m.name } })}
        emptyText="No machine that is off can be woken."
      />
    `;
  }

  if (action.kind === 'power') {
    return html`
      <${MachinePicker}
        machines=${on}
        onPick=${(m) => {
          // Which system to start is a choice of its own, made in the machine's power menu.
          if (action.id === 'restart' && m.power?.targets?.length > 0) {
            window.location.hash = routeHref({ section: 'machines', machine: m.name, power: true });
          } else {
            onPower(m, { tool: action.tool, args: {} });
          }
        }}
        emptyText="No machine is on."
      />
    `;
  }

  if (action.kind === 'tab') {
    const hrefFor = (m) => routeHref({ section: 'machines', machine: m.name, tab: action.tab });
    return html`
      <${MachinePicker}
        machines=${[...on, ...wakeable]}
        hrefFor=${hrefFor}
        onPick=${(m) =>
          onEnsureAwake(m, {
            kind: action.tab === 'files' || action.tab === 'command' ? action.tab : 'action',
            label: action.tab === 'files' ? 'open its files' : `open ${action.tab} on ${m.name}`,
            forgettable: true,
            onContinue: () => {
              window.location.hash = hrefFor(m);
            },
          })}
        emptyText="No machine is on."
      />
    `;
  }

  if (!action.spec) {
    return html`<${NoTools} machines=${machines} onEnsureAwake=${onEnsureAwake}>That action is not available here.<//>`;
  }

  if (action.pick && !picked) {
    return html`
      <${MachinePicker}
        machines=${[...on, ...wakeable]}
        onPick=${(m) => {
          if (m.reachable) setPicked(m.name);
          else {
            onEnsureAwake(m, {
              kind: 'action',
              label: `run ${action.title}`,
              forgettable: true,
              onContinue: () => setPicked(m.name),
            });
          }
        }}
        emptyText="No machine is on."
      />
    `;
  }

  return html`
    <div class="action-form">
      ${picked
        ? html`
            <p class="action-on">
              <span>On ${picked}</span>
              <button type="button" class="btn small quiet" onClick=${() => setPicked(null)}>Change</button>
            </p>
          `
        : null}
      <${ToolDetail}
        key=${`${action.spec.name}:${picked || 'local'}`}
        tool=${action.spec}
        allowed=${action.allowed}
        initialTarget=${picked || 'local'}
        hideTargetPicker=${Boolean(picked) || !technical}
        nodeInfo=${nodeInfo}
        machines=${machines}
        runningJobs=${snapshot?.runningJobs || []}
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
      technical=${technical}
      onPower=${onPower}
      onRequestConfirm=${onRequestConfirm}
      onEnsureAwake=${onEnsureAwake}
    />
  `;
}
