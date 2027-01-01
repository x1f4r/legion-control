// AI agents: the coding agents on each machine, and whether they may use Legion.

import { html, useEffect, useState } from '../../vendor/preact-htm.js';
import { agentTitle, joinNames } from '../../lib/manage.js';
import { shortAccess } from '../../lib/settings.js';
import { Notice } from '../common.js';
import { Lines, OwnerSwitch } from '../connection-parts.js';
import { readPrincipalRoles, withAccess } from './access.js';
import { ChoiceList, FormSheet, Gaps, mayUse, useFleetRead, useRoles, Waiting } from './parts.js';

export function AgentsScreen(props) {
  const { link, capsStore, snapshot, tools, technical, onRequestConfirm, onRegisterRefresh } = props;
  const machines = snapshot?.machines || [];
  const { reads, reload, waiting, pending } = useFleetRead({ capsStore, machines, tool: 'agent.list', onRegisterRefresh });
  const [connecting, setConnecting] = useState(null);

  if (waiting) return html`<div class="manage"><${Waiting}>Looking for agents…<//></div>`;

  const groups = [...reads]
    .filter(([, read]) => read.value)
    .map(([machine, read]) => ({ machine, agents: (read.value.agents || []).filter((a) => a.installed || a.registered === 'yes') }));
  const withAgents = groups.filter((g) => g.agents.length > 0);
  const without = groups.filter((g) => g.agents.length === 0).map((g) => g.machine);

  function disconnect(machine, agent) {
    onRequestConfirm({
      title: `Disconnect ${agentTitle(agent)} on ${machine}?`,
      summary: 'It can no longer use Legion. Sessions that are open keep it until they end.',
      confirmLabel: 'Disconnect',
      async onConfirm() {
        await link.call('agent.remove', { agent }, { on: machine });
        await reload([machine]);
      },
    });
  }

  return html`
    <div class="manage">
      ${withAgents.map(
        ({ machine, agents }) => html`
          <section key=${machine}>
            <p class="label">${machine}</p>
            <div class="list">
              ${agents.map((a) => {
                const connected = a.registered === 'yes';
                const action = connected ? 'agent.remove' : 'agent.add';
                return html`
                  <div key=${a.agent} class="row">
                    <span class="body">
                      <span class="title">${agentTitle(a.agent)}</span>
                      <span class="sub wrap">${connected ? 'Uses Legion' : a.registered === 'no' ? 'Not connected' : 'Could not be asked'}</span>
                      ${technical && (a.detail || a.path) ? html`<span class="sub wrap mono">${a.detail || a.path}</span>` : null}
                    </span>
                    ${mayUse(props, machine, action)
                      ? html`
                          <button type="button" class="btn small"
                            aria-label=${`${connected ? 'Disconnect' : 'Connect'} ${agentTitle(a.agent)} on ${machine}`}
                            onClick=${() => (connected ? disconnect(machine, a.agent) : setConnecting({ machine, agent: a.agent }))}>
                            ${connected ? 'Disconnect' : 'Connect'}
                          </button>
                        `
                      : null}
                  </div>
                `;
              })}
            </div>
          </section>
        `,
      )}
      ${withAgents.length === 0 && without.length > 0
        ? html`<div class="empty">No Claude Code, Codex, Antigravity or OpenCode on ${without.length === 1 ? without[0] : 'these machines'}.</div>`
        : null}
      <${Gaps} machines=${machines} reads=${reads} pending=${pending} onRetry=${reload}>
        ${withAgents.length > 0 && without.length > 0 ? html`<p>No agent on ${without.join(', ')}.</p>` : null}
      <//>
      ${connecting
        ? html`<${ConnectSheet} ...${connecting} machines=${machines.filter((m) => m.reachable).map((m) => m.name)} many=${machines.length > 1} link=${link} tools=${tools} onClose=${() => setConnecting(null)}
            onDone=${() => {
              setConnecting(null);
              reload([connecting.machine]);
            }} />`
        : null}
    </div>
  `;
}

function ConnectSheet({ machine, agent, machines, many, link, tools, onClose, onDone }) {
  const { roles, options, error, readRoles } = useRoles({ link, machine, tools });
  const [role, setRole] = useState(null);
  const [allowOwner, setAllowOwner] = useState(false);
  // Its name stays in the roles after it was disconnected, and the same agent on another machine
  // acts under it here too. By machine, and null until known.
  const [known, setKnown] = useState(null);
  const principal = `agent:${agent}`;
  useEffect(() => {
    let live = true;
    readPrincipalRoles(link, machines, principal).then((found) => live && setKnown(found));
    return () => {
      live = false;
    };
  }, [link, machine, principal]);
  const was = known?.get(machine);
  const has = roles?.find((r) => r.name === was)?.name;
  const chosen = role || has || roles?.[0]?.name || null;
  const strong = Boolean(roles?.find((r) => r.name === chosen)?.ownerStrength);
  const title = agentTitle(agent);
  const roleLabel = (name) => options.find((o) => o.value === name)?.label || shortAccess(name);
  // What it may do on another machine is not changed from here, so it is said where it differs.
  const elsewhere = [...(known || [])].filter(([m, r]) => m !== machine && r && r !== chosen);
  const notes =
    chosen === 'owner'
      ? []
      : [
          was && was !== chosen && `So far: ${roleLabel(was)}.`,
          ...[...new Set(elsewhere.map(([, r]) => r))].map(
            (r) => `On ${joinNames(elsewhere.filter((e) => e[1] === r).map(([m]) => m))} it has: ${roleLabel(r)}.`,
          ),
          many && `This also counts for ${title} on your other machines when it works on ${machine}.`,
        ].filter(Boolean);
  return html`
    <${FormSheet}
      title=${`What may ${title} do?`}
      submit="Connect"
      ready=${Boolean(chosen && known && (!strong || allowOwner))}
      onClose=${onClose}
      onSubmit=${async () => {
        const as = chosen === 'owner' ? 'owner' : principal;
        const taken = { message: `The roles on ${machine} changed meanwhile.`, hint: 'Close this and connect it again.' };
        await withAccess({ link, machine, principal: as, role: chosen, was, taken }, () =>
          link.call('agent.add', { agent, as, ...(strong ? { allow_owner: true } : {}) }, { on: machine }),
        );
        onDone();
      }}
    >
      ${error
        ? html`<${Notice} error=${error} onRetry=${readRoles} />`
        : roles && roles.length === 0
          ? html`<p>Only an owner can connect an agent.</p>`
          : roles && known
            ? html`
                <${ChoiceList} label=${chosen === 'owner' && many ? 'On every machine' : `On ${machine}`} options=${options} value=${chosen}
                  onChange=${(next) => {
                    setRole(next);
                    setAllowOwner(false);
                  }} />
                ${strong ? html`<${OwnerSwitch} checked=${allowOwner} onChange=${setAllowOwner} />` : null}
                ${notes.length ? html`<p class="hint"><${Lines} of=${notes} /></p>` : null}
              `
            : html`<${Waiting}>Reading the roles…<//>`}
    <//>
  `;
}
